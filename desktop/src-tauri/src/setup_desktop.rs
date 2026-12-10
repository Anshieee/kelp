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
//!   pointer poll. App commands are refused from it at the invoke boundary, and
//!   setup commands are refused from every other window. The provider-key
//!   commands (`provider_key_status`, `provider_key_save`,
//!   `provider_key_forget`) are the only non-`setup_` commands the setup
//!   webview may invoke; they are refused from main/pet/overlay.
//! * Main/pet/overlay are created from the original Tauri window configs,
//!   hidden, and shown only after every window and shared effect is installed.
//!   The setup window is then destroyed, so a chat transport cannot be swapped
//!   underneath a live chat. On the ordinary and Hosted paths the `Active`
//!   commitment happens before any app webview is constructed; on the private
//!   qualification Local path the reviewed publication instead builds hidden
//!   windows and effects first and commits `Active` last on the GTK thread.
//!   Those orders are deliberately not uniform.
//!
//! `Active` means the bridge/runtime and app IPC state are ready, not that the
//! full GUI surface is mapped. A newly built main webview may issue its eager
//! first `bridge_backend` query as soon as construction returns, so the gate
//! opens only after the bridge is managed and before window construction.
//! Transport/bridge commands therefore stay available at `Active`, while
//! window-mutating view commands (`open_main`, `toggle_overlay`,
//! `resize_overlay`, and the debug card emit) additionally require a private
//! `surface_ready` flag set only after every window and effect exists and the
//! configured visibility was shown. The global-shortcut handler consults the
//! same flag, because the shortcut is registered while the windows are still
//! hidden. `surface_ready` never replaces the `Active`/`Quit` phase gate.
//! Native keyboard focus after hidden creation and a later show is
//! compositor/WM-owned; configured focus flags are preserved and publication
//! never issues a blanket `set_focus`.
//!
//! The bundled build treats process environment as non-authority: it never
//! calls the backend selector or the environment-selected Local configuration,
//! and it ignores `APPDIR`/`APPIMAGE` when resolving resources. The Rust-owned
//! Local admission source is the user's OS-keyring credential: an explicit
//! `ChooseLocal` action is the only consent, retained across a failed start so
//! `Retry` reuses it, dropped by `UseHosted` or a committed Quit, and never
//! created by a `setup_status` read or `Inspect`. The key is never read from the
//! environment or exposed to the webview.
//!
//! The ordinary Local launch hands the supervisor a dedicated private
//! `local-state` leaf under Tauri's application data directory, never that
//! shared directory itself. Tauri/WebKitGTK create the shared directory with
//! the process umask, so on a fresh home it is `0755`, while the supervisor
//! refuses any state root that is not a private `0700` directory. The leaf
//! policy (create private, refuse symlinks/non-directories/foreign owners,
//! narrow an existing wider mode) lives in the private `local_state` module.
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
//!
//! With the private `local-qualification` opt-in, an explicit `ChooseLocal` or
//! an eligible `Retry` runs the reviewed owner/sign-in/prepare sequence on one
//! plain worker thread, writes the first marker only after a fresh attempt/quit
//! gate, then revalidates and arms on that same worker. Only the renderer
//! transport and closed flag cross to GTK for publication; the worker keeps the
//! child and the one stop handle until its explicit cleanup. `Inspect` stays
//! non-interactive: a remembered marker is intent, not a persisted session.
//! Every other build keeps the ordinary verified-tree, guard, and teardown
//! behavior; only its admission authority changes from unconfigured to the
//! explicit user-key one.

#![cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    feature = "bundled-runtime"
))]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use tauri::utils::config::WindowConfig;
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::bridge;
use crate::bundled_runtime;
use crate::local_admission::{admit_and_launch, ChooseLocal, StartError, UserKeyAdmission};
use crate::local_runtime::{
    BundledLocalConfig, DesktopBackend, LocalProviderAccess, LocalSession, RuntimeError,
};
use crate::provider_key::{ProviderKeys, UserKeyAdapter};
use crate::setup_flow::{SetupAction, SetupFlow, SetupOutcome, SetupStatus};

#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
mod qualification;

mod local_state;

use local_state::private_local_state_root;

/// What a successful Local decision hands back to the worker.
///
/// Without the private qualification opt-in this is exactly the existing
/// guarded [`LocalSession`]. With the opt-in it is the already-armed
/// qualification launch whose child and stop handle stay on the plain setup
/// worker; the ordinary [`start_local_session`] admission remains compiled and
/// unchanged for every non-qualification path.
#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
type GuardedLocal = LocalSession;
#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
/// The already-armed qualification launch owner. The setup worker retains the
/// child and stop handle; the value carries them from the flow to the owner and
/// is never moved to the GTK thread.
#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
type GuardedLocal = qualification::QualificationArmed;

/// The exit-blocking registration owned by one qualification worker. The
/// non-qualification build has no qualification state, so its owner is an
/// inert value and the shared body's release is a no-op.
#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
type WorkerOwner = qualification::OwnerRegistration;

#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
struct WorkerOwner;

#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
impl WorkerOwner {
    fn inactive() -> Self {
        Self
    }

    fn release(&mut self) {}
}

/// The only window allowed to run setup commands.
pub(crate) const SETUP_LABEL: &str = "setup";
/// Exact compiled manifest pin. `build.rs` refuses a malformed value.
pub(crate) const BUNDLED_MANIFEST_PIN: &str = env!("KELP_BUNDLED_RUNTIME_MANIFEST_SHA256");
const DENIED_MESSAGE: &str = "command is not available from this window";

/// Which private handler set an invocation belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Setup,
    App,
    Deny,
}

/// The provider-key commands the setup surface may use.
///
/// The setup window owns the first-run provider credential form, so it must be
/// able to read, save, and forget the keyring-backed credential. This is an
/// exact allow list: no other non-`setup_` command is admitted from the setup
/// webview, and these three names are refused from every other origin.
pub(crate) const SETUP_PROVIDER_COMMANDS: [&str; 3] = [
    "provider_key_status",
    "provider_key_save",
    "provider_key_forget",
];

fn is_setup_provider_command(command: &str) -> bool {
    SETUP_PROVIDER_COMMANDS.contains(&command)
}

/// Route by command name and originating window label.
///
/// `setup_` and the exact [`SETUP_PROVIDER_COMMANDS`] set are dispatched only to
/// the setup window; every other command is refused from the setup window even
/// during the activation transition. The setup/app handler sets are disjoint, so
/// this is a dispatch and a denial, not a second command surface: the provider
/// commands are registered on the setup handler only and are denied (not
/// forwarded) from main/pet/overlay.
pub(crate) fn route_command(command: &str, origin: &str) -> Route {
    if command.starts_with("setup_") || is_setup_provider_command(command) {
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

/// Commands that can create, map, move, resize, focus, or emit into an app
/// window.
///
/// `open_main` is included because it can build a *visible* `main` when the
/// label is absent as well as show/focus an existing one; the overlay commands
/// can map and move the dormant panel. These are exactly the `Route::App`
/// commands that must not run against a half-published surface.
pub(crate) fn is_view_command(command: &str) -> bool {
    matches!(
        command,
        "toggle_overlay" | "resize_overlay" | "open_main" | "debug_computer_card"
    )
}

/// The complete `Route::App` admission predicate.
///
/// Transport/bridge commands (including the eager first `bridge_backend`
/// query) need only `Active`: the bridge owns the transport those commands use.
/// View commands additionally need the private publication readiness flag, and
/// every command still requires `Active`, so a committed Quit or failed setup
/// closes both classes.
pub(crate) fn app_command_permitted(command: &str, active: bool, surface_ready: bool) -> bool {
    active && (!is_view_command(command) || surface_ready)
}

/// Global-shortcut guard for the bundled shell.
///
/// The shortcut is registered by `install_window_effects` while the app windows
/// are still hidden, so a press before publication must not map the dormant
/// panel. Ordinary default/`local-dev` builds do not compile this module and
/// keep their existing unguarded handler.
#[cfg_attr(
    not(all(
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    )),
    allow(dead_code)
)]
pub(crate) fn view_surface_ready(app: &AppHandle) -> bool {
    app.try_state::<SetupDesktop>()
        .is_some_and(|state| state.activated() && state.surface_ready())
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
#[cfg_attr(
    all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    ),
    allow(dead_code)
)]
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

/// The same one-way commitment used by the qualification worker, which runs on
/// a plain thread while the phase is shared through this module.
fn try_begin_activation_on(phase: &AtomicU8) -> bool {
    phase
        .compare_exchange(
            PHASE_SETUP,
            PHASE_ACTIVATING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Roll back an activation commitment that never published. Only the exact
/// `Activating` phase may return to `Setup`; a committed `Quit` is terminal and
/// is never reopened. Called by the qualification worker on its plain thread
/// when main-thread scheduling or publication fails before exposure.
#[cfg_attr(
    not(any(
        test,
        all(
            feature = "local-qualification",
            target_os = "linux",
            target_arch = "x86_64"
        )
    )),
    allow(dead_code)
)]
fn abort_activation_on(phase: &AtomicU8) -> bool {
    phase
        .compare_exchange(
            PHASE_ACTIVATING,
            PHASE_SETUP,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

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
    /// True exactly after every app window and shared effect is installed and
    /// the published surface was shown. View-mutating app commands need this
    /// in addition to `Active`; the bridge/transport commands do not.
    surface_ready: AtomicBool,
    /// First nonzero requested exit code. Preserved across the qualification
    /// owner's final request so a failed launch cannot be masked by a later
    /// zero-code quit.
    exit_code: AtomicI32,
    verified_initial: bool,
    can_inspect: AtomicBool,
    gate: ActionGate,
    /// Retained explicit Local choice for the ordinary bundled admission path.
    /// Set only by `ChooseLocal`, cleared by `UseHosted` or a committed Quit.
    /// `Retry` reuses it so a failed Local intent can be retried without a
    /// second explicit choice; `Inspect` and status reads never create it.
    /// The private qualification path tracks its own sign-in intent instead.
    #[cfg(not(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    )))]
    local_choice: AtomicBool,
    resolver: ResourceResolver,
    flow: Mutex<Option<SetupFlow>>,
    data_dir: Mutex<Option<PathBuf>>,
    /// The same keyring-backed store managed as Tauri state on this path. Held
    /// here so the worker's admission authority can reach it without an IPC
    /// surface; cloning shares the keyring handle, never the key material.
    /// The private qualification path keeps its original state layout.
    #[cfg(not(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    )))]
    provider_keys: Mutex<Option<ProviderKeys>>,
    app_windows: Mutex<Vec<WindowConfig>>,
    #[cfg(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    ))]
    qualification: qualification::Qualification,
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
            surface_ready: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            verified_initial,
            can_inspect: AtomicBool::new(false),
            gate: ActionGate::default(),
            #[cfg(not(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            )))]
            local_choice: AtomicBool::new(false),
            resolver,
            flow: Mutex::new(None),
            data_dir: Mutex::new(None),
            #[cfg(not(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            )))]
            provider_keys: Mutex::new(None),
            app_windows: Mutex::new(app_windows),
            #[cfg(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            qualification: qualification::Qualification::new(),
        }
    }

    fn status(&self) -> SetupStatus {
        status_from_code(self.status.load(Ordering::Relaxed))
    }

    fn set_status(&self, status: SetupStatus) {
        self.status.store(status_code(status), Ordering::Relaxed);
    }

    /// Record the first nonzero exit code requested for this process. Later
    /// zero or nonzero requests never replace it.
    fn record_exit_code(&self, code: i32) {
        if code != 0 {
            let _ = self
                .exit_code
                .compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    /// The preserved exit code, or zero when none was requested.
    fn exit_code(&self) -> i32 {
        self.exit_code.load(Ordering::SeqCst)
    }

    /// Request the process exit with this code, preserving any earlier nonzero
    /// request. Used by the qualification owner's final request and by the
    /// ordinary Quit completions.
    fn exit_with(&self, app: &AppHandle, code: i32) {
        self.record_exit_code(code);
        let preserved = self.exit_code();
        app.exit(if preserved != 0 { preserved } else { code });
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

    /// True once the app surface was actually shown. Monotonic; the lifecycle
    /// check stays authoritative, so a later Quit closes every command even
    /// while this remains set.
    fn surface_ready(&self) -> bool {
        self.surface_ready.load(Ordering::Acquire)
    }

    /// Set only after `show` returned for every configured app window on the
    /// application thread. Never set by a Quit or failed publication.
    fn mark_surface_ready(&self) {
        self.surface_ready.store(true, Ordering::Release);
    }

    /// Setup actions are legal only before the one-way activation commit.
    fn action_permitted(&self) -> bool {
        self.lifecycle() == Lifecycle::Setup
    }

    /// Linearized activation commitment. Returns true for exactly one caller;
    /// a Quit that commits first makes this fail.
    fn try_begin_activation(&self) -> bool {
        try_begin_activation_on(&self.phase)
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
                // No new work after Quit: cancel an in-flight qualification
                // attempt before returning so sign-in/preflight/prepare gates
                // observe the stop instead of spawning a later stage.
                #[cfg(all(
                    feature = "local-qualification",
                    target_os = "linux",
                    target_arch = "x86_64"
                ))]
                self.qualification.cancel_pending_attempt();
                // A committed Quit drops the retained Local choice, so nothing
                // can inherit a consenting intent after the user stopped setup.
                #[cfg(not(all(
                    feature = "local-qualification",
                    target_os = "linux",
                    target_arch = "x86_64"
                )))]
                self.local_choice.store(false, Ordering::Release);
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
        // The bundled shell manages this state too. It is the state the setup
        // window's provider-key commands read and write, and the same handle the
        // Rust admission authority consults for a Local launch.
        // The private qualification path keeps its original startup sequence.
        #[cfg(not(all(
            feature = "local-qualification",
            target_os = "linux",
            target_arch = "x86_64"
        )))]
        if let Ok(keys) = ProviderKeys::for_app(app) {
            if let Ok(mut slot) = self.provider_keys.lock() {
                *slot = Some(keys);
            }
        }
    }

    /// A snapshot for the worker and for Tauri state registration. The clone
    /// shares the same keyring and metadata path; there is no key in the value.
    #[cfg(not(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    )))]
    pub(crate) fn provider_keys(&self) -> Option<ProviderKeys> {
        self.provider_keys.lock().ok()?.clone()
    }

    #[cfg(all(
        test,
        not(all(
            feature = "local-qualification",
            target_os = "linux",
            target_arch = "x86_64"
        ))
    ))]
    fn set_provider_keys_for_test(&self, keys: ProviderKeys) {
        if let Ok(mut slot) = self.provider_keys.lock() {
            *slot = Some(keys);
        }
    }

    /// Verify and run one serialized decision.
    ///
    /// The ordinary bundled build delegates to [`Self::decide_with`] so the
    /// admission inputs are testable. The private qualification opt-in keeps its
    /// original worker-thread sequence unchanged.
    fn decide(&self, action: SetupAction) -> SetupOutcome<GuardedLocal> {
        #[cfg(not(all(
            feature = "local-qualification",
            target_os = "linux",
            target_arch = "x86_64"
        )))]
        {
            self.decide_with(action, verify_runtime_root, start_local_session)
        }

        #[cfg(all(
            feature = "local-qualification",
            target_os = "linux",
            target_arch = "x86_64"
        ))]
        {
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

            let qualification = &self.qualification;
            let phase = &self.phase;
            let gate = &self.gate;
            flow.run_guarded(
                action,
                || verify_runtime_root(resource_dir.as_deref()),
                move |runtime| {
                    let data_dir = data_dir.as_deref().ok_or(SetupStatus::StateInvalid)?;
                    qualification::prepare_attempt(
                        qualification,
                        action,
                        runtime,
                        data_dir,
                        phase,
                        gate,
                    )
                },
                |prepared| qualification::authorize_marker_write(prepared),
                |prepared| qualification::arm_attempt(prepared),
            )
        }
    }

    /// The ordinary bundled decision with an injected package verifier and Local
    /// launcher.
    ///
    /// Production passes [`verify_runtime_root`] and [`start_local_session`];
    /// tests pass fakes so the exact admission inputs (consent included) are
    /// observable without an extracted package tree or a child process.
    ///
    /// The flow mutex is held across verification and the guarded start;
    /// `status()` never takes it. Verification is always the first thing the
    /// flow does, so a config/data error can never mask `runtime_invalid`.
    #[cfg(not(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    )))]
    fn decide_with<T>(
        &self,
        action: SetupAction,
        verify: impl FnOnce(Option<&Path>) -> Result<PathBuf, ()>,
        launch: impl FnOnce(
            PathBuf,
            &Path,
            &ProviderKeys,
            Option<ChooseLocal>,
        ) -> Result<T, SetupStatus>,
    ) -> SetupOutcome<T> {
        // Record the user's explicit mode choice before any state is opened: an
        // explicit Local choice survives a failed start so Retry reuses it,
        // Hosted drops it, and neither Inspect nor a status read creates it.
        self.record_mode_choice(action);
        let consent = self.consent_for(action);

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

        // A missing store is not a reason to launch: fail closed before any
        // keyring read or supervisor spawn.
        let keys = self.provider_keys();
        flow.run(
            action,
            move || verify(resource_dir.as_deref()),
            move |runtime| {
                let data_dir = data_dir.as_deref().ok_or(SetupStatus::StateInvalid)?;
                let keys = keys.ok_or(SetupStatus::ModelAccessUnavailable)?;
                launch(runtime, data_dir, &keys, consent)
            },
        )
    }

    /// Track the user's explicit mode choice. Only an explicit `ChooseLocal`
    /// creates the retained Local choice; `UseHosted` drops it. `Inspect`,
    /// status reads, and an implicit `Retry` are not choices and never create
    /// it.
    #[cfg(not(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    )))]
    fn record_mode_choice(&self, action: SetupAction) {
        match action {
            SetupAction::ChooseLocal => self.local_choice.store(true, Ordering::Release),
            SetupAction::UseHosted => self.local_choice.store(false, Ordering::Release),
            SetupAction::Inspect | SetupAction::Retry => {}
        }
    }

    /// True while an explicit Local choice is still the pending intent.
    #[cfg(not(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    )))]
    fn local_choice_retained(&self) -> bool {
        self.local_choice.load(Ordering::Acquire)
    }

    /// The consent handed to the admission authority for this action.
    ///
    /// Only an explicit `ChooseLocal` creates consent; `Retry` reuses the
    /// retained explicit choice it is retrying. `Inspect` and `UseHosted` never
    /// produce one.
    #[cfg(not(all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    )))]
    fn consent_for(&self, action: SetupAction) -> Option<ChooseLocal> {
        match action {
            SetupAction::ChooseLocal => Some(ChooseLocal::new()),
            SetupAction::Retry if self.local_choice_retained() => Some(ChooseLocal::new()),
            _ => None,
        }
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
fn blocked_state_outcome<T>(resource_dir: Option<&Path>) -> SetupOutcome<T> {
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

/// Admit a guarded Local start after verification and the app data path check.
/// The user key is read only after an explicit `ChooseLocal` consent; all
/// verification, path, supervisor, guard, and loopback checks stay downstream.
///
/// `app_data_dir` is Tauri's shared application data directory. It is never
/// passed to the supervisor: the launch uses the dedicated private leaf from
/// `private_local_state_root`, which is created or revalidated before the
/// configuration is built. That leaf is the only supervisor state root, so the
/// shared webview directory can never fail the `0700` check.
#[cfg_attr(
    all(
        feature = "local-qualification",
        not(test),
        target_os = "linux",
        target_arch = "x86_64"
    ),
    allow(dead_code)
)]
pub(crate) fn start_local_session(
    runtime: PathBuf,
    app_data_dir: &Path,
    keys: &ProviderKeys,
    consent: Option<ChooseLocal>,
) -> Result<LocalSession, SetupStatus> {
    start_local_session_with(runtime, keys, consent, move |runtime, adapter| {
        let state_dir = private_local_state_root(app_data_dir)?;
        let config = BundledLocalConfig::new(runtime, state_dir).map_err(|error| match error {
            RuntimeError::MissingPython | RuntimeError::InvalidPython => error,
            _ => RuntimeError::InvalidStateDir,
        })?;
        LocalSession::start_bundled(
            &config,
            LocalProviderAccess::user_key(adapter.into_access()),
        )
    })
}

/// The same ordered admission with an injected launcher. Production supplies
/// the guarded supervisor; tests supply a fake that counts spawns and inspects
/// the adapter without a child process.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn start_local_session_with<T, F>(
    runtime: PathBuf,
    keys: &ProviderKeys,
    consent: Option<ChooseLocal>,
    launch: F,
) -> Result<T, SetupStatus>
where
    F: FnOnce(PathBuf, UserKeyAdapter) -> Result<T, RuntimeError>,
{
    let mut admission = UserKeyAdmission::new(keys, consent);
    admit_and_launch(runtime, &mut admission, launch).map_err(|error| match error {
        StartError::Denied(_) => SetupStatus::ModelAccessUnavailable,
        StartError::Launch(error) => start_error_status(error),
    })
}

/// Dispatch an ordinary (non-qualification) setup action with the legacy
/// blocking-pool path.
///
/// Qualification-owned interactive actions never reach this function:
/// `prepare_action` registers their exit-blocking owner first and dispatches
/// them on the plain named thread. That path exists because the owner, sign-in,
/// guarded child spawn, install revalidation, and `arm` must never inherit a
/// Tokio runtime handle from `spawn_blocking`.
fn dispatch_worker(
    app: AppHandle,
    action: SetupAction,
    lease: ActionLease,
) -> Result<(), ActionLease> {
    // Ordinary bundled parity: the pre-qualification dispatch was exactly the
    // blocking pool. `spawn_blocking` has no synchronous rejection path.
    // Qualification-owned actions are dispatched by `prepare_action` through
    // the plain named worker and never reach this pool.
    tauri::async_runtime::spawn_blocking(move || run_worker(app, action, lease));
    Ok(())
}

/// Hold the lease in a slot the plain worker claims as its first action. If
/// thread creation fails the closure never runs, so the caller can take the
/// untouched lease back and publish the failure while still holding it.
#[cfg_attr(not(test), allow(dead_code))]
fn lease_slot(lease: ActionLease) -> Arc<Mutex<Option<ActionLease>>> {
    Arc::new(Mutex::new(Some(lease)))
}

#[cfg_attr(not(test), allow(dead_code))]
fn take_lease(slot: &Mutex<Option<ActionLease>>) -> Option<ActionLease> {
    // A panic while a slot guard was held must not strand the lease (and with
    // it the action gate) inside a poisoned mutex. Recovering with
    // `into_inner` preserves custody for the spawn-rejection path.
    match slot.lock() {
        Ok(mut slot) => slot.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

/// Hold the registration in a slot the plain worker claims as its first
/// action. A thread-creation failure must return both the untouched lease and
/// this registration so the caller can publish `start_failed` before releasing
/// either and unregistering the owner.
#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
fn registration_slot(
    registration: qualification::OwnerRegistration,
) -> Arc<Mutex<Option<qualification::OwnerRegistration>>> {
    Arc::new(Mutex::new(Some(registration)))
}

#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
fn take_registration(
    slot: &Mutex<Option<qualification::OwnerRegistration>>,
) -> Option<qualification::OwnerRegistration> {
    // Same custody rule as `take_lease`: a poisoned slot still owns the
    // registration and must release it through the normal failure path.
    match slot.lock() {
        Ok(mut slot) => slot.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

/// Spawn the plain named qualification worker while keeping the lease and the
/// owner registration recoverable if thread creation fails.
#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
fn spawn_plain_worker(
    app: AppHandle,
    action: SetupAction,
    lease: ActionLease,
    registration: qualification::OwnerRegistration,
) -> Result<(), (ActionLease, qualification::OwnerRegistration)> {
    let lease_slot = lease_slot(lease);
    let worker_lease_slot = Arc::clone(&lease_slot);
    let owner_slot = registration_slot(registration);
    let worker_owner_slot = Arc::clone(&owner_slot);
    let spawned = std::thread::Builder::new()
        .name("kelp-setup-action".to_owned())
        .spawn(move || {
            let Some(lease) = take_lease(&worker_lease_slot) else {
                // Unreachable (the slot is only locked here); fail closed
                // without leaving a stale `starting` and release exactly once.
                app.state::<SetupDesktop>()
                    .set_status(SetupStatus::StartFailed);
                drop(take_registration(&worker_owner_slot));
                return;
            };
            match take_registration(&worker_owner_slot) {
                Some(registration) => run_registered_worker(app, action, lease, registration),
                None => {
                    app.state::<SetupDesktop>()
                        .set_status(SetupStatus::StartFailed);
                }
            }
        });
    match spawned {
        Ok(_) => Ok(()),
        Err(_) => Err((
            take_lease(&lease_slot).expect("a failed spawn returns the untouched lease"),
            take_registration(&owner_slot)
                .expect("a failed spawn returns the untouched registration"),
        )),
    }
}

/// Run one registered qualification worker and bound any unwind to this plain
/// thread.
///
/// The worker body deliberately borrows both the lease and the registration
/// from this frame. A panic therefore unwinds the body (running the explicit
/// stop/reap in its `Drop`s) but leaves the lease held and the registration
/// un-released for the followup, so the failure can be published without a
/// successor overwriting it and the exit counter cannot leak.
#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
fn run_registered_worker(
    app: AppHandle,
    action: SetupAction,
    lease: ActionLease,
    mut owner: qualification::OwnerRegistration,
) {
    let mut lease = Some(lease);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_worker_body(&app, action, &mut lease, &mut owner);
    }));
    if unwound.is_err() {
        qualification::finish_unwound_worker(&app, &mut owner, &mut lease);
    }
}

fn spawn_action(app: AppHandle, action: SetupAction) {
    let lease = {
        let state = app.state::<SetupDesktop>();
        let ActionStart::Started(lease) = begin_action(&state) else {
            return;
        };
        lease
    };

    if let Err(lease) = dispatch_worker(app.clone(), action, lease) {
        // Still holding the lease: publish the failure before releasing it so
        // no successor can observe this worker's status as its own.
        app.state::<SetupDesktop>()
            .set_status(SetupStatus::StartFailed);
        drop(lease);
    }
}

fn run_worker(app: AppHandle, action: SetupAction, lease: ActionLease) {
    let mut lease = Some(lease);
    let mut owner = WorkerOwner::inactive();
    run_worker_body(&app, action, &mut lease, &mut owner);
}

/// The shared worker body for the ordinary blocking-pool path and the plain
/// registered qualification path.
///
/// Both the lease and the owner guard are borrowed from the caller so an unwind
/// cannot drop either before the failure is published. Normal completion takes
/// and drops the lease exactly once; `release` is idempotent on the guard.
fn run_worker_body(
    app: &AppHandle,
    action: SetupAction,
    lease: &mut Option<ActionLease>,
    owner: &mut WorkerOwner,
) {
    let (outcome, quit) = {
        let state = app.state::<SetupDesktop>();
        let outcome = state.decide(action);
        let quit = state.quit_requested();
        (outcome, quit)
    };
    match completion(outcome, quit) {
        Completion::Status(status) => {
            {
                let state = app.state::<SetupDesktop>();
                state.set_status(status);
            }
            // Publish status while still holding the lease, then release the
            // owner registration and the gate. A normal setup failure is
            // surfaced, never turned into an exit.
            owner.release();
            drop(lease.take());
            exit_if_quit_requested(app);
        }
        Completion::Exit => {
            // The dropped local already ran any explicit stop/reap.
            owner.release();
            drop(lease.take());
            exit_if_quit_requested(app);
        }
        Completion::ActivateLocal(local) => {
            #[cfg(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            {
                qualification::own_armed(app.clone(), local, lease, owner);
            }
            #[cfg(not(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            )))]
            {
                let lease = lease.take().expect("worker lease present once");
                let main_app = app.clone();
                let scheduled = app.run_on_main_thread(move || {
                    complete_local_activation(main_app, local, lease);
                });
                if scheduled.is_err() {
                    // The closure (owned session and lease) was dropped: the
                    // child is already reaped and the gate is free.
                }
            }
        }
        Completion::ActivateHosted => {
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
                owner.release();
                drop(lease.take());
                exit_if_quit_requested(app);
                return;
            }
            let lease = lease.take().expect("worker lease present once");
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
/// by a later Quit, but it can never be marked active after Quit. The bridge
/// and runtime are installed before the `Active` mark, and every app window is
/// built hidden only after it, so no app script can exist while the invoke
/// gate still refuses `Route::App`.
#[cfg_attr(
    all(
        feature = "local-qualification",
        target_os = "linux",
        target_arch = "x86_64"
    ),
    allow(dead_code)
)]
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
        state.exit_with(&app, 0);
        drop(state);
        drop(lease);
        return;
    }

    // The lease is held across the whole publication decision, window build,
    // effect installation, hidden cleanup, and visibility restore. Only after
    // `activate_local` returns is the gate released for the exit request.
    let publication = activate_local(&app, &state, session);
    drop(state);
    drop(lease);

    match publication {
        // Quit landed before publication: the already-installed Local runtime is
        // drained by the ordinary Exit teardown. Preserve any earlier nonzero
        // request.
        PublishOutcome::Quit => app.state::<SetupDesktop>().exit_with(&app, 0),
        PublishOutcome::Published => {
            close_setup_window(&app);
            exit_if_quit_requested(&app);
        }
        // The bridge/runtime may already be installed; the runtime's Exit drain
        // reaps the child. `fail_publication` already committed Quit and
        // recorded the first nonzero code, so no setup surface can reopen.
        PublishOutcome::Failed => app.state::<SetupDesktop>().exit_with(&app, 1),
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
        state.exit_with(&app, 0);
        drop(state);
        drop(lease);
        return;
    }

    // The lease is held across the whole publication decision, window build,
    // effect installation, hidden cleanup, and visibility restore.
    let publication = activate_hosted(&app, &state);
    drop(state);
    drop(lease);

    match publication {
        PublishOutcome::Quit => app.state::<SetupDesktop>().exit_with(&app, 0),
        PublishOutcome::Published => {
            close_setup_window(&app);
            exit_if_quit_requested(&app);
        }
        // `fail_publication` already committed Quit and recorded the first
        // nonzero code.
        PublishOutcome::Failed => app.state::<SetupDesktop>().exit_with(&app, 1),
    }
}

/// Drop the lease first, then re-read quit. If a quit raced the completion it
/// either saw the held lease and deferred to this read, or observed an
/// unlocked gate and exited itself.
fn exit_if_quit_requested(app: &AppHandle) {
    let state = app.state::<SetupDesktop>();
    if state.quit_requested() {
        state.exit_with(app, 0);
    }
}

/// The hidden form of one configured app window.
///
/// Every option except visibility is preserved verbatim so the eventual shown
/// window has exactly the configured label, URL, focus, and platform flags.
/// The returned flag records whether the original configuration asked for the
/// window to be visible once publication succeeds. The dormant overlay keeps
/// `visible = false` and therefore never appears.
///
/// Hiding is not a script or navigation pause: the webview document still
/// loads. Concrete protection comes from where this is called: ordinary/Hosted
/// call it only after `Active`, and the qualification Local publisher runs its
/// hidden build/effect/commit sequence entirely inside one GTK main-thread
/// callback.
fn hidden_for_publication(original: &WindowConfig) -> (WindowConfig, bool) {
    let mut config = original.clone();
    let visible = config.visible;
    config.visible = false;
    (config, visible)
}

/// Build the original app windows without exposing them. Each entry keeps
/// whether the original config asked for a visible window so publication can
/// restore exactly that visibility after the `Active` commitment. A build
/// failure destroys whatever was already built, so a fatal publication leaves
/// no half-created visible surface.
fn create_app_windows_hidden(app: &AppHandle) -> Result<Vec<(WebviewWindow, bool)>, ()> {
    let windows = app.state::<SetupDesktop>().take_app_windows();
    let mut built = Vec::with_capacity(windows.len());
    for original in &windows {
        let (config, visible) = hidden_for_publication(original);
        let window = match WebviewWindowBuilder::from_config(app, &config) {
            Ok(builder) => match builder.build() {
                Ok(window) => window,
                Err(_) => {
                    destroy_built(&built);
                    return Err(());
                }
            },
            Err(_) => {
                destroy_built(&built);
                return Err(());
            }
        };
        built.push((window, visible));
    }
    Ok(built)
}

fn destroy_built(windows: &[(WebviewWindow, bool)]) {
    for (window, _) in windows {
        let _ = window.destroy();
    }
}

/// Restore the original configured visibility after commitment. Windows that
/// were configured hidden stay hidden; the rest are shown now that the phase
/// is `Active`.
///
/// Focus is deliberately not touched here. Tao's `Window::new` sets GTK
/// `accept_focus` from `focusable && focused`; wry then calls webview
/// `grab_focus` when the configured `focus` is true. On the prior visible
/// construction the window was already mapped at that point. The publication
/// path now creates the same window hidden, so `grab_focus` happens while the
/// widget is unmapped, and the later `show()` only queues
/// `WindowRequest::Visible(true)` (`window.show_all()`). No source path proves
/// the compositor gives keyboard focus to the same widget after that mapping,
/// so effective native focus is **unverified** here. The configured `focus`
/// flag is preserved (including the dormant overlay's `focus: true`) and no
/// blanket `set_focus` is issued.
///
/// Private compositor acceptance (manual; not run in sealed tests):
/// launch the bundled binary under a private X11 or Wayland compositor,
/// complete Local/Hosted setup, and verify (a) the main window receives
/// keyboard focus and accepts typed input without an extra click, (b) the pet
/// is visible but unfocused, (c) the overlay remains unmapped, and (d) the
/// existing `open_main` path focuses main. Record compositor, WM, GTK, and
/// WebKitGTK versions with the result. A configured boolean is not evidence of
/// native focus.
fn show_app_windows(windows: &[(WebviewWindow, bool)]) {
    for (window, visible) in windows {
        if *visible {
            let _ = window.show();
        }
    }
}

fn destroy_app_windows(windows: &[(WebviewWindow, bool)]) {
    destroy_built(windows);
}

/// Outcome of the single main-thread app-surface publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishOutcome {
    /// Quit was already committed or was detected during construction or
    /// effect installation. Any hidden surface was destroyed and nothing was
    /// exposed.
    Quit,
    /// The windows and shared effects are installed and the configured
    /// visibility is restored.
    Published,
    /// A terminal construction or effect failure. Built surfaces were passed
    /// to the cleanup closure while hidden, and Quit is committed before the
    /// caller exits.
    Failed,
}

/// Publish the app surface after the backend/IPC state is installed and
/// `Active` committed, but before any app webview is constructed.
///
/// `Active` is backend/IPC readiness, not full GUI readiness. Opening
/// `Route::App` here is deliberate: the main webview's eager first
/// `bridge_backend` query must succeed as soon as the webview can run, so the
/// mark must precede `build`. The audit of the allowed invoke set is:
///
/// * The bridge commands (`bridge_backend`, `bridge_server_url`,
///   `bridge_hosted_session_generation`,
///   `bridge_sign_in`, `bridge_sign_out`, `bridge_api`, `bridge_open_stream`,
///   and `bridge_close_stream`) read `State<Bridge>`. `Bridge` owns the
///   `Arc<LocalTransport>` that Local IPC actually uses; the separately managed
///   `State<LocalRuntime>` exists only so `drain_local` can mark closed and
///   reap the child. No bridge command reads `LocalRuntime`. The caller
///   installs both before this helper, so transport IPC may open at `Active`.
/// * `open_main` can show/focus an existing `main` **or** build a visible
///   `main` when the label is absent; `toggle_overlay`/`resize_overlay` map and
///   move the dormant overlay; `debug_computer_card` emits into `main`. Those
///   view actions must not run until every window and shared effect exists and
///   the configured surface is shown, so they require the private
///   `surface_ready` flag in addition to `Active`.
/// * WebKit IPC and this helper both run on the GTK main loop, but that
///   same-loop dispatch is not treated as proof of ordering: an invoke queued
///   before publication may be delivered after the mark, so the phase and
///   readiness predicates admit it explicitly. The global-shortcut handler is
///   guarded by the same readiness predicate because registration happens
///   before the windows are shown.
/// * None reads overlay-blur state.
///
/// Do not move the mark after `build` (that reintroduces load-before-gate) or
/// before the caller manages the bridge/runtime (that opens the gate without
/// the state the commands require). Do not weaken the gate to hide this order.
///
/// Every window is built hidden and shown only after all windows and shared
/// effects succeeded. `build` owns the cleanup of anything it constructed
/// before returning `Err`. Quit is checked after the mark, after `build`, and
/// again immediately before `show`; a detected Quit destroys the surface while
/// hidden and returns without exposure. Only after `show` returns does the
/// readiness flag open the view commands. A construction/effect failure commits
/// Quit, records the first nonzero exit code, and leaves readiness unset.
fn publish_app_surface<W>(
    state: &SetupDesktop,
    build: impl FnOnce() -> Result<W, ()>,
    install_effects: impl FnOnce(&W) -> Result<(), ()>,
    show: impl FnOnce(&W),
    destroy: impl FnOnce(W),
) -> PublishOutcome {
    if !state.try_mark_active() {
        return PublishOutcome::Quit;
    }
    // A Quit that committed between the CAS and this read must not construct
    // any app window, even hidden.
    if state.quit_requested() {
        return PublishOutcome::Quit;
    }
    let built = build();
    // A Quit that landed during hidden construction wins before effects run,
    // even if construction also failed. `build` has already released anything
    // it constructed before returning `Err`; an `Ok` surface is freed here.
    if state.quit_requested() {
        if let Ok(surface) = built {
            destroy(surface);
        }
        return PublishOutcome::Quit;
    }
    let Ok(surface) = built else {
        return fail_publication(state);
    };
    let effects = install_effects(&surface);
    // Final check immediately before exposure. A Quit committed during effect
    // installation is terminal and the surface is freed while still hidden,
    // even if the effect installation also failed.
    if state.quit_requested() {
        destroy(surface);
        return PublishOutcome::Quit;
    }
    if effects.is_err() {
        destroy(surface);
        return fail_publication(state);
    }
    show(&surface);
    // Readiness is published only after every configured show returned. A
    // queued invoke that arrived while the surface was still hidden is denied
    // by the readiness arm even though `Active` already committed.
    state.mark_surface_ready();
    PublishOutcome::Published
}

/// Terminal publication failure: close the IPC/lifecycle gate before the
/// caller asks the runtime to exit, and never return to `Setup`.
fn fail_publication(state: &SetupDesktop) -> PublishOutcome {
    // Record before any exit request so a later zero-code Quit cannot mask the
    // terminal failure; an earlier nonzero request stays authoritative.
    state.record_exit_code(1);
    state.commit_quit();
    state.set_status(SetupStatus::StartFailed);
    PublishOutcome::Failed
}

/// Install the Local bridge/runtime, then publish the app surface behind the
/// one-way `Active` commitment. The bundled path deliberately never starts the
/// legacy global pointer poll used by the hosted desk pet.
fn activate_local(app: &AppHandle, state: &SetupDesktop, session: LocalSession) -> PublishOutcome {
    let LocalSession { runtime, transport } = session;
    let bridge = bridge::Bridge::local(transport, runtime.closed_flag());
    // `Active` must mean the bridge/runtime are actually installed: do not open
    // the app IPC gate over a failed manage (for example a stale prior install).
    if !app.manage(bridge) || !app.manage(runtime) {
        return fail_publication(state);
    }
    publish_app_surface(
        state,
        || create_app_windows_hidden(app),
        |_| crate::install_window_effects(app, DesktopBackend::Local).map_err(|_| ()),
        |windows: &Vec<(WebviewWindow, bool)>| show_app_windows(windows),
        |windows| destroy_app_windows(&windows),
    )
}

/// Install the Hosted bridge, then publish the app surface behind the one-way
/// `Active` commitment.
fn activate_hosted(app: &AppHandle, state: &SetupDesktop) -> PublishOutcome {
    if !app.manage(bridge::Bridge::new()) {
        return fail_publication(state);
    }
    publish_app_surface(
        state,
        || create_app_windows_hidden(app),
        |_| crate::install_window_effects(app, DesktopBackend::Hosted).map_err(|_| ()),
        |windows: &Vec<(WebviewWindow, bool)>| show_app_windows(windows),
        |windows| destroy_app_windows(&windows),
    )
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
        // Preserve an earlier nonzero request (for example a worker unwind or
        // fatal publication) instead of masking it with a user quit's zero.
        state.exit_with(app, 0);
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

/// The only backend bridge from the recovered setup surface. The five setup
/// commands are argument-free from the webview; Tauri injects app/state. The
/// three provider-key commands are registered on this handler too, so the
/// first-run credential form works in this window and nowhere else.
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
            // Register the interactive owner on this application thread before
            // the worker exists. An `ExitRequested` therefore always observes a
            // worker that owns or can still acquire the guarded resources, and
            // a spawn rejection below can unregister before returning.
            #[cfg(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            if qualification::owns_resources(action) {
                let registration =
                    qualification::OwnerRegistration::acquire(&state.qualification, action);
                return match spawn_plain_worker(app.clone(), action, lease, registration) {
                    Ok(()) => SetupStatus::Starting,
                    Err((lease, registration)) => {
                        // Still holding the lease: publish the failure, then
                        // release the registration and the gate so a successor
                        // starts clean.
                        state.set_status(SetupStatus::StartFailed);
                        let status = state.status();
                        drop(registration);
                        drop(lease);
                        status
                    }
                };
            }

            if let Err(lease) = dispatch_worker(app.clone(), action, lease) {
                // Still holding the lease: publish the failure, then release
                // so no successor can observe this worker's status as its own.
                state.set_status(SetupStatus::StartFailed);
                let status = state.status();
                drop(lease);
                return status;
            }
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
        crate::bridge::bridge_hosted_session_generation,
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
        setup_quit,
        crate::provider_key::provider_key_status,
        crate::provider_key::provider_key_save,
        crate::provider_key::provider_key_forget
    ];

    let app = match tauri::Builder::default()
        .manage(state)
        .plugin(crate::backend_plugin())
        .invoke_handler(move |invoke| {
            let origin = invoke.message.webview().label().to_string();
            let command = invoke.message.command().to_string();
            match route_command(&command, &origin) {
                Route::Setup => setup_invokes(invoke),
                Route::App => {
                    // Transport/bridge IPC continues at `Active`; view actions
                    // additionally wait for the hidden publication to finish.
                    // App windows are built hidden and only shown after the
                    // effects exist, so a webview that loads early must not be
                    // able to map, move, or rebuild the surface.
                    let webview = invoke.message.webview();
                    let state = webview.app_handle().state::<SetupDesktop>();
                    let permitted =
                        app_command_permitted(&command, state.activated(), state.surface_ready());
                    drop(state);
                    if permitted {
                        app_invokes(invoke)
                    } else {
                        invoke.resolver.reject(DENIED_MESSAGE);
                        true
                    }
                }
                Route::Deny => {
                    invoke.resolver.reject(DENIED_MESSAGE);
                    true
                }
            }
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let state = handle.state::<SetupDesktop>();
            #[cfg(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            state.qualification.capture_application_context();
            state.initialize(&handle);
            #[cfg(not(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            )))]
            if let Some(keys) = state.provider_keys() {
                // The setup window's provider-key commands require this managed
                // state; the same handle is the worker's admission authority.
                app.manage(keys);
            }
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
        #[cfg(all(
            feature = "local-qualification",
            target_os = "linux",
            target_arch = "x86_64"
        ))]
        if let tauri::RunEvent::ExitRequested { code, api, .. } = &event {
            if qualification::handle_exit_requested(handle, *code) {
                api.prevent_exit();
            }
        }
        if matches!(event, tauri::RunEvent::Exit) {
            crate::drain_local(handle);
            #[cfg(all(
                feature = "local-qualification",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            qualification::fallback_exit(handle);
        }
    });
}

#[cfg(test)]
mod tests;
