//! Bundled Linux setup/recovery desktop shell.
//!
//! Ordinary packaged startup is deliberately unlike the default hosted path
//! and the explicit `local-dev` path:
//!
//! * `--check-bundled-runtime` stays a headless package check with the old
//!   fixed messages and exit status. It is handled before any window exists.
//! * Every other invocation verifies the package before a window is created,
//!   then always opens one dedicated `setup` window. A bad package opens the
//!   same window and reports `runtime_invalid`; it never starts a backend.
//! * The setup window owns no chat bridge, pet, overlay, global shortcut, or
//!   pointer poll. App commands are refused from it at the invoke boundary,
//!   and setup commands are refused from every other window.
//! * Main/pet/overlay are created from the original Tauri window configs only
//!   after a requested backend has been activated. The setup window is then
//!   destroyed, so a chat transport cannot be swapped underneath a live chat.
//!
//! The bundled build treats process environment as non-authority: it never
//! calls the backend selector or the environment-selected Local configuration,
//! and it ignores `APPDIR`/`APPIMAGE` when resolving resources. Provider access
//! is the typed `LocalProviderAccess::Unavailable` value, so production cannot
//! launch the sidecar until a Rust-owned provider contract exists.
//!
//! Mutating setup actions (choose, retry, hosted) are serialized by a lease
//! held through verification and start. `setup_status` is a single atomic load
//! and never takes the flow mutex. The package resource root is resolved again
//! for every action, so restoring the extracted tree lets Retry recover.
//!
//! Activation and Quit are linearized by one phase atomic. Quit that wins
//! before the activation commitment drops a pending session without building a
//! bridge or windows; activation that commits first may still be torn down by a
//! later Quit, but it is never marked active afterwards.

#![cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    feature = "bundled-runtime"
))]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use tauri::utils::config::WindowConfig;
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::bridge;
use crate::bundled_runtime;
use crate::local_runtime::{
    BundledLocalConfig, DesktopBackend, LocalProviderAccess, LocalSession, RuntimeError,
};
use crate::setup_flow::{SetupAction, SetupFlow, SetupOutcome, SetupStatus};

/// The only window allowed to run setup commands.
pub(crate) const SETUP_LABEL: &str = "setup";
/// Exact compiled manifest pin. `build.rs` refuses a malformed value.
pub(crate) const BUNDLED_MANIFEST_PIN: &str = env!("KELP_BUNDLED_RUNTIME_MANIFEST_SHA256");
/// Versioned directory below Tauri application data for owned Local state.
pub(crate) const LOCAL_DATA_DIR: &str = "local-runtime-v1";
const DENIED_MESSAGE: &str = "command is not available from this window";

/// Which private handler set an invocation belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Setup,
    App,
    Deny,
}

/// Route by command name and originating window label.
///
/// `setup_` is dispatched only to the setup window; every other command is
/// refused from the setup window even during the activation transition. The
/// setup/app handler sets are disjoint, so this is a dispatch and a denial, not
/// a second command surface.
pub(crate) fn route_command(command: &str, origin: &str) -> Route {
    if command.starts_with("setup_") {
        if origin == SETUP_LABEL {
            Route::Setup
        } else {
            Route::Deny
        }
    } else if origin == SETUP_LABEL {
        Route::Deny
    } else {
        Route::App
    }
}

const STATUS_CODES: [(SetupStatus, u8); 8] = [
    (SetupStatus::Choose, 0),
    (SetupStatus::Starting, 1),
    (SetupStatus::RuntimeInvalid, 2),
    (SetupStatus::StateInvalid, 3),
    (SetupStatus::SetupBusy, 4),
    (SetupStatus::ModelAccessUnavailable, 5),
    (SetupStatus::StartFailed, 6),
    (SetupStatus::SaveFailed, 7),
];

fn status_code(status: SetupStatus) -> u8 {
    STATUS_CODES
        .iter()
        .find(|(candidate, _)| *candidate == status)
        .map(|(_, code)| *code)
        .unwrap_or(3)
}

fn status_from_code(code: u8) -> SetupStatus {
    STATUS_CODES
        .iter()
        .find(|(_, candidate)| *candidate == code)
        .map(|(status, _)| *status)
        .unwrap_or(SetupStatus::StateInvalid)
}

/// Map a guarded bundled start failure onto the bounded status vocabulary.
pub(crate) fn start_error_status(error: RuntimeError) -> SetupStatus {
    match error {
        RuntimeError::ModelAccessUnavailable => SetupStatus::ModelAccessUnavailable,
        _ => SetupStatus::StartFailed,
    }
}

/// Activation/quit linearization. `Setup` is the only phase in which setup
/// actions run; `Activating` is the one-way activation commitment; `Active`
/// means the bridge and windows are live; `Quit` is terminal.
const PHASE_SETUP: u8 = 0;
const PHASE_ACTIVATING: u8 = 1;
const PHASE_ACTIVE: u8 = 2;
const PHASE_QUIT: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lifecycle {
    Setup,
    Activating,
    Active,
    Quit,
}

/// One exclusive action lease. The `Drop` runs on the worker or on the
/// main-thread completion closure, whichever owns the transition.
#[derive(Clone, Default)]
pub(crate) struct ActionGate(Arc<AtomicBool>);

pub(crate) struct ActionLease(Arc<AtomicBool>);

impl ActionGate {
    fn try_acquire(&self) -> Option<ActionLease> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ActionLease(Arc::clone(&self.0)))
    }

    fn is_active(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Drop for ActionLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The outcome of trying to claim the single action slot.
pub(crate) enum ActionStart {
    /// Someone else already owns the transition, or it is no longer available.
    Current,
    Started(ActionLease),
}

/// Claim the action slot without overwriting a status the current owner set.
/// A losing command reports the current global status; only a real on-disk
/// lock contention produces `setup_busy` from the flow.
fn begin_action(state: &SetupDesktop) -> ActionStart {
    if !state.action_permitted() {
        return ActionStart::Current;
    }
    let Some(lease) = state.gate.try_acquire() else {
        return ActionStart::Current;
    };
    // Quit may have committed between the phase check and the lease. Re-check
    // under the lease so a losing action does not publish `starting`.
    if !state.action_permitted() {
        drop(lease);
        return ActionStart::Current;
    }
    state.set_status(SetupStatus::Starting);
    ActionStart::Started(lease)
}

/// What the worker should do with a completed setup decision.
#[derive(Debug)]
pub(crate) enum Completion<T> {
    Status(SetupStatus),
    ActivateLocal(T),
    ActivateHosted,
    Exit,
}

/// Re-check quit after the decision returns. `Exit` drops the owned session
/// (which reaps the child) before the caller exits the process.
pub(crate) fn completion<T>(outcome: SetupOutcome<T>, quit_requested: bool) -> Completion<T> {
    if quit_requested {
        return Completion::Exit;
    }
    match outcome {
        SetupOutcome::Status(status) => Completion::Status(status),
        SetupOutcome::Local(local) => Completion::ActivateLocal(local),
        SetupOutcome::Hosted => Completion::ActivateHosted,
    }
}

/// Resolve the package resource root afresh for every setup action. The
/// production closure re-runs Tauri's platform resolution (with `APPDIR` and
/// `APPIMAGE` cleared) so restoring the extracted package tree can let Retry
/// recover instead of pinning a startup-time fallback path.
type ResourceResolver = Box<dyn Fn() -> Option<PathBuf> + Send + Sync>;

struct SetupDesktop {
    status: AtomicU8,
    /// Single source of truth for setup vs activation vs quit.
    phase: AtomicU8,
    verified_initial: bool,
    can_inspect: AtomicBool,
    gate: ActionGate,
    resolver: ResourceResolver,
    flow: Mutex<Option<SetupFlow>>,
    data_dir: Mutex<Option<PathBuf>>,
    app_windows: Mutex<Vec<WindowConfig>>,
}

fn lock_flow(
    flow: &Mutex<Option<SetupFlow>>,
) -> Option<std::sync::MutexGuard<'_, Option<SetupFlow>>> {
    // A panic while the flow was locked leaves no trustworthy state: fail
    // closed instead of resurrecting the guard with `into_inner`.
    flow.lock().ok()
}

impl SetupDesktop {
    fn new(
        resolver: ResourceResolver,
        app_windows: Vec<WindowConfig>,
        verified_initial: bool,
    ) -> Self {
        let status = if verified_initial {
            SetupStatus::Starting
        } else {
            SetupStatus::RuntimeInvalid
        };
        Self {
            status: AtomicU8::new(status_code(status)),
            phase: AtomicU8::new(PHASE_SETUP),
            verified_initial,
            can_inspect: AtomicBool::new(false),
            gate: ActionGate::default(),
            resolver,
            flow: Mutex::new(None),
            data_dir: Mutex::new(None),
            app_windows: Mutex::new(app_windows),
        }
    }

    fn status(&self) -> SetupStatus {
        status_from_code(self.status.load(Ordering::Relaxed))
    }

    fn set_status(&self, status: SetupStatus) {
        self.status.store(status_code(status), Ordering::Relaxed);
    }

    fn lifecycle(&self) -> Lifecycle {
        match self.phase.load(Ordering::Acquire) {
            PHASE_ACTIVATING => Lifecycle::Activating,
            PHASE_ACTIVE => Lifecycle::Active,
            PHASE_QUIT => Lifecycle::Quit,
            _ => Lifecycle::Setup,
        }
    }

    fn quit_requested(&self) -> bool {
        self.lifecycle() == Lifecycle::Quit
    }

    fn activated(&self) -> bool {
        self.lifecycle() == Lifecycle::Active
    }

    /// Setup actions are legal only before the one-way activation commit.
    fn action_permitted(&self) -> bool {
        self.lifecycle() == Lifecycle::Setup
    }

    /// Linearized activation commitment. Returns true for exactly one caller;
    /// a Quit that commits first makes this fail.
    fn try_begin_activation(&self) -> bool {
        self.phase
            .compare_exchange(
                PHASE_SETUP,
                PHASE_ACTIVATING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Publish `active` only if activation still owns the transition. A Quit
    /// that landed during construction wins and this returns false.
    fn try_mark_active(&self) -> bool {
        self.phase
            .compare_exchange(
                PHASE_ACTIVATING,
                PHASE_ACTIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Linearize Quit against activation. Idempotent; returns true only for the
    /// transition into `Quit`.
    fn commit_quit(&self) -> bool {
        loop {
            let current = self.phase.load(Ordering::SeqCst);
            if current == PHASE_QUIT {
                return false;
            }
            if self
                .phase
                .compare_exchange(current, PHASE_QUIT, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    fn can_inspect(&self) -> bool {
        self.can_inspect.load(Ordering::Relaxed)
    }

    fn resolve_resource_dir(&self) -> Option<PathBuf> {
        (self.resolver)()
    }

    fn verify_current_package(&self) -> Result<PathBuf, ()> {
        verify_runtime_root(self.resolve_resource_dir().as_deref())
    }

    /// Derive the protected config and data locations from Tauri, never from
    /// process environment. Applied separately from Tauri so status
    /// precedence is testable.
    fn apply_paths(&self, config_dir: Option<PathBuf>, data_dir: Option<PathBuf>) {
        let flow_ready = match self.flow.lock() {
            Ok(mut slot) => {
                *slot = config_dir.map(|dir| SetupFlow::new(dir, BUNDLED_MANIFEST_PIN));
                slot.is_some()
            }
            Err(_) => false,
        };
        let data_ready = match self.data_dir.lock() {
            Ok(mut slot) => {
                *slot = data_dir;
                slot.is_some()
            }
            Err(_) => false,
        };

        let ready = flow_ready && data_ready;
        self.can_inspect
            .store(self.verified_initial && ready, Ordering::Relaxed);
        // Verification failure remains the primary status: an unavailable
        // config/data path must not overwrite runtime_invalid.
        if !ready && self.verified_initial {
            self.set_status(SetupStatus::StateInvalid);
        }
    }

    fn initialize(&self, app: &AppHandle) {
        self.apply_paths(
            app.path().app_config_dir().ok(),
            app.path().app_data_dir().ok(),
        );
    }

    /// Run one serialized decision. The flow mutex is held across verification
    /// and the guarded start; `status()` never takes it. Verification is
    /// always the first thing the flow does, so a config/data error can never
    /// mask `runtime_invalid`.
    fn decide(&self, action: SetupAction) -> SetupOutcome<LocalSession> {
        // Resolve once per action: a repaired/replaced package root must be
        // observed by Retry, not hidden behind a startup-time path.
        let resource_dir = self.resolve_resource_dir();
        let data_dir = self.data_dir.lock().ok().and_then(|slot| slot.clone());

        let mut flow_slot = match lock_flow(&self.flow) {
            Some(slot) => slot,
            None => return blocked_state_outcome(resource_dir.as_deref()),
        };
        let Some(flow) = flow_slot.as_mut() else {
            drop(flow_slot);
            return blocked_state_outcome(resource_dir.as_deref());
        };

        flow.run(
            action,
            || verify_runtime_root(resource_dir.as_deref()),
            move |runtime| {
                let data_dir = data_dir.as_deref().ok_or(SetupStatus::StateInvalid)?;
                start_local_session(runtime, data_dir)
            },
        )
    }

    fn take_app_windows(&self) -> Vec<WindowConfig> {
        match self.app_windows.lock() {
            Ok(mut slot) => std::mem::take(&mut *slot),
            Err(_) => Vec::new(),
        }
    }
}

fn verify_runtime_root(resource_dir: Option<&Path>) -> Result<PathBuf, ()> {
    let resource_dir = resource_dir.ok_or(())?;
    bundled_runtime::verify_resource_dir(resource_dir, BUNDLED_MANIFEST_PIN).map_err(|_| ())
}

/// When no flow can run, still verify first so a bad package is reported as
/// `runtime_invalid` rather than a state error.
fn blocked_state_outcome(resource_dir: Option<&Path>) -> SetupOutcome<LocalSession> {
    match verify_runtime_root(resource_dir) {
        Ok(_) => SetupOutcome::Status(SetupStatus::StateInvalid),
        Err(()) => SetupOutcome::Status(SetupStatus::RuntimeInvalid),
    }
}

/// Linearize activation against Quit. On failure the pending session is
/// dropped here, before any bridge or window is constructed.
fn begin_activation<T>(state: &SetupDesktop, pending: T) -> Option<T> {
    if state.try_begin_activation() {
        Some(pending)
    } else {
        None
    }
}

/// Guarded Local start from a freshly verified interpreter and Tauri-derived
/// data directory. Provider access is explicitly unavailable in production.
pub(crate) fn start_local_session(
    runtime: PathBuf,
    app_data_dir: &Path,
) -> Result<LocalSession, SetupStatus> {
    let state_dir = app_data_dir.join(LOCAL_DATA_DIR);
    let config =
        BundledLocalConfig::new(runtime, state_dir).map_err(|_| SetupStatus::StartFailed)?;
    LocalSession::start_bundled(&config, LocalProviderAccess::unavailable())
        .map_err(start_error_status)
}

fn spawn_action(app: AppHandle, action: SetupAction) {
    let state = app.state::<SetupDesktop>();
    let ActionStart::Started(lease) = begin_action(&state) else {
        return;
    };
    drop(state);

    tauri::async_runtime::spawn_blocking(move || run_worker(app, action, lease));
}

fn run_worker(app: AppHandle, action: SetupAction, lease: ActionLease) {
    let state = app.state::<SetupDesktop>();
    let outcome = state.decide(action);
    let quit = state.quit_requested();
    match completion(outcome, quit) {
        Completion::Status(status) => {
            state.set_status(status);
            drop(state);
            drop(lease);
            exit_if_quit_requested(&app);
        }
        Completion::Exit => {
            drop(state);
            drop(lease);
            app.exit(0);
        }
        Completion::ActivateLocal(session) => {
            drop(state);
            let main_app = app.clone();
            let scheduled = app.run_on_main_thread(move || {
                complete_local_activation(main_app, session, lease);
            });
            if scheduled.is_err() {
                // The closure (owned session and lease) was dropped: the child
                // is already reaped and the gate is free.
            }
        }
        Completion::ActivateHosted => {
            drop(state);
            // Explicit Hosted is this launch only and preserves any marker,
            // but it must observe the package again before a hosted client is
            // constructed. Busy/invalid packages never reach this arm because
            // the flow refuses them first.
            if app
                .state::<SetupDesktop>()
                .verify_current_package()
                .is_err()
            {
                let state = app.state::<SetupDesktop>();
                state.set_status(SetupStatus::RuntimeInvalid);
                drop(state);
                drop(lease);
                exit_if_quit_requested(&app);
                return;
            }
            let main_app = app.clone();
            let scheduled = app.run_on_main_thread(move || {
                complete_hosted_activation(main_app, lease);
            });
            if scheduled.is_err() {
                // The lease was captured by the dropped closure.
            }
        }
    }
}

/// Main-thread Local completion. The activation commitment and Quit are
/// linearized by the single phase atomic: Quit first drops the pending session
/// without constructing a bridge or windows; activation first may be torn down
/// by a later Quit, but it can never be marked active after Quit.
fn complete_local_activation(app: AppHandle, session: LocalSession, lease: ActionLease) {
    let state = app.state::<SetupDesktop>();
    let Some(session) = begin_activation(&state, session) else {
        drop(state);
        drop(lease);
        exit_if_quit_requested(&app);
        return;
    };
    if state.quit_requested() {
        drop(session);
        drop(state);
        drop(lease);
        app.exit(0);
        return;
    }
    drop(state);

    if activate_local(&app, session).is_err() {
        drop(lease);
        app.exit(1);
        return;
    }

    let state = app.state::<SetupDesktop>();
    let marked = state.try_mark_active();
    drop(state);
    drop(lease);
    if marked {
        close_setup_window(&app);
        exit_if_quit_requested(&app);
    } else {
        // Quit landed during construction: exit through the normal teardown.
        app.exit(0);
    }
}

fn complete_hosted_activation(app: AppHandle, lease: ActionLease) {
    let state = app.state::<SetupDesktop>();
    if !state.try_begin_activation() {
        drop(state);
        drop(lease);
        exit_if_quit_requested(&app);
        return;
    }
    if state.quit_requested() {
        drop(state);
        drop(lease);
        app.exit(0);
        return;
    }
    drop(state);

    if activate_hosted(&app).is_err() {
        drop(lease);
        app.exit(1);
        return;
    }

    let state = app.state::<SetupDesktop>();
    let marked = state.try_mark_active();
    drop(state);
    drop(lease);
    if marked {
        close_setup_window(&app);
        exit_if_quit_requested(&app);
    } else {
        app.exit(0);
    }
}

/// Drop the lease first, then re-read quit. If a quit raced the completion it
/// either saw the held lease and deferred to this read, or observed an
/// unlocked gate and exited itself.
fn exit_if_quit_requested(app: &AppHandle) {
    if app.state::<SetupDesktop>().quit_requested() {
        app.exit(0);
    }
}

fn create_app_windows(app: &AppHandle) -> Result<(), ()> {
    let windows = app.state::<SetupDesktop>().take_app_windows();
    for config in &windows {
        WebviewWindowBuilder::from_config(app, config)
            .map_err(|_| ())?
            .build()
            .map_err(|_| ())?;
    }
    Ok(())
}

fn activate_local(app: &AppHandle, session: LocalSession) -> Result<(), ()> {
    let LocalSession { runtime, transport } = session;
    let bridge = bridge::Bridge::local(transport, runtime.closed_flag());
    app.manage(bridge);
    app.manage(runtime);
    create_app_windows(app)?;
    crate::install_window_effects(app, DesktopBackend::Local).map_err(|_| ())?;
    // The bundled path deliberately never starts the legacy global pointer
    // poll used by the hosted desk pet. `close_setup_window` and the Active
    // commit stay with the caller so Quit can win before exposure.
    Ok(())
}

fn activate_hosted(app: &AppHandle) -> Result<(), ()> {
    app.manage(bridge::Bridge::new());
    create_app_windows(app)?;
    crate::install_window_effects(app, DesktopBackend::Hosted).map_err(|_| ())?;
    Ok(())
}

fn close_setup_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(SETUP_LABEL) {
        // destroy bypasses the close-request handler; the original app windows
        // already exist, so this is no longer the last window.
        let _ = window.destroy();
    }
}

/// An explicit quit (command or window close) linearizes against activation.
/// When no worker owns the transition, exit immediately; otherwise the worker
/// drops or reaps its owned session and then exits.
fn request_quit(app: &AppHandle) {
    let state = app.state::<SetupDesktop>();
    state.commit_quit();
    if !state.gate.is_active() {
        app.exit(0);
    }
}

fn watch_setup_close(app: &AppHandle) {
    let Some(window) = app.get_webview_window(SETUP_LABEL) else {
        return;
    };
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            let state = handle.state::<SetupDesktop>();
            if state.activated() {
                return;
            }
            api.prevent_close();
            request_quit(&handle);
        }
    });
}

fn create_setup_window(app: &AppHandle) -> tauri::Result<()> {
    WebviewWindowBuilder::new(app, SETUP_LABEL, WebviewUrl::App("setup.html".into()))
        .title("Kelp Setup")
        .inner_size(560.0, 520.0)
        .min_inner_size(420.0, 360.0)
        .build()?;
    Ok(())
}

/// The only backend bridge from the recovered setup surface. All five setup
/// commands are argument-free from the webview; Tauri injects app/state.
#[tauri::command]
fn setup_status(state: State<'_, SetupDesktop>) -> SetupStatus {
    state.status()
}

#[tauri::command]
fn setup_choose_local(app: AppHandle, state: State<'_, SetupDesktop>) -> SetupStatus {
    prepare_action(&app, &state, SetupAction::ChooseLocal)
}

#[tauri::command]
fn setup_retry(app: AppHandle, state: State<'_, SetupDesktop>) -> SetupStatus {
    prepare_action(&app, &state, SetupAction::Retry)
}

#[tauri::command]
fn setup_use_hosted(app: AppHandle, state: State<'_, SetupDesktop>) -> SetupStatus {
    prepare_action(&app, &state, SetupAction::UseHosted)
}

#[tauri::command]
fn setup_quit(app: AppHandle) {
    request_quit(&app);
}

fn prepare_action(app: &AppHandle, state: &SetupDesktop, action: SetupAction) -> SetupStatus {
    match begin_action(state) {
        ActionStart::Current => state.status(),
        ActionStart::Started(lease) => {
            let worker_app = app.clone();
            tauri::async_runtime::spawn_blocking(move || run_worker(worker_app, action, lease));
            SetupStatus::Starting
        }
    }
}

/// Resolve the package resource root without letting `APPDIR`/`APPIMAGE` or
/// any other process environment select a different tree.
pub(crate) fn bundled_resource_dir(package_info: &tauri::PackageInfo) -> Option<PathBuf> {
    let mut layout = tauri::Env::default();
    layout.appdir = None;
    layout.appimage = None;
    tauri::utils::platform::resource_dir(package_info, &layout).ok()
}

/// `--check-bundled-runtime` keeps exactly the old headless contract: verify
/// first, exit 2 on failure, then reject any additional argument and exit 2.
/// It runs before any window or backend code.
pub(crate) fn handle_check_flag() -> bool {
    let check = std::env::args_os()
        .skip(1)
        .any(|arg| arg == "--check-bundled-runtime");
    if !check {
        return false;
    }

    let context: tauri::Context<tauri::Wry> = tauri::generate_context!();
    let verified = bundled_resource_dir(context.package_info())
        .and_then(|root| bundled_runtime::verify_resource_dir(&root, BUNDLED_MANIFEST_PIN).ok());
    if verified.is_none() {
        eprintln!("kelp desktop: bundled runtime verification failed");
        std::process::exit(2);
    }
    if std::env::args_os().len() != 2 {
        eprintln!("kelp desktop: bundled runtime check must be used alone");
        std::process::exit(2);
    }
    println!("kelp desktop: bundled runtime verified");
    true
}

/// Ordinary bundled startup. The package is probed before a window exists, but
/// a failure still opens the dedicated setup/recovery surface and exit stays
/// Tauri-owned.
pub(crate) fn run() {
    let mut context: tauri::Context<tauri::Wry> = tauri::generate_context!();
    // Keep only package metadata; resolve and verify the resource root afresh
    // for the initial probe and for every action. This lets Retry observe a
    // repaired extracted tree instead of a startup-time fallback path.
    let package_info = context.package_info().clone();
    let initial_root = bundled_resource_dir(&package_info);
    let verified_initial = initial_root
        .as_deref()
        .and_then(|root| bundled_runtime::verify_resource_dir(root, BUNDLED_MANIFEST_PIN).ok())
        .is_some();
    let app_windows = std::mem::take(&mut context.config_mut().app.windows);
    let resolver_info = package_info;
    let state = SetupDesktop::new(
        Box::new(move || bundled_resource_dir(&resolver_info)),
        app_windows,
        verified_initial,
    );

    let app_invokes: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
        crate::toggle_overlay,
        crate::resize_overlay,
        crate::open_main,
        crate::debug_computer_card,
        crate::bridge::bridge_server_url,
        crate::bridge::bridge_backend,
        crate::bridge::bridge_sign_in,
        crate::bridge::bridge_sign_out,
        crate::bridge::bridge_api,
        crate::bridge::bridge_open_stream,
        crate::bridge::bridge_close_stream
    ];
    let setup_invokes: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
        setup_status,
        setup_choose_local,
        setup_retry,
        setup_use_hosted,
        setup_quit
    ];

    let app = match tauri::Builder::default()
        .manage(state)
        .plugin(crate::backend_plugin())
        .invoke_handler(move |invoke| {
            let origin = invoke.message.webview().label().to_string();
            let command = invoke.message.command().to_string();
            match route_command(&command, &origin) {
                Route::Setup => setup_invokes(invoke),
                Route::App => app_invokes(invoke),
                Route::Deny => {
                    invoke.resolver.reject(DENIED_MESSAGE);
                    true
                }
            }
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let state = handle.state::<SetupDesktop>();
            state.initialize(&handle);
            create_setup_window(&handle)?;
            watch_setup_close(&handle);
            if state.can_inspect() {
                drop(state);
                spawn_action(handle, SetupAction::Inspect);
            }
            Ok(())
        })
        .build(context)
    {
        Ok(app) => app,
        Err(error) => {
            eprintln!("kelp desktop: failed to run: {error}");
            std::process::exit(1);
        }
    };

    app.run(|handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            crate::drain_local(handle);
        }
    });
}

#[cfg(test)]
mod tests;
