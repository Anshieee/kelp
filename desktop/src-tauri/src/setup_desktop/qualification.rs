//! Private setup-side qualification orchestration.
//!
//! This module is the one product caller of the reviewed qualification seam.
//! It composes, but does not redefine, `LaunchOwner`, `native_signin`, the GIO
//! browser hand-off, `ReadyLaunch`, and the loopback bridge. The ordinary setup
//! start (`start_local_session` with `UnconfiguredAdmission`) is untouched and
//! is still what every non-qualification build uses.
//!
//! # Interaction policy
//!
//! `Inspect` and every other non-selection action are deliberately
//! non-interactive. A remembered Local marker is intent, not a persisted
//! session: `Inspect` still verifies the package and reads the saved state in
//! `SetupFlow`, but it never opens a browser or starts sign-in. Only an
//! explicit `ChooseLocal`, or a `Retry` that `SetupFlow` already accepted from
//! its own saved-marker/pending-intent rules, reaches [`prepare_attempt`]. A
//! marker is never evidence of sign-in or consent.
//!
//! # Prepare, marker, arm
//!
//! [`prepare_attempt`] runs the owner's one sign-in, the typed admission, the
//! loopback bind, the guarded sidecar spawn, and the shared guard probe on the
//! setup worker's plain named thread. Its result is still unarmed: the listener
//! has not been polled and no revocation exists. `SetupFlow::run_guarded` then
//! calls [`authorize_marker_write`] and writes the first marker. That gate is
//! the authorization linearization point: a marker write authorized before a
//! concurrent Quit is allowed to finish, but Quit always publishes cancellation
//! to the attempt, so [`arm_attempt`] can never arm after it. No GTK wait or
//! lock is held across the filesystem write.
//!
//! [`arm_attempt`] performs the one fresh post-handshake access/policy/path
//! revalidation, rechecks the current attempt plus the held action lease and
//! the phase, commits the activation fence, rechecks again, and only then calls
//! `ActivationCandidate::arm`. A failed, denied, stale, or quitting save never
//! reaches this function; its prepared value is dropped (child reaped, no
//! revocation) by `SetupFlow`.
//!
//! # One plain owner
//!
//! The same plain setup worker that armed the launch keeps the owned
//! [`LocalRuntime`] child and the one [`ActiveStopHandle`] until cleanup. Only
//! the `LocalTransport` and the shared closed flag cross to the GTK thread to
//! install the renderer bridge, create the hidden app windows, mark `Active`,
//! and show those windows. The child is never moved to GTK and never
//! double-managed in Tauri app state. Publication reports one outcome over a
//! one-slot channel while the worker keeps the exact [`ActionLease`]; the wait
//! for that report has no local deadline and depends on the application loop
//! dispatching the queued callback.
//!
//! If scheduling the publication closure fails, the worker rolls the phase back
//! from `Activating` to `Setup` (never out of a committed Quit), drops the
//! unexposed resources on its own thread, and surfaces `start_failed` instead
//! of stranding the transition. A partial window/state failure after the bridge
//! install is fatal: the same owner commits Quit, blocks new renderer intake,
//! cleans up, and only then requests the final nonzero exit.
//!
//! The publication callback is contained at the GTK boundary itself. Tauri's
//! runtime-wry glue dispatches a queued `Message::Task(task)` by calling
//! `task()` directly on the GTK main loop, so a panic escaping this callback is
//! a panic across the runtime callback boundary and may abort the process; the
//! plain worker's outer `catch_unwind` cannot contain it. Only the callback body
//! runs inside the local guard, the acknowledgement sender stays outside it,
//! and a caught panic becomes one fixed `Fatal`. The body otherwise returns the
//! typed [`PublicationOutcome`]; a recoverable failure is never inferred from
//! an unwind.
//!
//! # Exit
//!
//! `ExitRequested` prevents synchronously only while a registered interactive
//! worker owns (or can still acquire) these resources. It immediately closes
//! renderer intake, cancels bridge streams, and wakes the owner. There is no
//! fixed "force exit after six seconds" path: final exit is requested only by
//! the owner after it marks the worker released, calls exactly one explicit
//! `ActiveStopHandle::stop`, and reaps the child on the plain thread. The first
//! nonzero requested exit code is preserved across that final request, which is
//! centralized through `SetupDesktop::exit_with`.
//!
//! A publication Quit after the hidden native windows were built tears those
//! windows down on the GTK thread instead of leaving them for process exit.
//! The native `main` Close path's raw zero exit is not modified: this build
//! intercepts every `ExitRequested`, reroutes one zero-shaped code to the
//! preserved nonzero value, and the owner waits for its bounded stop/reap
//! before requesting the final code.
//!
//! A forced `RunEvent::Exit` fallback cannot block or complete the owner's
//! bounded stop; it only publishes cancellation/shutdown and never invents a
//! revocation acknowledgement or spawns detached remote work.
//!
//! The registration itself is an RAII guard owned by the plain worker. If the
//! worker body unwinds, its armed values run the one explicit bounded stop and
//! child reap first; a bounded catch then settles the phase. A definitively
//! pre-handoff unwind may roll `Activating` back to `Setup` and stays
//! retryable; once publication may have been queued or started, or the phase
//! is `Active`, the catch commits Quit, closes renderer intake, releases the
//! registration, and requests a nonzero exit without reopening `Setup`.
//! Catching a local panic is not a remote revocation acknowledgement and the
//! followup never emits one.

#![cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    feature = "local-qualification",
    feature = "bundled-runtime"
))]

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use gio::glib;
use gtk::prelude::WidgetExt;
use tauri::{AppHandle, Manager, WebviewWindow};
use tokio::time::Instant;

use crate::bridge;
use crate::local_qualification::{
    embedded_profile, native_sign_in, ActiveStopHandle, AdmissionError, BridgeCancellation,
    BridgeServerError, GatewayClientError, GatewayRefusal, GioBrowserOpener, LaunchError,
    LaunchOwner, PreparedLaunch, SignInAcceptError, SignInFailure, StopReport,
};
use crate::local_runtime::{DesktopBackend, LocalRuntime, LocalSession};
use crate::local_transport::LocalTransport;
use crate::setup_flow::{SetupAction, SetupStatus};

use super::{ActionGate, ActionLease, Lifecycle, SetupDesktop};

/// One complete interactive qualification episode.
///
/// This is a UI episode bound, not a claim about any remote operation. The
/// synchronous sign-in/preflight/sidecar stages are bounded by
/// [`SIGN_IN_BUDGET`] and the final revalidation by [`REVALIDATE_BUDGET`]; the
/// two together stay strictly under this episode.
pub(super) const ATTEMPT_EPISODE: Duration = Duration::from_secs(180);
/// Bound for preflight, the one browser hand-off, the callback, exchange, and
/// bootstrap, and for the guarded child spawn that shares the same deadline.
pub(super) const SIGN_IN_BUDGET: Duration = Duration::from_secs(120);
/// Fresh bound for the one post-handshake install revalidation.
pub(super) const REVALIDATE_BUDGET: Duration = Duration::from_secs(30);

/// Pure interaction eligibility. Only an explicit Local choice or a Retry the
/// caller has already accepted reaches sign-in. `Inspect` is always a no-op
/// with respect to providers, browser, and persisted credentials.
pub(super) fn sign_in_allowed(action: SetupAction) -> bool {
    matches!(action, SetupAction::ChooseLocal | SetupAction::Retry)
}

/// The actions whose worker owns (or can acquire) the guarded child, stop
/// handle, and renderer bridge. Registration happens on the application thread
/// before the worker is spawned, so an exit request cannot slip between spawn
/// and ownership publication.
pub(super) fn owns_resources(action: SetupAction) -> bool {
    sign_in_allowed(action)
}

/// Map one frozen admission refusal onto the bounded setup status vocabulary.
///
/// No status carries an account identifier, policy version, bearer, endpoint,
/// path, or OS detail. Consent is never recorded here; `ConsentRequired` is
/// reported as unavailable provider access and the surface has no consent
/// action.
fn admission_status(error: AdmissionError) -> SetupStatus {
    match error {
        AdmissionError::PreviewNotEnabled
        | AdmissionError::PreviewExpired
        | AdmissionError::ConsentRequired
        | AdmissionError::ServicePaused
        | AdmissionError::SessionExpired
        | AdmissionError::InvalidSession => SetupStatus::ModelAccessUnavailable,
        _ => SetupStatus::StartFailed,
    }
}

/// Map one frozen sign-in failure onto the bounded setup status vocabulary.
fn sign_in_status(failure: SignInFailure) -> SetupStatus {
    match failure {
        SignInFailure::Bootstrap(GatewayClientError::Refused(
            GatewayRefusal::PreviewNotEnabled
            | GatewayRefusal::PreviewExpired
            | GatewayRefusal::ConsentRequired
            | GatewayRefusal::ServicePaused,
        ))
        | SignInFailure::Bootstrap(GatewayClientError::AccessExpired) => {
            SetupStatus::ModelAccessUnavailable
        }
        // Cancellation, expiry, browser abandonment, transport, protocol, and
        // every other class are ordinary failed attempts, never provider access.
        _ => SetupStatus::StartFailed,
    }
}

/// Map one owner refusal onto the same closed vocabulary.
fn launch_status(error: LaunchError) -> SetupStatus {
    match error {
        LaunchError::Admission(admission) => admission_status(admission),
        _ => SetupStatus::StartFailed,
    }
}

fn sign_in_accept_status(error: SignInAcceptError<SignInFailure>) -> SetupStatus {
    match error {
        SignInAcceptError::NestedRuntime => SetupStatus::StartFailed,
        SignInAcceptError::Attempt(failure) => sign_in_status(failure),
    }
}

/// Fixed, content-free native diagnostic. The only strings are the reviewed
/// fixed codes; no value is ever formatted.
fn emit_launch_failure(error: LaunchError) -> SetupStatus {
    eprintln!("kelp qualification: {}", error.code());
    launch_status(error)
}

/// The one native stop acknowledgement. The confirmation line is emitted only
/// for an exact [`StopReport`], and the fatal bridge retirement (when available
/// from the current owner API) is flagged on a separate fixed line. No other
/// native notification claims a stop outcome.
pub(super) fn emit_stop_report(report: StopReport) {
    if report.acknowledged() {
        eprintln!("kelp qualification: revocation_acknowledged");
    } else {
        eprintln!("kelp qualification: revocation_unconfirmed");
    }
    if matches!(report.bridge_stop(), Some(Err(BridgeServerError::Accept))) {
        eprintln!("kelp qualification: bridge_accept_fatal");
    }
}

/// The qualification exit-1 paths that used to end without a native line: a
/// fatal publication callback and each caught worker unwind that exits. Like
/// [`emit_launch_failure`], every line is one reviewed fixed code and no value
/// is formatted, so a wrapper that keeps stderr can name which path fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitDiagnostic {
    /// The publication callback reported `Fatal`.
    PublicationFatal,
    /// A caught unwind after publication may have started, or once `Active`.
    WorkerUnwindFatal,
    /// A caught unwind after Quit was already committed.
    WorkerUnwindTerminal,
    /// A recoverable caught unwind that a racing Quit turns into an exit.
    WorkerUnwindQuit,
    /// A caught unwind after the body had already released the action lease.
    WorkerUnwindLate,
}

impl ExitDiagnostic {
    const fn code(self) -> &'static str {
        match self {
            Self::PublicationFatal => "publication_fatal",
            Self::WorkerUnwindFatal => "worker_unwind_fatal",
            Self::WorkerUnwindTerminal => "worker_unwind_terminal",
            Self::WorkerUnwindQuit => "worker_unwind_quit",
            Self::WorkerUnwindLate => "worker_unwind_late",
        }
    }
}

fn emit_exit_diagnostic(diagnostic: ExitDiagnostic) {
    eprintln!("kelp qualification: {}", diagnostic.code());
}

/// Which fixed line names an unwind that requests the nonzero exit. Without
/// the lease the settlement is always `Fatal`; `Recoverable` only exits when a
/// Quit raced it.
fn unwind_exit_diagnostic(lease_held: bool, settlement: UnwindSettlement) -> ExitDiagnostic {
    if !lease_held {
        return ExitDiagnostic::WorkerUnwindLate;
    }
    match settlement {
        UnwindSettlement::Fatal => ExitDiagnostic::WorkerUnwindFatal,
        UnwindSettlement::Terminal => ExitDiagnostic::WorkerUnwindTerminal,
        UnwindSettlement::Recoverable => ExitDiagnostic::WorkerUnwindQuit,
    }
}

// ---------------------------------------------------------------------------
// Armed pair and one-shot plain-thread teardown
// ---------------------------------------------------------------------------

/// One armed launch: the owned child/session plus the exact stop handle.
///
/// Constructed only after `ActivationCandidate::arm` succeeded, on the plain
/// setup worker. The owning worker keeps this value off the GTK thread until
/// the single explicit teardown. `Drop` is a last-resort plain-thread fallback
/// and is never the intended executable cleanup path.
pub(super) struct QualificationArmed {
    session: Option<LocalSession>,
    stop: Option<ActiveStopHandle>,
}

impl fmt::Debug for QualificationArmed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("QualificationArmed(..)")
    }
}

impl QualificationArmed {
    fn new(session: LocalSession, stop: ActiveStopHandle) -> Self {
        Self {
            session: Some(session),
            stop: Some(stop),
        }
    }

    /// Split the pair for the owning worker. The caller owns both halves and
    /// must run exactly one explicit stop followed by the child reap.
    fn into_parts(mut self) -> (LocalSession, ActiveStopHandle) {
        let session = self.session.take().expect("armed session present once");
        let stop = self.stop.take().expect("armed stop present once");
        (session, stop)
    }

    /// Explicit one-shot teardown: bounded stop first, then reap the child.
    fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if let Some(stop) = self.stop.take() {
            emit_stop_report(stop.stop());
        }
        if let Some(session) = self.session.take() {
            // Dropping the session closes and reaps the owned supervisor child.
            drop(session);
        }
    }
}

impl Drop for QualificationArmed {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// The armed halves the single owning worker retains until cleanup.
///
/// The transport is the only piece that moves to the GTK/application thread
/// for bridge installation; it is taken exactly once here and is `None` on the
/// owner afterwards. The child and the stop handle never leave this worker.
struct OwnerResources {
    /// Retained only so the unwind fallback can cancel renderer intake on the
    /// plain worker, where a panic may have bypassed the explicit path.
    app: AppHandle,
    runtime: Option<LocalRuntime>,
    transport: Option<LocalTransport>,
    stop: Option<ActiveStopHandle>,
}

impl OwnerResources {
    fn from_armed(armed: QualificationArmed, app: &AppHandle) -> Self {
        let (session, stop) = armed.into_parts();
        let LocalSession { runtime, transport } = session;
        Self {
            app: app.clone(),
            runtime: Some(runtime),
            transport: Some(transport),
            stop: Some(stop),
        }
    }

    fn closed_flag(&self) -> Arc<AtomicBool> {
        self.runtime
            .as_ref()
            .expect("owned runtime present until teardown")
            .closed_flag()
    }

    fn take_transport(&mut self) -> Option<LocalTransport> {
        self.transport.take()
    }

    /// Explicit teardown used by the owner: close the shared flag, cancel
    /// renderer registrations, drop any unexposed transport, consume the one
    /// stop, then reap the child.
    fn shutdown(mut self) {
        self.shutdown_inner();
    }

    /// The one retirement order. It is also the unwind fallback, so a panic
    /// after `arm` still requests exactly one bounded stop before the child is
    /// reaped. `take` on each half makes the normal path and a subsequent
    /// `Drop` idempotent.
    fn shutdown_inner(&mut self) {
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.mark_closed();
        }
        cancel_renderer(&self.app);
        // Drop the unexposed renderer transport before the child so no request
        // can race the close/reap path. Once publication succeeded this is
        // already `None` and the bridge owns that copy.
        drop(self.transport.take());
        if let Some(stop) = self.stop.take() {
            emit_stop_report(stop.stop());
        }
        drop(self.runtime.take());
    }
}

impl Drop for OwnerResources {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Close renderer intake and cancel every live stream. Thread-safe; called by
/// the owner on its plain thread and by the exit event on the application
/// thread before any bounded wait.
fn cancel_renderer(app: &AppHandle) {
    if let Some(bridge) = app.try_state::<bridge::Bridge>() {
        bridge.cancel_all_streams();
    }
}

// ---------------------------------------------------------------------------
// Attempt registry and prepare/arm split
// ---------------------------------------------------------------------------

struct AttemptState {
    generation: u64,
    cancel: Option<Arc<BridgeCancellation>>,
    active: bool,
}

struct AttemptToken {
    generation: u64,
    cancel: Arc<BridgeCancellation>,
    episode_start: Instant,
}

impl AttemptToken {
    fn is_current(&self, qualification: &Qualification) -> bool {
        !self.cancel.is_cancelled() && qualification.attempt_is_current(self.generation)
    }
}

/// One still-unarmed prepared launch plus the exact attempt context it was
/// prepared under.
///
/// The value is created on the plain setup worker, crosses the marker write
/// inside `SetupFlow::run_guarded`, and is consumed by [`arm_attempt`]. Its
/// `Drop` drops the child/handshake (no revocation) and finishes the attempt
/// generation, so every refused save and every early return leaves no live
/// authority behind.
pub(super) struct PreparedAttempt<'a> {
    qualification: &'a Qualification,
    generation: u64,
    cancel: Arc<BridgeCancellation>,
    episode_start: Instant,
    launch: Option<PreparedLaunch>,
    phase: &'a AtomicU8,
    gate: &'a ActionGate,
}

impl fmt::Debug for PreparedAttempt<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PreparedAttempt(..)")
    }
}

impl PreparedAttempt<'_> {
    fn is_current(&self) -> bool {
        !self.cancel.is_cancelled() && self.qualification.attempt_is_current(self.generation)
    }
}

impl Drop for PreparedAttempt<'_> {
    fn drop(&mut self) {
        self.qualification.finish_attempt(self.generation);
    }
}

/// The private, shared qualification state owned by `SetupDesktop`.
#[derive(Clone)]
pub(super) struct Qualification {
    inner: Arc<QualificationInner>,
}

impl fmt::Debug for Qualification {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Qualification(..)")
    }
}

struct QualificationInner {
    context: Mutex<Option<glib::MainContext>>,
    attempt: Mutex<AttemptState>,
    /// Registered interactive workers that own, or can still acquire, the
    /// guarded child/stop/bridge resources. Incremented on the application
    /// thread before a plain worker is spawned and decremented by that worker
    /// only after cleanup. Exit is intercepted exactly while this is nonzero.
    owners: AtomicUsize,
    /// The shared closed flag of the currently armed runtime, so the exit event
    /// can close renderer intake synchronously before the owner wakes.
    closed: Mutex<Option<Arc<AtomicBool>>>,
    /// Set by the exit event; the owning worker wakes, cleans up, and then
    /// requests the final exit.
    shutdown: Mutex<bool>,
    shutdown_wake: Condvar,
}

impl Qualification {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(QualificationInner {
                context: Mutex::new(None),
                attempt: Mutex::new(AttemptState {
                    generation: 0,
                    cancel: None,
                    active: false,
                }),
                owners: AtomicUsize::new(0),
                closed: Mutex::new(None),
                shutdown: Mutex::new(false),
                shutdown_wake: Condvar::new(),
            }),
        }
    }

    /// Capture the already-running GTK-owned application context exactly once.
    ///
    /// Called from Tauri's `setup` closure on the GTK main thread. No context,
    /// loop, or thread is created here.
    pub(super) fn capture_application_context(&self) {
        if let Ok(mut slot) = self.inner.context.lock() {
            if slot.is_none() {
                *slot = Some(glib::MainContext::default());
            }
        }
    }

    fn context(&self) -> Option<glib::MainContext> {
        self.inner.context.lock().ok().and_then(|slot| slot.clone())
    }

    /// Register one interactive worker before spawning it. Called on the
    /// application thread, so the exit handler observes it before any event
    /// can race the spawn.
    ///
    /// The returned guard is the registration's lifetime. It keeps the manual
    /// counter from leaking when the worker body unwinds, and its `Drop` runs
    /// only after the worker's own values (armed pair, owner resources) have
    /// unwound and performed their explicit teardown.
    #[must_use]
    pub(super) fn register_worker(&self) -> OwnerRegistration {
        self.inner.owners.fetch_add(1, Ordering::SeqCst);
        OwnerRegistration {
            qualification: Some(self.clone()),
            handoff_may_have_started: false,
        }
    }

    fn release_worker(&self) {
        let _ = self
            .inner
            .owners
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |owners| {
                Some(owners.saturating_sub(1))
            });
        if self.inner.owners.load(Ordering::SeqCst) == 0 {
            if let Ok(mut slot) = self.inner.closed.lock() {
                *slot = None;
            }
        }
    }

    /// True while a worker owns or can still acquire the guarded resources.
    pub(super) fn owner_outstanding(&self) -> bool {
        self.inner.owners.load(Ordering::SeqCst) != 0
    }

    /// Store the armed runtime's closed flag so the exit event can close
    /// renderer intake without reaching the worker-owned runtime.
    fn store_closed(&self, closed: Arc<AtomicBool>) {
        if let Ok(mut slot) = self.inner.closed.lock() {
            *slot = Some(closed);
        }
    }

    fn close_renderer_intake(&self) {
        if let Ok(slot) = self.inner.closed.lock() {
            if let Some(closed) = slot.as_ref() {
                closed.store(true, Ordering::SeqCst);
            }
        }
    }

    fn request_shutdown(&self) {
        if let Ok(mut requested) = self.inner.shutdown.lock() {
            *requested = true;
            self.inner.shutdown_wake.notify_all();
        }
    }

    fn wait_for_shutdown(&self) {
        if let Ok(mut requested) = self.inner.shutdown.lock() {
            while !*requested {
                match self.inner.shutdown_wake.wait(requested) {
                    Ok(guard) => requested = guard,
                    Err(_) => return,
                }
            }
        }
    }

    fn begin_attempt(&self) -> Option<AttemptToken> {
        let mut attempt = self.inner.attempt.lock().ok()?;
        if let Some(previous) = attempt.cancel.take() {
            previous.request_cancel();
        }
        attempt.generation = attempt.generation.wrapping_add(1);
        let cancel = Arc::new(BridgeCancellation::new());
        attempt.cancel = Some(Arc::clone(&cancel));
        attempt.active = true;
        Some(AttemptToken {
            generation: attempt.generation,
            cancel,
            episode_start: Instant::now(),
        })
    }

    fn attempt_is_current(&self, generation: u64) -> bool {
        self.inner
            .attempt
            .lock()
            .map(|attempt| {
                attempt.active
                    && attempt.generation == generation
                    && attempt
                        .cancel
                        .as_ref()
                        .is_some_and(|cancel| !cancel.is_cancelled())
            })
            .unwrap_or(false)
    }

    fn finish_attempt(&self, generation: u64) {
        if let Ok(mut attempt) = self.inner.attempt.lock() {
            if attempt.generation == generation {
                attempt.active = false;
                attempt.cancel = None;
            }
        }
    }

    /// Publish cancellation for one in-flight interactive attempt as soon as
    /// Quit commits. The owning worker performs the one bounded stop/reap.
    pub(super) fn cancel_pending_attempt(&self) {
        if let Ok(attempt) = self.inner.attempt.lock() {
            if attempt.active {
                if let Some(cancel) = attempt.cancel.as_ref() {
                    cancel.request_cancel();
                }
            }
        }
    }
}

/// One interactive worker's exit-blocking registration.
///
/// Created on the application thread before the plain worker is spawned and
/// moved into that worker. `release` is idempotent; `Drop` is the last-resort
/// release for a body that unwound. It only releases the count: the guard is
/// always held outside the worker's armed values, so their own `Drop` performs
/// the one bounded stop and child reap before this registration is released.
pub(super) struct OwnerRegistration {
    /// `Some` exactly while the counter is held. Taking it makes release
    /// exactly-once even if both an explicit release and `Drop` run.
    qualification: Option<Qualification>,
    /// Monotonic, per-worker publication handoff marker. Set on the plain
    /// worker immediately before the first `run_on_main_thread` that can
    /// enqueue `publish_on_application_thread`. It is never cleared: once
    /// true, an unwind cannot prove that no callback is queued or running, so
    /// the phase may not be rolled back to `Setup`.
    handoff_may_have_started: bool,
}

impl OwnerRegistration {
    /// Inert guard for an action that does not own (or acquire) the guarded
    /// resources. It never increments or decrements the counter.
    pub(super) fn inactive() -> Self {
        Self {
            qualification: None,
            handoff_may_have_started: false,
        }
    }

    /// Record that publication may now be queued or running on GTK. Called
    /// before `run_on_main_thread`, so a panic inside the scheduling call is
    /// already on the conservative side of the boundary.
    pub(super) fn mark_handoff_may_have_started(&mut self) {
        self.handoff_may_have_started = true;
    }

    /// True once this worker has attempted the GTK handoff. Monotonic.
    pub(super) fn handoff_may_have_started(&self) -> bool {
        self.handoff_may_have_started
    }

    /// Register only the actions whose worker owns the guarded resources.
    pub(super) fn acquire(qualification: &Qualification, action: SetupAction) -> Self {
        if owns_resources(action) {
            qualification.register_worker()
        } else {
            Self::inactive()
        }
    }

    /// Release after cleanup and failure publication. Idempotent.
    pub(super) fn release(&mut self) {
        if let Some(qualification) = self.qualification.take() {
            qualification.release_worker();
        }
    }
}

impl Drop for OwnerRegistration {
    fn drop(&mut self) {
        self.release();
    }
}

fn revalidate_deadline(episode_start: Instant) -> Instant {
    let episode_end = episode_start + ATTEMPT_EPISODE;
    let budget_end = Instant::now() + REVALIDATE_BUDGET;
    if budget_end < episode_end {
        budget_end
    } else {
        episode_end
    }
}

// ---------------------------------------------------------------------------
// The one interactive prepare path
// ---------------------------------------------------------------------------

/// Run the explicit interactive preparation on the current plain setup worker.
///
/// This blocks and must be called outside every Tokio runtime context. It
/// performs sign-in, admission, bind, the guarded sidecar spawn, and the shared
/// guard probe. It starts no `accept` loop and returns a still-unarmed
/// [`PreparedAttempt`]. Callers that do not reach [`arm_attempt`] drop it, which
/// reaps the child without revocation or remote work.
pub(super) fn prepare_attempt<'a>(
    qualification: &'a Qualification,
    action: SetupAction,
    runtime: PathBuf,
    app_data: &Path,
    phase: &'a AtomicU8,
    gate: &'a ActionGate,
) -> Result<PreparedAttempt<'a>, SetupStatus> {
    if !sign_in_allowed(action) {
        // `Inspect` and any non-selection action stay non-interactive. The
        // caller renders this as the first-run choice without contacting a
        // provider, opening a browser, or rewriting saved state.
        return Err(SetupStatus::Choose);
    }
    if phase_is_quit(phase) {
        return Err(SetupStatus::StartFailed);
    }

    let token = qualification
        .begin_attempt()
        .ok_or(SetupStatus::StartFailed)?;
    // Close the small race where Quit committed after the pre-check but before
    // the attempt became visible to `cancel_pending_attempt`.
    if phase_is_quit(phase) {
        token.cancel.request_cancel();
    }

    match prepare_launch(qualification, &token, runtime, app_data, phase) {
        Ok(launch) => Ok(PreparedAttempt {
            qualification,
            generation: token.generation,
            cancel: token.cancel,
            episode_start: token.episode_start,
            launch: Some(launch),
            phase,
            gate,
        }),
        Err(status) => {
            qualification.finish_attempt(token.generation);
            Err(status)
        }
    }
}

fn prepare_launch(
    qualification: &Qualification,
    token: &AttemptToken,
    runtime: PathBuf,
    app_data: &Path,
    phase: &AtomicU8,
) -> Result<PreparedLaunch, SetupStatus> {
    if !token.is_current(qualification) || phase_is_quit(phase) {
        return Err(SetupStatus::StartFailed);
    }
    let context = qualification.context().ok_or(SetupStatus::StartFailed)?;
    let profile = embedded_profile().map_err(|_| SetupStatus::StartFailed)?;
    let mut opener = GioBrowserOpener::new(context);

    let owner = LaunchOwner::new(app_data, &runtime).map_err(emit_launch_failure)?;
    let sign_in_deadline = token.episode_start + SIGN_IN_BUDGET;
    // The factory forwards the exact deadline and cancellation supplied by
    // `accept_sign_in`; it substitutes nothing.
    let verified = owner
        .accept_sign_in(
            sign_in_deadline,
            Arc::clone(&token.cancel),
            |deadline, cancel| native_sign_in(&profile, deadline, cancel, &mut opener),
        )
        .map_err(sign_in_accept_status)?;

    if !token.is_current(qualification) || phase_is_quit(phase) {
        drop(verified);
        return Err(SetupStatus::StartFailed);
    }

    let prepared = owner.prepare(verified).map_err(emit_launch_failure)?;
    if !token.is_current(qualification) || phase_is_quit(phase) {
        drop(prepared);
        return Err(SetupStatus::StartFailed);
    }
    Ok(prepared)
}

/// Pure authorization decision for the first marker write.
fn marker_write_authorized(current: bool, quit: bool, gate_active: bool) -> bool {
    current && !quit && gate_active
}

/// The fresh attempt/quit/lease gate that must pass immediately before
/// `SetupFlow` writes the first marker.
///
/// This is the authorization linearization point: a Quit that lands after this
/// check may let the already-authorized write finish, but it always cancels the
/// attempt, so [`arm_attempt`] refuses and the marker remains intent only.
pub(super) fn authorize_marker_write(prepared: &PreparedAttempt<'_>) -> Result<(), SetupStatus> {
    if marker_write_authorized(
        prepared.is_current(),
        phase_is_quit(prepared.phase),
        prepared.gate.is_active(),
    ) {
        Ok(())
    } else {
        Err(SetupStatus::StartFailed)
    }
}

/// Consume the prepared value, run the one fresh install revalidation, commit
/// the activation fence, recheck, and arm on this plain worker.
///
/// Every post-commit refusal rolls the phase back from `Activating` to `Setup`
/// unless a Quit already owns the terminal phase, so a normal setup failure is
/// surfaced as a bounded status instead of a stranded transition.
pub(super) fn arm_attempt(
    mut prepared: PreparedAttempt<'_>,
) -> Result<QualificationArmed, SetupStatus> {
    if !prepared.is_current() || phase_is_quit(prepared.phase) || !prepared.gate.is_active() {
        return Err(SetupStatus::StartFailed);
    }
    let launch = prepared
        .launch
        .take()
        .expect("prepared launch present once");

    let candidate = match launch.revalidate_for_install(revalidate_deadline(prepared.episode_start))
    {
        Ok(candidate) => candidate,
        Err(error) => return Err(emit_launch_failure(error)),
    };
    if !prepared.is_current() || phase_is_quit(prepared.phase) || !prepared.gate.is_active() {
        return Err(SetupStatus::StartFailed);
    }

    // Linearize the one-way activation commitment on this plain worker under
    // the current lease/generation. Quit that wins first refuses here.
    if !super::try_begin_activation_on(prepared.phase) {
        return Err(SetupStatus::StateInvalid);
    }
    if !prepared.is_current() || phase_is_quit(prepared.phase) || !prepared.gate.is_active() {
        super::abort_activation_on(prepared.phase);
        return Err(SetupStatus::StartFailed);
    }

    let (session, stop) = match candidate.arm() {
        Ok(pair) => pair,
        Err(error) => {
            super::abort_activation_on(prepared.phase);
            return Err(emit_launch_failure(error));
        }
    };
    let armed = QualificationArmed::new(session, stop);

    // A Quit that raced `arm` is handled here, on the plain worker, never by a
    // pre-arm cancellation of the fresh active source.
    if prepared.cancel.is_cancelled() || phase_is_quit(prepared.phase) {
        armed.shutdown();
        return Err(SetupStatus::StartFailed);
    }

    Ok(armed)
}

fn phase_is_quit(phase: &AtomicU8) -> bool {
    phase.load(Ordering::SeqCst) == super::PHASE_QUIT
}

// ---------------------------------------------------------------------------
// Publication and the single owning worker
// ---------------------------------------------------------------------------

/// The bounded result of asking the application thread to publish one armed
/// launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicationOutcome {
    /// Bridge installed, windows created hidden, `Active` committed, and the
    /// original visibility restored.
    Activated,
    /// Quit won before commitment; nothing may be exposed.
    Quit,
    /// No app/bridge/window state was installed and the phase was not
    /// committed. The owner rolls back and surfaces `start_failed`.
    Retryable,
    /// The launch cannot be proven unexposed: the callback panicked after it
    /// may have installed the bridge or windows, or its queued closure was
    /// dropped before it could report. The owner commits Quit, closes renderer
    /// intake, tears down, and requests a nonzero exit.
    Fatal,
}

struct Publication {
    transport: LocalTransport,
    closed: Arc<AtomicBool>,
    result: SyncSender<PublicationOutcome>,
}

/// Take ownership of one armed pair on the plain setup worker.
///
/// The worker keeps the child and stop handle, hands only the transport and
/// closed flag to the application thread, waits for the callback's one reported
/// outcome while still holding the exact action lease, and then either waits
/// for the exit event or tears the launch down itself. That wait has no local
/// deadline; it depends on the application loop dispatching the queued
/// callback. All cleanup, including the single explicit stop, runs here, never
/// on GTK and never on a detached thread.
pub(super) fn own_armed(
    app: AppHandle,
    armed: QualificationArmed,
    lease: &mut Option<ActionLease>,
    owner: &mut OwnerRegistration,
) {
    let qualification = {
        let state = app.state::<SetupDesktop>();
        state.qualification.clone()
    };
    let mut resources = OwnerResources::from_armed(armed, &app);
    qualification.store_closed(resources.closed_flag());

    let outcome = match resources.take_transport() {
        // Unreachable for an armed launch; fail closed on the owning thread.
        None => PublicationOutcome::Fatal,
        Some(transport) => {
            let (result, receiver) = mpsc::sync_channel(1);
            let publication = Publication {
                transport,
                closed: resources.closed_flag(),
                result,
            };

            // Set the monotonic handoff marker before the scheduling call. A
            // panic inside `run_on_main_thread` may leave the closure queued,
            // already started, or dropped; only the pre-call state proves that
            // no callback exists.
            owner.mark_handoff_may_have_started();
            let main_app = app.clone();
            let scheduled = app.run_on_main_thread(move || {
                publish_on_application_thread(main_app, publication);
            });
            if scheduled.is_err() {
                // The closure and the publication value were dropped on this
                // plain worker. Nothing was exposed; roll the phase back and
                // surface an ordinary retryable failure.
                PublicationOutcome::Retryable
            } else {
                // This blocking read has no local deadline. Progress depends on
                // the application loop dispatching the queued task; it is not a
                // bounded acknowledgement and is not treated as one.
                match receiver.recv() {
                    Ok(outcome) => outcome,
                    // The queued closure was dropped without running (the main
                    // loop is shutting down), so it never sent. The production
                    // callback retains the sender outside its local unwind
                    // guard, so a publication panic no longer closes this
                    // channel. Nothing was installed by this callback, but the
                    // handoff already happened and the loop is tearing down;
                    // fail closed instead of retrying into a dead loop.
                    Err(_) => PublicationOutcome::Fatal,
                }
            }
        }
    };
    if outcome == PublicationOutcome::Activated {
        qualification.wait_for_shutdown();
    }

    finish_owner(&app, resources, outcome, owner);
    // The lease is held through status publication, cleanup, and the release
    // of the registration. On an unwind the outer worker wrapper still owns
    // this slot and publishes the failure while holding the lease.
    drop(lease.take());
}

/// Application-thread entry for one publication request.
///
/// Tauri's runtime-wry glue calls the queued task directly on the GTK main
/// loop. A panic that escapes here crosses the runtime callback boundary and
/// may abort the process, so the publication body is guarded locally; the
/// plain worker's outer `catch_unwind` runs on another thread and cannot see
/// this panic. The one-slot sender is destructured before the guard and is
/// retained outside it, so a caught panic still delivers exactly one fixed
/// `Fatal`.
fn publish_on_application_thread(app: AppHandle, publication: Publication) {
    let Publication {
        transport,
        closed,
        result,
    } = publication;

    // Only the body is asserted unwind-agnostic. `AppHandle` and the transport
    // are not required to be `UnwindSafe`, and nothing from a caught payload is
    // inspected: the containment helper maps every caught panic to `Fatal`.
    let body = std::panic::AssertUnwindSafe(move || publish_armed_launch(&app, transport, closed));
    contain_publication(result, body);
}

/// Run one publication body inside the GTK callback boundary and deliver
/// exactly one outcome.
///
/// The sender is passed by value but lives outside `catch_unwind`, so a panic
/// in `body` cannot close the acknowledgement channel. A caught panic is
/// always the single fixed [`PublicationOutcome::Fatal`]; it is never mapped
/// back to a recoverable outcome, because unwinding does not prove that the
/// bridge or windows were not partially installed.
fn contain_publication<F>(result: SyncSender<PublicationOutcome>, body: F)
where
    F: FnOnce() -> PublicationOutcome + std::panic::UnwindSafe,
{
    let outcome = match std::panic::catch_unwind(body) {
        Ok(outcome) => outcome,
        Err(_) => PublicationOutcome::Fatal,
    };
    // A disconnected receiver means the worker already tore down; ignoring the
    // send is the only safe reaction on the application thread.
    let _ = result.send(outcome);
}

/// Install the renderer bridge and windows, commit `Active`, and show the
/// original windows. Runs on the application/GTK thread only, inside
/// [`contain_publication`].
///
/// The child, the runtime, and the stop handle stay on the plain owner thread.
fn publish_armed_launch(
    app: &AppHandle,
    transport: LocalTransport,
    closed: Arc<AtomicBool>,
) -> PublicationOutcome {
    let (quit, activating) = {
        let state = app.state::<SetupDesktop>();
        (
            state.quit_requested(),
            state.lifecycle() == Lifecycle::Activating,
        )
    };

    if quit {
        return PublicationOutcome::Quit;
    }
    if !activating {
        return PublicationOutcome::Retryable;
    }
    if app.try_state::<LocalRuntime>().is_some() || app.try_state::<bridge::Bridge>().is_some() {
        return PublicationOutcome::Fatal;
    }

    let bridge = bridge::Bridge::local(transport, closed);
    if !app.manage(bridge) {
        return PublicationOutcome::Fatal;
    }

    let windows = match super::create_app_windows_hidden(app) {
        Ok(windows) => windows,
        Err(()) => return PublicationOutcome::Fatal,
    };

    publish_hidden_surface(
        windows,
        || app.state::<SetupDesktop>().quit_requested(),
        |windows| pre_size_pet(windows),
        || crate::install_window_effects(app, DesktopBackend::Local).map_err(|_| ()),
        || app.state::<SetupDesktop>().try_mark_active(),
        |windows| super::show_app_windows(windows),
        || {
            super::close_setup_window(app);
            app.state::<SetupDesktop>().mark_surface_ready();
        },
        |windows| super::destroy_app_windows(&windows),
    )
}

/// Apply the one pre-presentation size request to the exact hidden `pet`
/// WebKitGTK child.
///
/// Runs on the GTK main thread after the hidden windows were built and before
/// any shared window effect (including `place_pet`) or `show`. Only the
/// webview child widget gets the size request; the frameless native window is
/// left to the existing effect path.
///
/// `WebviewWindow::with_webview` returns after handing a message to
/// runtime-wry. On the GTK main thread runtime-wry dispatches inline, but it
/// silently ignores a message whose window/webview cannot be resolved, so
/// `Ok(())` alone is not evidence that the callback ran. The callback therefore
/// reports a positive acknowledgement only after it applied the request on the
/// calling thread to a still-unmapped widget. No blocking wait, retry, or
/// fallback is used; a missing, ambiguous, mapped, or unacknowledged pet is a
/// failure and takes the existing fatal effect path. The thread check is a
/// literal early return before the callback obtains or queries the GTK widget,
/// so a callback dispatched on another thread performs no native access.
fn pre_size_pet(surface: &[(WebviewWindow, bool)]) -> Result<(), ()> {
    let mut pets = surface.iter().filter(|(window, _)| window.label() == "pet");
    let (pet, _) = pets.next().ok_or(())?;
    if pets.next().is_some() {
        return Err(());
    }

    let caller_thread = std::thread::current().id();
    let applied = Arc::new(AtomicBool::new(false));
    let acknowledge = Arc::clone(&applied);
    let dispatched = pet
        .with_webview(move |webview| {
            let applied = pre_size_on_calling_thread(
                caller_thread,
                || webview.inner(),
                |widget| widget.is_mapped(),
                |widget| {
                    let pet_size = crate::PET_SIZE.round() as i32;
                    widget.set_size_request(pet_size, pet_size);
                },
            );
            if applied {
                acknowledge.store(true, Ordering::SeqCst);
            }
        })
        .map_err(|_| ());

    pre_size_accepted(dispatched, applied.load(Ordering::SeqCst))
}

/// Accept one pre-size dispatch only when runtime-wry accepted the message
/// *and* the callback reported that it applied the request.
///
/// `WebviewWindow::with_webview` returns `Ok` after handing a message to
/// runtime-wry, which silently ignores a message whose window/webview cannot be
/// resolved. `Ok` alone is therefore not evidence that the callback ran or that
/// the widget was resized; the positive acknowledgement is required.
fn pre_size_accepted(dispatched: Result<(), ()>, applied: bool) -> Result<(), ()> {
    if dispatched.is_ok() && applied {
        Ok(())
    } else {
        Err(())
    }
}

/// Run the entire pet GTK operation only on the thread that issued it.
///
/// The thread comparison is the first executable statement: a callback
/// dispatched anywhere else returns `false` without calling `open_widget`, so
/// no GTK object is obtained, queried, or mutated on a foreign thread. On the
/// calling thread an already mapped widget still refuses the resize and
/// reports no application.
fn pre_size_on_calling_thread<W>(
    caller_thread: std::thread::ThreadId,
    open_widget: impl FnOnce() -> W,
    is_mapped: impl FnOnce(&W) -> bool,
    apply: impl FnOnce(&W),
) -> bool {
    if std::thread::current().id() != caller_thread {
        return false;
    }
    let widget = open_widget();
    if is_mapped(&widget) {
        return false;
    }
    apply(&widget);
    true
}

/// Publish one already-built hidden surface.
///
/// Runs on the GTK thread for production but is otherwise a pure sequence over
/// its arguments, so the synthetic regression tests drive exactly the same
/// post-build outcome and cleanup contract without a window. Order and
/// precedence:
///
/// 1. Quit after the hidden build wins before the pet pre-size or any shared
///    effect runs.
/// 2. The exact hidden `pet` child gets its synchronous pre-size request.
/// 3. Quit is rechecked before any shared effect and before a pre-size error is
///    interpreted; a Quit that raced the request is `Quit`, never `Fatal`.
/// 4. Effects are installed.
/// 5. Quit after effects still wins before the `Active` mark.
/// 6. A real pre-size failure with no Quit, or an effect failure with no Quit,
///    is terminal, never success.
/// 7. A failed `Active` compare-exchange is a Quit.
/// 8. A Quit that races the successful mark wins before exposure.
/// 9. Only after `show` returned is readiness published.
///
/// Every path that does not reach `show` hands the built surface to `destroy`
/// exactly once, so hidden native windows are torn down on GTK instead of
/// waiting for owner/process exit.
fn publish_hidden_surface<W>(
    surface: W,
    quit: impl Fn() -> bool,
    pre_size: impl FnOnce(&W) -> Result<(), ()>,
    install_effects: impl FnOnce() -> Result<(), ()>,
    commit_active: impl FnOnce() -> bool,
    show: impl FnOnce(&W),
    mark_ready: impl FnOnce(),
    destroy: impl FnOnce(W),
) -> PublicationOutcome {
    if quit() {
        destroy(surface);
        return PublicationOutcome::Quit;
    }
    let pre_size_result = pre_size(&surface);
    // A Quit that landed while the pet request was issued takes precedence over
    // the pre-size result and over every shared effect.
    if quit() {
        destroy(surface);
        return PublicationOutcome::Quit;
    }
    if pre_size_result.is_err() {
        destroy(surface);
        return PublicationOutcome::Fatal;
    }
    let effects = install_effects();
    if quit() {
        destroy(surface);
        return PublicationOutcome::Quit;
    }
    if effects.is_err() {
        destroy(surface);
        return PublicationOutcome::Fatal;
    }
    if !commit_active() {
        destroy(surface);
        return PublicationOutcome::Quit;
    }
    // A Quit that races the successful mark still wins before exposure: the
    // built windows are destroyed while hidden instead of being shown and then
    // left to process exit.
    if quit() {
        destroy(surface);
        return PublicationOutcome::Quit;
    }
    show(&surface);
    mark_ready();
    PublicationOutcome::Activated
}

/// Commit Quit and block new app IPC for one terminal publication failure.
///
/// Runs on the plain owner thread after the callback reported `Fatal` and
/// before the one owned stop/reap. `commit_quit` prevents a new setup action
/// from starting or arming, and `close_renderer_intake` makes any bridge the
/// panicking callback managed refuse new renderer requests. The first nonzero
/// exit code is recorded here so the post-release exit request preserves it.
fn fail_closed_before_teardown(state: &SetupDesktop) {
    // Record the fatal priority first: a Quit (including a racing user quit)
    // must not outrun the terminal failure code.
    state.record_exit_code(1);
    emit_exit_diagnostic(ExitDiagnostic::PublicationFatal);
    state.commit_quit();
    state.qualification.close_renderer_intake();
    state.set_status(SetupStatus::StartFailed);
}

/// The single cleanup path for the owning worker.
///
/// The runtime/stop are consumed exactly once. Activation is rolled back only
/// for `Retryable`, where nothing was published and no Quit owns the phase.
/// After a `Fatal` report, Quit and renderer-intake closure are committed
/// before the owned stop/reap; release and the first nonzero exit follow. The
/// worker is released before any final exit request so the next
/// `ExitRequested` observes a cleaned-up owner and allows the exit.
///
/// Every final request is routed through [`SetupDesktop::exit_with`], which
/// records the fallback code (if any) and then exits with the preserved first
/// nonzero value. That keeps a zero-shaped exit from masking a recorded fatal
/// result, and always requests the preserved code exactly, so the event handler
/// reroutes at most once.
///
/// The native `main` close handler (`close_local_on_main_exit`) still calls
/// `AppHandle::exit(0)` directly. No close routing is changed here: in the
/// private qualification build every `ExitRequested` is intercepted by
/// [`handle_exit_requested`], which reroutes one zero-shaped code to the
/// preserved nonzero value (or makes the owner wait and then request it). Once
/// no owner remains, the only reachable raw close belongs to an `Active` app,
/// and a fatal publication already committed Quit and requested its own
/// nonzero exit before any app window was exposed. The ordinary bundled build
/// without the opt-in cannot record a nonzero code while `Active` for the same
/// reason. Default and `local-dev` builds do not compile this module.
fn finish_owner(
    app: &AppHandle,
    resources: OwnerResources,
    outcome: PublicationOutcome,
    owner: &mut OwnerRegistration,
) {
    match outcome {
        PublicationOutcome::Retryable => {
            let state = app.state::<SetupDesktop>();
            super::abort_activation_on(&state.phase);
            if !state.quit_requested() {
                state.set_status(SetupStatus::StartFailed);
            }
        }
        PublicationOutcome::Fatal => {
            // Terminal: record the first nonzero code, commit Quit, and close
            // renderer intake before the one owned stop/reap, so no new app IPC
            // can start and no renderer request can observe a half-published
            // launch. The callback may have managed a bridge and windows before
            // it panicked; cancel any live streams from this plain thread too.
            fail_closed_before_teardown(&app.state::<SetupDesktop>());
            cancel_renderer(app);
        }
        PublicationOutcome::Activated | PublicationOutcome::Quit => {}
    }

    resources.shutdown();
    // Retire first, then release: the exit handler only consults the
    // registration, so releasing before the one stop/reap would let the
    // process exit while the worker still owned the child.
    owner.release();

    let state = app.state::<SetupDesktop>();
    let quit = state.quit_requested();
    let preserved = state.exit_code();
    if let Some(code) = owner_exit_code(outcome, quit, preserved) {
        // Centralized final request: `exit_with` records a fallback nonzero for
        // a fatal outcome and exits with the preserved first nonzero code.
        state.exit_with(app, code);
    }
}

/// The one final-exit decision for the owning worker.
///
/// `Some(code)` means request the process exit with that code; `None` keeps the
/// setup surface live after a recoverable, non-quit failure. The caller must
/// already have stopped/reaped the child and released the registration.
fn owner_exit_code(outcome: PublicationOutcome, quit: bool, preserved: i32) -> Option<i32> {
    match outcome {
        PublicationOutcome::Activated | PublicationOutcome::Quit => Some(preserved),
        PublicationOutcome::Fatal => Some(if preserved != 0 { preserved } else { 1 }),
        PublicationOutcome::Retryable => quit.then_some(preserved),
    }
}

/// Followup for the one bounded caught unwind on the plain setup worker.
///
/// By the time this runs, unwinding has already dropped the worker body's
/// values. An armed pair or owner resources therefore performed their explicit
/// bounded stop and child reap before this followup. This function settles the
/// phase (rollback only with proof of no handoff), publishes the bounded
/// failure while the lease is still held, releases registration custody, and
/// retries the quit check. Fatal and terminal outcomes request a nonzero exit
/// after release; a recoverable pre-publication unwind leaves retry available
/// and does not record a permanent nonzero code. It never emits a stop report:
/// a caught panic is local recovery and proves nothing about remote revocation,
/// so it cannot assert an acknowledgement.
pub(super) fn finish_unwound_worker(
    app: &AppHandle,
    owner: &mut OwnerRegistration,
    lease: &mut Option<ActionLease>,
) {
    // Thread-safe and non-blocking: close renderer intake in case a bridge was
    // installed before the panic. The actual owned stop/reap already ran in
    // the unwinding `Drop`s on this plain thread.
    cancel_renderer(app);
    let Some(state) = app.try_state::<SetupDesktop>() else {
        // The application is already tearing down its state; there is nothing
        // left to publish or exit, but the custody slots must still be freed.
        owner.release();
        drop(lease.take());
        return;
    };

    let lease_held = lease.is_some();
    let settlement = settle_unwound_phase(&state, owner.handoff_may_have_started(), lease_held);
    if lease_held {
        // Status and exit-code publication stay under the action lease so a
        // successor cannot start and have its `starting` overwritten here.
        apply_unwind_settlement(&state, settlement);
        if settlement != UnwindSettlement::Recoverable {
            // Quit is committed, so a queued/stale callback can no longer
            // become Active. Set the shared closed flag and cancel any stream a
            // callback may have installed concurrently before we committed
            // Quit.
            state.qualification.close_renderer_intake();
            cancel_renderer(app);
        }
    } else {
        // The body freed the gate in its completion tail, so a successor may
        // already own Setup/Activating. Do not publish status or roll back;
        // treat the late panic as fatal and close intake for the exit.
        state.record_exit_code(1);
        state.qualification.close_renderer_intake();
        cancel_renderer(app);
    }
    owner.release();
    // The exit handler consults only the registration. Dropping the lease
    // before the recheck keeps the ordinary completion order; the quit read is
    // ordered after the release so a prevented exit cannot lose its wake.
    drop(lease.take());
    let quit = state.quit_requested();
    if unwind_requests_exit(settlement, quit) {
        emit_exit_diagnostic(unwind_exit_diagnostic(lease_held, settlement));
        // Preserves the first nonzero request, including a racing Quit's
        // terminal result and any earlier fatal publication.
        state.exit_with(app, 1);
    }
}

/// The phase result of settling a caught worker unwind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnwindSettlement {
    /// No GTK callback can exist and activation is either still `Setup` or was
    /// rolled back from `Activating`. Setup remains retryable.
    Recoverable,
    /// Publication may have started, or the phase is `Active`. Quit is
    /// committed and the process must exit nonzero.
    Fatal,
    /// Quit was already committed. Exit nonzero; never reopen Setup.
    Terminal,
}

/// Settle the phase before publishing the unwind result.
///
/// `Activating` alone is not proof that rollback is safe: a callback may be
/// queued or already running. Only the monotonic pre-handoff state allows the
/// compare-exchange back to `Setup`. Once a handoff may exist, or the app is
/// already `Active`, this commits Quit and never reopens Setup.
fn settle_unwound_phase(
    state: &SetupDesktop,
    handoff_may_have_started: bool,
    lease_held: bool,
) -> UnwindSettlement {
    if !lease_held {
        // The body already released the gate, so a successor may own any
        // phase. Never roll back or reopen anything; fail closed.
        state.commit_quit();
        return UnwindSettlement::Fatal;
    }
    if state.quit_requested() {
        return UnwindSettlement::Terminal;
    }
    if handoff_may_have_started || state.activated() {
        state.commit_quit();
        return UnwindSettlement::Fatal;
    }
    if super::abort_activation_on(&state.phase) {
        return UnwindSettlement::Recoverable;
    }
    // The compare-exchange lost. Quit or a publication callback won the race,
    // or activation was never committed (the phase is still `Setup`).
    if state.quit_requested() {
        UnwindSettlement::Terminal
    } else if state.activated() || state.lifecycle() == Lifecycle::Activating {
        state.commit_quit();
        UnwindSettlement::Fatal
    } else {
        UnwindSettlement::Recoverable
    }
}

/// Apply the bounded status/exit-code part of an unwind settlement.
///
/// Called while the action lease is still held. A recoverable pre-publication
/// unwind must not permanently record a nonzero code: a later clean retry may
/// still exit zero. Fatal and terminal outcomes record one nonzero request,
/// preserving any earlier nonzero value.
fn apply_unwind_settlement(state: &SetupDesktop, settlement: UnwindSettlement) {
    state.set_status(SetupStatus::StartFailed);
    if settlement != UnwindSettlement::Recoverable {
        state.record_exit_code(1);
    }
}

/// Whether this settlement must request the final exit.
///
/// A recoverable unwind only exits when a Quit raced it. Fatal and terminal
/// outcomes always exit nonzero, even without a user Quit.
fn unwind_requests_exit(settlement: UnwindSettlement, quit: bool) -> bool {
    settlement != UnwindSettlement::Recoverable || quit
}

// ---------------------------------------------------------------------------
// Exit interception
// ---------------------------------------------------------------------------

/// True while a registered interactive worker must be allowed to finish its
/// lifecycle before the process may exit. There is no timeout-based override.
fn exit_must_wait(owners: usize) -> bool {
    owners != 0
}

/// True when an exit request with this code would mask an earlier nonzero
/// terminal result. The first nonzero request is authoritative.
fn exit_code_must_be_rerouted(code: Option<i32>, preserved: i32) -> bool {
    preserved != 0 && code != Some(preserved)
}

/// Handle one `RunEvent::ExitRequested`.
///
/// Returns true when this event must be prevented and the registered owner will
/// request the final exit after cleanup. With no registered qualification
/// worker, the event is not rerouted: ordinary Local drain and Hosted exit keep
/// their existing behavior. The first nonzero requested code is recorded for
/// the owner's final request and a later zero-shaped request is rerouted once
/// so a reader cannot mask it.
pub(super) fn handle_exit_requested(app: &AppHandle, code: Option<i32>) -> bool {
    let (qualification, owners, preserved) = {
        let state = app.state::<SetupDesktop>();
        state.commit_quit();
        if let Some(code) = code {
            state.record_exit_code(code);
        }
        let qualification = state.qualification.clone();
        let owners = qualification.inner.owners.load(Ordering::SeqCst);
        (qualification, owners, state.exit_code())
    };

    if !exit_must_wait(owners) {
        if exit_code_must_be_rerouted(code, preserved) {
            // Request the preserved nonzero code and prevent this zero-shaped
            // event. The replacement event carries `Some(preserved)` and is
            // allowed through above.
            app.exit(preserved);
            return true;
        }
        return false;
    }

    // Event thread: close renderer intake immediately, then wake the owner.
    qualification.close_renderer_intake();
    cancel_renderer(app);
    qualification.request_shutdown();
    true
}

/// Idempotent forced-exit fallback (`RunEvent::Exit`).
///
/// This path cannot block for the owner's bounded stop and must not pretend it
/// did. It only publishes cancellation/shutdown; it never spawns a detached
/// stop thread, never invents a revocation acknowledgement, and makes no remote
/// cleanup claim.
pub(super) fn fallback_exit(app: &AppHandle) {
    let qualification = app.state::<SetupDesktop>().qualification.clone();
    if qualification.owner_outstanding() {
        qualification.close_renderer_intake();
        cancel_renderer(app);
        qualification.request_shutdown();
    }
}

// ---------------------------------------------------------------------------
// Tests: pure transition and ordering semantics only
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_is_never_interactive_and_explicit_actions_are() {
        assert!(!sign_in_allowed(SetupAction::Inspect));
        assert!(!sign_in_allowed(SetupAction::UseHosted));
        assert!(sign_in_allowed(SetupAction::ChooseLocal));
        assert!(sign_in_allowed(SetupAction::Retry));
        assert!(!owns_resources(SetupAction::Inspect));
        assert!(owns_resources(SetupAction::ChooseLocal));
    }

    #[test]
    fn interactive_budgets_stay_under_the_ui_episode() {
        assert!(SIGN_IN_BUDGET + REVALIDATE_BUDGET <= ATTEMPT_EPISODE);
        assert!(SIGN_IN_BUDGET < ATTEMPT_EPISODE);
        assert!(REVALIDATE_BUDGET < ATTEMPT_EPISODE);
    }

    #[test]
    fn status_mapping_is_closed_and_content_free() {
        // No-enrollment and consent are provider-unavailable, never a consent
        // action or an automatic Hosted fallback.
        assert_eq!(
            admission_status(AdmissionError::PreviewNotEnabled),
            SetupStatus::ModelAccessUnavailable
        );
        assert_eq!(
            admission_status(AdmissionError::ConsentRequired),
            SetupStatus::ModelAccessUnavailable
        );
        assert_eq!(
            admission_status(AdmissionError::PreviewExpired),
            SetupStatus::ModelAccessUnavailable
        );
        assert_eq!(
            admission_status(AdmissionError::ServicePaused),
            SetupStatus::ModelAccessUnavailable
        );
        assert_eq!(
            admission_status(AdmissionError::Cancelled),
            SetupStatus::StartFailed
        );
        assert_eq!(
            sign_in_status(SignInFailure::Cancelled),
            SetupStatus::StartFailed
        );
        assert_eq!(
            sign_in_status(SignInFailure::Deadline),
            SetupStatus::StartFailed
        );
        assert_eq!(
            sign_in_status(SignInFailure::Bootstrap(GatewayClientError::Refused(
                GatewayRefusal::ConsentRequired
            ))),
            SetupStatus::ModelAccessUnavailable
        );
        assert_eq!(
            sign_in_status(SignInFailure::Bootstrap(GatewayClientError::Refused(
                GatewayRefusal::InvalidToken
            ))),
            SetupStatus::StartFailed
        );
        assert_eq!(
            launch_status(LaunchError::Admission(AdmissionError::Storage)),
            SetupStatus::StartFailed
        );
        assert_eq!(
            launch_status(LaunchError::Cancelled),
            SetupStatus::StartFailed
        );
    }

    fn assert_send<T: Send>() {}

    #[test]
    fn armed_and_owner_values_cross_threads() {
        assert_send::<QualificationArmed>();
        assert_send::<Qualification>();
        assert_send::<OwnerRegistration>();
        assert_send::<PreparedLaunch>();
    }

    #[test]
    fn a_new_attempt_cancels_the_previous_and_rejects_its_generation() {
        let qualification = Qualification::new();
        let first = qualification.begin_attempt().expect("first attempt");
        assert!(first.is_current(&qualification));
        let first_generation = first.generation;

        let second = qualification.begin_attempt().expect("second attempt");
        assert!(
            first.cancel.is_cancelled(),
            "the predecessor cancellation must be published"
        );
        assert!(!qualification.attempt_is_current(first_generation));
        assert!(second.is_current(&qualification));

        qualification.finish_attempt(first_generation);
        assert!(!qualification.attempt_is_current(first_generation));
        assert!(second.is_current(&qualification));

        qualification.finish_attempt(second.generation);
        assert!(!second.is_current(&qualification));
    }

    #[test]
    fn marker_write_requires_a_current_attempt_a_live_lease_and_no_quit() {
        assert!(marker_write_authorized(true, false, true));
        assert!(
            !marker_write_authorized(false, false, true),
            "a stale attempt may not write the marker"
        );
        assert!(
            !marker_write_authorized(true, true, true),
            "Quit before the save authorization point must refuse the write"
        );
        assert!(
            !marker_write_authorized(true, false, false),
            "a released action lease may not write the marker"
        );
    }

    #[test]
    fn quit_cancels_the_in_flight_attempt_and_the_gate_refuses() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        let token = state
            .qualification
            .begin_attempt()
            .expect("interactive attempt");
        assert!(state.action_permitted());
        assert!(state.commit_quit());
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(
            token.cancel.is_cancelled(),
            "commit_quit must cancel the active qualification attempt"
        );
        assert!(!token.is_current(&state.qualification));
        assert!(!state.try_begin_activation());
    }

    #[test]
    fn an_owner_is_required_to_intercept_exit_and_release_is_idempotent() {
        let qualification = Qualification::new();
        assert!(!qualification.owner_outstanding());
        assert!(!exit_must_wait(0));

        let mut first = qualification.register_worker();
        let mut second = qualification.register_worker();
        assert!(qualification.owner_outstanding());
        assert!(
            exit_must_wait(1),
            "exit must wait while the owner may still own resources"
        );

        first.release();
        first.release();
        assert!(
            qualification.owner_outstanding(),
            "a second registration still holds the exit open"
        );
        second.release();
        second.release();
        assert!(
            !qualification.owner_outstanding(),
            "an extra release must not underflow the owner count"
        );
        assert!(!exit_must_wait(0));
    }

    /// Cleanup stand-in that records whether the registration was still held
    /// when the unwinding body's value dropped.
    struct RegistrationProbe {
        qualification: Qualification,
        observed: Arc<Mutex<Vec<bool>>>,
    }

    impl Drop for RegistrationProbe {
        fn drop(&mut self) {
            let held = self.qualification.owner_outstanding();
            if let Ok(mut observed) = self.observed.lock() {
                observed.push(held);
            }
        }
    }

    #[test]
    fn unwind_runs_owned_cleanup_before_the_registration_is_released() {
        let qualification = Qualification::new();
        let mut registration = OwnerRegistration::acquire(&qualification, SetupAction::ChooseLocal);
        assert!(qualification.owner_outstanding());
        let observed = Arc::new(Mutex::new(Vec::new()));
        let probe = RegistrationProbe {
            qualification: qualification.clone(),
            observed: Arc::clone(&observed),
        };
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _probe = probe;
            panic!("synthetic worker unwind");
        }));
        assert!(unwound.is_err(), "the simulated body must unwind");
        assert_eq!(
            observed.lock().expect("observed").as_slice(),
            &[true],
            "cleanup must run while the registration is still held"
        );
        assert!(
            qualification.owner_outstanding(),
            "the guard outlives the unwinding body"
        );
        registration.release();
        assert!(!qualification.owner_outstanding());
        drop(registration);
        assert!(
            !qualification.owner_outstanding(),
            "a second drop must not release the registration again"
        );
    }

    #[test]
    fn an_unwind_leaves_the_lease_held_for_the_followup() {
        // Mirrors `run_registered_worker`: both the lease and the registration
        // are borrowed from the outer frame. Unwinding therefore cannot free
        // the action gate, so the followup can publish `start_failed` without a
        // successor overwriting it.
        let qualification = Qualification::new();
        let gate = ActionGate::default();
        let mut lease = Some(gate.try_acquire().expect("action lease"));
        let mut owner = OwnerRegistration::acquire(&qualification, SetupAction::ChooseLocal);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _owner = &mut owner;
            let _lease = &mut lease;
            panic!("synthetic worker unwind");
        }));
        assert!(unwound.is_err());
        assert!(
            gate.is_active(),
            "the lease must outlive the unwinding body"
        );
        assert!(qualification.owner_outstanding());
        owner.release();
        assert!(!qualification.owner_outstanding());
        drop(lease.take());
        assert!(!gate.is_active(), "the followup drops the gate last");
    }

    #[test]
    fn inspect_acquires_only_an_inert_registration() {
        let qualification = Qualification::new();
        let mut registration = OwnerRegistration::acquire(&qualification, SetupAction::Inspect);
        assert!(!qualification.owner_outstanding());
        registration.release();
        assert!(!qualification.owner_outstanding());
    }

    #[test]
    fn a_quit_committed_while_registered_is_visible_after_release() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        let mut registration =
            OwnerRegistration::acquire(&state.qualification, SetupAction::ChooseLocal);
        // Model `handle_exit_requested`: it commits Quit and observes the
        // registration, so it must prevent the exit and wait for this worker.
        assert!(state.commit_quit());
        assert!(state.qualification.owner_outstanding());
        registration.release();
        assert!(!state.qualification.owner_outstanding());
        // The unwind followup rechecks only after the release, so the prevented
        // exit cannot lose its wake and must use a nonzero terminal result.
        assert!(state.quit_requested());
        assert!(unwind_requests_exit(
            UnwindSettlement::Terminal,
            state.quit_requested()
        ));
    }

    #[test]
    fn unwind_exit_decisions_separate_recoverable_from_terminal_outcomes() {
        assert!(
            !unwind_requests_exit(UnwindSettlement::Recoverable, false),
            "a pre-publication unwind without Quit keeps the setup surface"
        );
        assert!(unwind_requests_exit(UnwindSettlement::Recoverable, true));
        assert!(unwind_requests_exit(UnwindSettlement::Fatal, false));
        assert!(unwind_requests_exit(UnwindSettlement::Fatal, true));
        assert!(unwind_requests_exit(UnwindSettlement::Terminal, false));
    }

    #[test]
    fn unwind_publication_replaces_starting_and_only_terminal_outcomes_record_nonzero() {
        let recoverable = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        recoverable.set_status(SetupStatus::Starting);
        apply_unwind_settlement(&recoverable, UnwindSettlement::Recoverable);
        assert_eq!(recoverable.status(), SetupStatus::StartFailed);
        assert_eq!(
            recoverable.exit_code(),
            0,
            "a clean later retry must not inherit a nonzero code"
        );

        let fatal = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        fatal.set_status(SetupStatus::Starting);
        fatal.record_exit_code(7);
        apply_unwind_settlement(&fatal, UnwindSettlement::Fatal);
        assert_eq!(fatal.status(), SetupStatus::StartFailed);
        assert_eq!(
            fatal.exit_code(),
            7,
            "an earlier nonzero request stays authoritative"
        );

        let fresh = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        fresh.set_status(SetupStatus::Starting);
        apply_unwind_settlement(&fresh, UnwindSettlement::Fatal);
        assert_eq!(fresh.status(), SetupStatus::StartFailed);
        assert_eq!(fresh.exit_code(), 1);
    }

    #[test]
    fn a_caught_unwind_settles_differently_on_each_side_of_the_handoff_boundary() {
        let before = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(before.try_begin_activation());
        let mut before_owner =
            OwnerRegistration::acquire(&before.qualification, SetupAction::ChooseLocal);
        let before_unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _owner = &mut before_owner;
            panic!("synthetic pre-handoff unwind");
        }));
        assert!(before_unwound.is_err());
        assert_eq!(
            settle_unwound_phase(&before, before_owner.handoff_may_have_started(), true),
            UnwindSettlement::Recoverable
        );
        assert_eq!(before.lifecycle(), Lifecycle::Setup);
        before_owner.release();

        let after = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(after.try_begin_activation());
        let mut after_owner =
            OwnerRegistration::acquire(&after.qualification, SetupAction::ChooseLocal);
        after_owner.mark_handoff_may_have_started();
        let after_unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _owner = &mut after_owner;
            panic!("synthetic post-handoff unwind");
        }));
        assert!(after_unwound.is_err());
        assert_eq!(
            settle_unwound_phase(&after, after_owner.handoff_may_have_started(), true),
            UnwindSettlement::Fatal
        );
        assert_eq!(after.lifecycle(), Lifecycle::Quit);
        assert!(
            !after.try_mark_active(),
            "a queued callback cannot publish after the fatal settlement"
        );
        after_owner.release();
    }

    #[test]
    fn a_pre_handoff_activating_unwind_rolls_back_and_stays_retryable() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());
        let mut owner = OwnerRegistration::acquire(&state.qualification, SetupAction::ChooseLocal);
        assert!(
            !owner.handoff_may_have_started(),
            "the marker is only set immediately before scheduling publication"
        );

        assert_eq!(
            settle_unwound_phase(&state, owner.handoff_may_have_started(), true),
            UnwindSettlement::Recoverable
        );
        assert_eq!(
            state.lifecycle(),
            Lifecycle::Setup,
            "a definitively pre-handoff Activating phase rolls back"
        );
        assert!(state.action_permitted(), "Retry must become legal again");
        assert!(!state.try_mark_active(), "no stale callback may publish");

        // A successor may start; the abandoned worker's handoff marker is
        // monotonic but that worker can no longer run.
        assert!(state.try_begin_activation());
        owner.release();
    }

    #[test]
    fn a_handoff_uncertain_unwind_commits_quit_and_never_reopens_setup() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());
        let mut owner = OwnerRegistration::acquire(&state.qualification, SetupAction::ChooseLocal);
        assert!(!owner.handoff_may_have_started());
        owner.mark_handoff_may_have_started();
        assert!(
            owner.handoff_may_have_started(),
            "the handoff marker cannot be cleared"
        );

        assert_eq!(
            settle_unwound_phase(&state, owner.handoff_may_have_started(), true),
            UnwindSettlement::Fatal
        );
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(!state.action_permitted(), "Setup must never be reopened");
        assert!(
            !state.try_mark_active(),
            "a queued or already-started callback cannot publish under Quit"
        );
        apply_unwind_settlement(&state, UnwindSettlement::Fatal);
        assert_eq!(state.status(), SetupStatus::StartFailed);
        assert!(
            !state.try_mark_active(),
            "a late callback cannot overwrite the published failure"
        );
        assert_eq!(state.status(), SetupStatus::StartFailed);
        assert!(!state.try_begin_activation(), "no new generation can start");
        owner.release();
    }

    #[test]
    fn an_unwind_after_the_gate_was_released_is_fatal_without_rollback() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        // Model a successor that already acquired the gate and committed its
        // own activation after the unwinding worker published and released.
        assert!(state.try_begin_activation());
        assert_eq!(
            settle_unwound_phase(&state, false, false),
            UnwindSettlement::Fatal,
            "an uncertain successor phase must not be rolled back"
        );
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(!state.try_mark_active());
    }

    #[test]
    fn an_active_unwind_is_fatal_even_without_a_handoff_marker() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());
        assert!(state.try_mark_active());

        assert_eq!(
            settle_unwound_phase(&state, false, true),
            UnwindSettlement::Fatal,
            "an Active launch must exit nonzero rather than roll back"
        );
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(!state.action_permitted());
        assert!(!state.try_begin_activation());
    }

    #[test]
    fn a_setup_unwind_without_activation_is_recoverable() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert_eq!(
            settle_unwound_phase(&state, false, true),
            UnwindSettlement::Recoverable
        );
        assert_eq!(state.lifecycle(), Lifecycle::Setup);
        assert!(state.action_permitted());
    }

    #[test]
    fn a_quit_committed_unwind_is_terminal_and_stays_quit() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.commit_quit());
        assert_eq!(
            settle_unwound_phase(&state, false, true),
            UnwindSettlement::Terminal
        );
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(!state.try_begin_activation());
        assert!(!state.try_mark_active());
    }

    #[test]
    fn the_unwind_followup_never_assumes_a_remote_revocation_acknowledgement() {
        // Catching a local panic proves only that unwinding finished. The one
        // `revocation_acknowledged` line requires an actual `StopReport`, and
        // the unwind followup must not manufacture or re-emit one.
        let source = include_str!("qualification.rs");
        let start = source
            .find("pub(super) fn finish_unwound_worker")
            .expect("unwind followup is present");
        let rest = &source[start..];
        let end = rest.find("\n}\n").expect("unwind followup body terminator");
        let body = &rest[..end];
        assert!(
            !body.contains("emit_stop_report"),
            "the catch path must not emit a stop report"
        );
        assert!(
            !body.contains("revocation_acknowledged"),
            "the catch path must not claim remote revocation"
        );
    }

    #[test]
    fn the_gtk_callback_contains_publication_before_reporting() {
        // The worker's outer catch runs on the plain worker thread. On GTK,
        // runtime-wry calls `Message::Task(task)=>task()` directly on the main
        // loop, so a panic that escapes this callback crosses the runtime
        // callback boundary and the plain-thread catch cannot contain it. The
        // callback must guard its own body and keep the sender outside.
        let source = include_str!("qualification.rs");
        let start = source
            .find("fn publish_on_application_thread")
            .expect("publication callback is present");
        let rest = &source[start..];
        let end = rest.find("\n}\n").expect("callback body terminator");
        let body = &rest[..end];
        assert!(
            body.contains("contain_publication"),
            "the callback must route through the local containment helper"
        );
        assert!(
            !body.contains("result.send"),
            "the acknowledgement sender must stay outside the guarded body"
        );
    }

    #[test]
    fn the_callback_boundary_passes_typed_outcomes_and_contains_panics() {
        for expected in [
            PublicationOutcome::Activated,
            PublicationOutcome::Quit,
            PublicationOutcome::Retryable,
            PublicationOutcome::Fatal,
        ] {
            let (sender, receiver) = mpsc::sync_channel(1);
            contain_publication(sender, move || expected);
            assert_eq!(
                receiver.recv().expect("typed outcome"),
                expected,
                "a normal body must report its typed outcome unchanged"
            );
        }

        let (sender, receiver) = mpsc::sync_channel(1);
        contain_publication(sender, || -> PublicationOutcome {
            panic!("synthetic publication panic")
        });
        assert_eq!(
            receiver.recv().expect("panic outcome"),
            PublicationOutcome::Fatal,
            "a caught callback panic is always the one fixed Fatal outcome"
        );
        assert!(
            receiver.recv().is_err(),
            "containment must send exactly one acknowledgement"
        );
    }

    #[test]
    fn a_terminal_fatal_commits_quit_and_closes_intake_before_teardown() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());
        let closed = Arc::new(AtomicBool::new(false));
        state.qualification.store_closed(Arc::clone(&closed));
        let mut owner = OwnerRegistration::acquire(&state.qualification, SetupAction::ChooseLocal);
        owner.mark_handoff_may_have_started();
        // Edge case: an earlier nonzero request stays authoritative.
        state.record_exit_code(7);

        fail_closed_before_teardown(&state);

        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(state.quit_requested());
        assert!(!state.action_permitted(), "no new setup action may start");
        assert!(!state.try_begin_activation(), "no new generation may arm");
        assert!(
            closed.load(Ordering::SeqCst),
            "renderer intake must be closed before the owned stop/reap"
        );
        assert_eq!(state.status(), SetupStatus::StartFailed);
        assert_eq!(state.exit_code(), 7, "the first nonzero code is preserved");
        assert!(!state.try_mark_active(), "a stale callback cannot publish");
        owner.release();
    }

    #[test]
    fn an_unwinding_worker_releases_its_exit_blocking_registration() {
        // `prepare_action` registers before spawning; the worker body owns that
        // registration until cleanup. A panic inside the body must not leave
        // the count nonzero, or every later `ExitRequested` is prevented
        // forever because there is no owner left to request the final exit.
        let qualification = Qualification::new();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _registration = qualification.register_worker();
            panic!("synthetic worker unwind");
        }));
        assert!(unwound.is_err(), "the simulated worker body must unwind");
        assert!(
            !qualification.owner_outstanding(),
            "an unwound worker body must release its registration exactly once"
        );
    }

    #[test]
    fn a_waiting_owner_wakes_only_after_the_exit_event_requests_shutdown() {
        let qualification = Qualification::new();
        let (ready, is_ready) = mpsc::sync_channel(1);
        let (woke, is_woke) = mpsc::sync_channel(1);
        let worker = {
            let qualification = qualification.clone();
            std::thread::spawn(move || {
                let _ = ready.send(());
                qualification.wait_for_shutdown();
                let _ = woke.send(());
            })
        };
        is_ready.recv().expect("worker armed its wait");
        assert!(
            is_woke.recv_timeout(Duration::from_millis(50)).is_err(),
            "the owner must not leave its wait before shutdown is requested"
        );
        qualification.request_shutdown();
        is_woke
            .recv_timeout(Duration::from_secs(1))
            .expect("shutdown must wake the owner");
        worker.join().expect("owner thread");
    }

    #[test]
    fn cleanup_rolls_back_activation_only_from_the_activating_phase() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());
        assert_eq!(state.lifecycle(), Lifecycle::Activating);
        assert!(super::super::abort_activation_on(&state.phase));
        assert_eq!(
            state.lifecycle(),
            Lifecycle::Setup,
            "a retryable publication failure must not strand Activating"
        );
        assert!(!super::super::abort_activation_on(&state.phase));

        assert!(state.try_begin_activation());
        assert!(state.commit_quit());
        assert!(
            !super::super::abort_activation_on(&state.phase),
            "a committed Quit must never be rolled back to Setup"
        );
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
    }

    #[test]
    fn finishing_an_unarmed_attempt_leaves_no_live_authority() {
        // `PreparedAttempt` has no public constructor; its Drop contract is
        // covered by the `SetupFlow::run_guarded` ordering tests, which assert
        // the prepared fixture is dropped on gate/save failure. This keeps the
        // generation side of that invariant visible here.
        let qualification = Qualification::new();
        let token = qualification.begin_attempt().expect("attempt");
        assert!(token.is_current(&qualification));
        qualification.finish_attempt(token.generation);
        assert!(!qualification.attempt_is_current(token.generation));
    }

    #[test]
    fn cleanup_is_single_consumption_by_type() {
        // The one owner holds `QualificationArmed` by value and splits it once.
        // Both the explicit teardown and the split consume the value, so the
        // compiler makes a second stop/reap on the same launch impossible.
        let _: fn(QualificationArmed) = QualificationArmed::shutdown;
        let _: fn(QualificationArmed) -> (LocalSession, ActiveStopHandle) =
            QualificationArmed::into_parts;
        let _: fn(OwnerResources) = OwnerResources::shutdown;
        // The worker wrapper borrows the lease and registration so an unwind
        // cannot drop either before the failure is published and released.
        let _: fn(AppHandle, QualificationArmed, &mut Option<ActionLease>, &mut OwnerRegistration) =
            own_armed;
        let _: fn(&AppHandle, &mut OwnerRegistration, &mut Option<ActionLease>) =
            finish_unwound_worker;
    }

    #[test]
    fn a_zero_exit_shape_cannot_mask_the_first_nonzero_code() {
        assert!(exit_code_must_be_rerouted(None, 1));
        assert!(exit_code_must_be_rerouted(Some(0), 1));
        assert!(exit_code_must_be_rerouted(Some(3), 7));
        assert!(!exit_code_must_be_rerouted(Some(1), 1));
        assert!(!exit_code_must_be_rerouted(Some(7), 7));
        assert!(!exit_code_must_be_rerouted(None, 0));
        assert!(!exit_code_must_be_rerouted(Some(0), 0));
    }

    #[test]
    fn exit_interception_has_no_elapsed_time_escape() {
        // There is deliberately no "force exit after N seconds" path: only the
        // owner count decides, and it stays nonzero until cleanup finished.
        assert!(exit_must_wait(1));
        assert!(exit_must_wait(2));
        assert!(!exit_must_wait(0));
    }

    /// Synthetic post-build publication regressions. They drive the production
    /// seam with a closure that counts native-window destruction, so no window
    /// or compositor is required.
    #[test]
    fn a_quit_after_the_hidden_build_destroys_windows_before_effects() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());
        assert!(state.commit_quit());

        let destroyed = Arc::new(AtomicUsize::new(0));
        let pre_size = std::cell::Cell::new(false);
        let effects = std::cell::Cell::new(false);
        let shown = std::cell::Cell::new(false);
        let ready = std::cell::Cell::new(false);
        let destroy_probe = Arc::clone(&destroyed);
        let outcome = publish_hidden_surface(
            (),
            || state.quit_requested(),
            |_| {
                pre_size.set(true);
                Ok(())
            },
            || {
                effects.set(true);
                Ok(())
            },
            || state.try_mark_active(),
            |_| shown.set(true),
            || ready.set(true),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Quit);
        assert!(
            !pre_size.get(),
            "the pet pre-size must not run after a Quit"
        );
        assert!(!effects.get(), "effects must not run after a Quit");
        assert!(!shown.get(), "a hidden surface must not be exposed");
        assert!(!ready.get(), "readiness must not open on Quit");
        assert_eq!(
            destroyed.load(Ordering::SeqCst),
            1,
            "the hidden native windows must be destroyed on GTK"
        );
        assert!(!state.surface_ready());
        assert!(!state.activated());
    }

    #[test]
    fn a_failed_hidden_pet_pre_size_is_fatal_before_effects_and_never_exposes() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        let destroyed = Arc::new(AtomicUsize::new(0));
        let effects = std::cell::Cell::new(false);
        let marked = std::cell::Cell::new(false);
        let shown = std::cell::Cell::new(false);
        let ready = std::cell::Cell::new(false);
        let destroy_probe = Arc::clone(&destroyed);
        let outcome = publish_hidden_surface(
            (),
            || false,
            |_| Err(()),
            || {
                effects.set(true);
                Ok(())
            },
            || {
                marked.set(true);
                state.try_mark_active()
            },
            |_| shown.set(true),
            || ready.set(true),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Fatal);
        assert!(!effects.get(), "a failed pet pre-size must not run effects");
        assert!(
            !marked.get(),
            "a failed pet pre-size must not commit Active"
        );
        assert!(
            !shown.get(),
            "a failed pet pre-size must not expose windows"
        );
        assert!(
            !ready.get(),
            "readiness must not open without a pre-sized pet"
        );
        assert_eq!(
            destroyed.load(Ordering::SeqCst),
            1,
            "the hidden native windows must be destroyed exactly once"
        );
        assert!(!state.surface_ready());
        assert!(!state.activated());
    }

    #[test]
    fn a_failed_pre_size_after_a_raced_quit_reports_quit_and_destroys_once() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        let destroyed = Arc::new(AtomicUsize::new(0));
        let effects = std::cell::Cell::new(false);
        let marked = std::cell::Cell::new(false);
        let shown = std::cell::Cell::new(false);
        let ready = std::cell::Cell::new(false);
        let destroy_probe = Arc::clone(&destroyed);
        let outcome = publish_hidden_surface(
            (),
            || state.quit_requested(),
            |_| {
                // The pet pre-size fails, but a Quit lands while it is being
                // requested. Quit must win over the error.
                assert!(state.commit_quit());
                Err(())
            },
            || {
                effects.set(true);
                Ok(())
            },
            || {
                marked.set(true);
                state.try_mark_active()
            },
            |_| shown.set(true),
            || ready.set(true),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Quit);
        assert!(!effects.get(), "a raced Quit must beat the pre-size error");
        assert!(!marked.get(), "no Active commitment after a raced Quit");
        assert!(!shown.get());
        assert!(!ready.get());
        assert_eq!(
            destroyed.load(Ordering::SeqCst),
            1,
            "the hidden native windows must be destroyed exactly once"
        );
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(!state.surface_ready());
        assert!(!state.activated());
    }

    #[test]
    fn hidden_pet_pre_size_runs_after_the_build_quit_check_and_before_effects() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        let order = Arc::new(Mutex::new(Vec::new()));
        let record = |value: &'static str| {
            let order = Arc::clone(&order);
            move || {
                order.lock().expect("publication order").push(value);
            }
        };
        let pre_size = record("pre_size");
        let effects = record("effects");
        let show = record("show");
        let ready = record("ready");
        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroy_probe = Arc::clone(&destroyed);
        let outcome = publish_hidden_surface(
            (),
            || false,
            move |_| {
                pre_size();
                Ok(())
            },
            move || {
                effects();
                Ok(())
            },
            || state.try_mark_active(),
            move |_| show(),
            move || ready(),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Activated);
        assert_eq!(
            order.lock().expect("publication order").as_slice(),
            &["pre_size", "effects", "show", "ready"],
            "the pet must be sized after the hidden build and before effects/show"
        );
        assert_eq!(destroyed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_pet_pre_size_callback_never_touches_gtk_on_another_thread() {
        assert_eq!(crate::PET_SIZE.round() as i32, 96);
        let other = std::thread::spawn(|| std::thread::current().id())
            .join()
            .expect("thread id probe");

        // Every GTK step is panic-on-wrong-thread. A callback dispatched on a
        // foreign thread must return before obtaining the widget or asking
        // whether it is mapped.
        let opened = std::cell::Cell::new(false);
        let applied = pre_size_on_calling_thread(
            other,
            || {
                opened.set(true);
                panic!("the widget must not be obtained on a foreign thread");
            },
            |_: &()| panic!("mapped must not be queried on a foreign thread"),
            |_: &()| panic!("size must not be applied on a foreign thread"),
        );
        assert!(!applied);
        assert!(!opened.get());
    }

    #[test]
    fn the_pet_pre_size_callback_applies_only_to_an_unmapped_pet_on_its_thread() {
        let caller = std::thread::current().id();

        let sized = std::cell::Cell::new(false);
        let applied = pre_size_on_calling_thread(caller, || (), |_| false, |_| sized.set(true));
        assert!(applied, "an unmapped pet on the calling thread is resized");
        assert!(sized.get());

        let resized = std::cell::Cell::new(false);
        let applied = pre_size_on_calling_thread(caller, || (), |_| true, |_| resized.set(true));
        assert!(!applied, "a mapped pet is not a successful application");
        assert!(!resized.get(), "a mapped pet must not be resized");
    }

    #[test]
    fn a_pre_size_ok_without_a_callback_acknowledgement_is_not_accepted() {
        assert_eq!(
            pre_size_accepted(Ok(()), true),
            Ok(()),
            "an applied callback acknowledgement is the only success"
        );
        assert_eq!(
            pre_size_accepted(Ok(()), false),
            Err(()),
            "with_webview may return Ok while runtime-wry silently drops the message"
        );
        assert_eq!(pre_size_accepted(Err(()), false), Err(()));
        assert_eq!(
            pre_size_accepted(Err(()), true),
            Err(()),
            "a failed dispatch is never accepted"
        );
    }

    #[test]
    fn a_quit_after_effects_destroys_windows_before_the_active_mark() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        // Only the effect step signals Quit, so the pre-build and post-pre-size
        // checks cannot short-circuit the post-effect branch. The effect also
        // returns Err to prove Quit outranks a failed effect: the callback
        // interprets Quit before the effect result.
        let effects_ran = std::cell::Cell::new(false);
        let quit = std::cell::Cell::new(false);
        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroy_probe = Arc::clone(&destroyed);
        let marked = std::cell::Cell::new(false);
        let shown = std::cell::Cell::new(false);
        let ready = std::cell::Cell::new(false);
        let outcome = publish_hidden_surface(
            (),
            || quit.get(),
            |_| Ok(()),
            || {
                effects_ran.set(true);
                quit.set(true);
                Err(())
            },
            || {
                marked.set(true);
                state.try_mark_active()
            },
            |_| shown.set(true),
            || ready.set(true),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Quit);
        assert!(effects_ran.get(), "the effect installation must have run");
        assert!(!marked.get(), "the Active commitment must not be attempted");
        assert!(!shown.get(), "the built surface must not be exposed");
        assert!(!ready.get(), "readiness must not be published");
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.lifecycle(),
            Lifecycle::Activating,
            "the seam does not invent a phase transition of its own"
        );
        assert!(!state.surface_ready());
    }

    #[test]
    fn an_effect_failure_without_quit_is_fatal_and_destroys_hidden_windows() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroy_probe = Arc::clone(&destroyed);
        let marked = std::cell::Cell::new(false);
        let shown = std::cell::Cell::new(false);
        let ready = std::cell::Cell::new(false);
        let outcome = publish_hidden_surface(
            (),
            || false,
            |_| Ok(()),
            || Err(()),
            || {
                marked.set(true);
                state.try_mark_active()
            },
            |_| shown.set(true),
            || ready.set(true),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Fatal);
        assert!(!marked.get(), "a failed surface must not commit Active");
        assert!(!shown.get(), "a failed surface must not be exposed");
        assert!(!ready.get());
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
        assert!(!state.surface_ready());
    }

    #[test]
    fn a_committed_publication_shows_before_publishing_readiness() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroy_probe = Arc::clone(&destroyed);
        let shown = std::cell::Cell::new(false);
        let outcome = publish_hidden_surface(
            (),
            || false,
            |_| Ok(()),
            || Ok(()),
            || state.try_mark_active(),
            |_| {
                assert!(!state.surface_ready(), "readiness follows every show");
                shown.set(true);
            },
            || {
                assert!(shown.get(), "readiness is published after show");
                state.mark_surface_ready();
            },
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Activated);
        assert!(shown.get());
        assert!(state.surface_ready());
        assert!(state.activated());
        assert_eq!(
            destroyed.load(Ordering::SeqCst),
            0,
            "a published surface stays alive"
        );
    }

    #[test]
    fn a_failed_active_commit_is_a_quit_and_destroys_hidden_windows() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroy_probe = Arc::clone(&destroyed);
        let shown = std::cell::Cell::new(false);
        let ready = std::cell::Cell::new(false);
        let outcome = publish_hidden_surface(
            (),
            || false,
            |_| Ok(()),
            || Ok(()),
            || false,
            |_| shown.set(true),
            || ready.set(true),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Quit);
        assert!(!shown.get(), "a failed mark must not expose the surface");
        assert!(!ready.get());
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_quit_after_the_active_mark_destroys_before_exposure() {
        let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
        assert!(state.try_begin_activation());

        let destroyed = Arc::new(AtomicUsize::new(0));
        let destroy_probe = Arc::clone(&destroyed);
        let shown = std::cell::Cell::new(false);
        let ready = std::cell::Cell::new(false);
        let outcome = publish_hidden_surface(
            (),
            || state.quit_requested(),
            |_| Ok(()),
            || Ok(()),
            || {
                let marked = state.try_mark_active();
                // Model an external Quit landing immediately after the mark,
                // before the callback can expose the hidden windows.
                assert!(marked);
                assert!(state.commit_quit());
                marked
            },
            |_| shown.set(true),
            || ready.set(true),
            move |_| {
                destroy_probe.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(outcome, PublicationOutcome::Quit);
        assert!(!shown.get(), "a post-mark Quit must not expose windows");
        assert!(!ready.get());
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
        assert_eq!(state.lifecycle(), Lifecycle::Quit);
        assert!(!state.surface_ready());
    }

    #[test]
    fn owner_final_exit_preserves_the_first_nonzero_code_and_fatal_priority() {
        assert_eq!(
            owner_exit_code(PublicationOutcome::Activated, false, 0),
            Some(0)
        );
        assert_eq!(
            owner_exit_code(PublicationOutcome::Quit, true, 7),
            Some(7),
            "a Quit after a fatal publication keeps the nonzero code"
        );
        assert_eq!(
            owner_exit_code(PublicationOutcome::Fatal, false, 0),
            Some(1),
            "a fatal outcome without a recorded code requests nonzero"
        );
        assert_eq!(
            owner_exit_code(PublicationOutcome::Fatal, false, 7),
            Some(7),
            "the first nonzero request stays authoritative"
        );
        assert_eq!(
            owner_exit_code(PublicationOutcome::Retryable, false, 0),
            None,
            "a recoverable non-quit failure keeps the setup surface"
        );
        assert_eq!(
            owner_exit_code(PublicationOutcome::Retryable, true, 3),
            Some(3)
        );
    }

    #[test]
    fn terminal_failure_records_the_fatal_code_before_committing_quit() {
        let source = include_str!("qualification.rs");
        let start = source
            .find("fn fail_closed_before_teardown")
            .expect("terminal failure helper is present");
        let rest = &source[start..];
        let end = rest
            .find("\n}\n")
            .expect("terminal failure body terminator");
        let body = &rest[..end];
        let record = body
            .find("record_exit_code(1)")
            .expect("the fatal code is recorded");
        let commit = body
            .find("commit_quit()")
            .expect("the terminal failure commits Quit");
        assert!(
            record < commit,
            "the fatal priority must be recorded before Quit"
        );
    }

    #[test]
    fn exit_diagnostics_are_fixed_distinct_codes() {
        let codes = [
            ExitDiagnostic::PublicationFatal,
            ExitDiagnostic::WorkerUnwindFatal,
            ExitDiagnostic::WorkerUnwindTerminal,
            ExitDiagnostic::WorkerUnwindQuit,
            ExitDiagnostic::WorkerUnwindLate,
        ]
        .map(ExitDiagnostic::code);
        assert_eq!(
            codes,
            [
                "publication_fatal",
                "worker_unwind_fatal",
                "worker_unwind_terminal",
                "worker_unwind_quit",
                "worker_unwind_late",
            ]
        );
        let unique: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len());
        // The stop-report codes stay reserved for an actual stop outcome.
        for reserved in [
            "revocation_acknowledged",
            "revocation_unconfirmed",
            "bridge_accept_fatal",
        ] {
            assert!(!codes.contains(&reserved));
        }
    }

    #[test]
    fn each_exiting_unwind_names_its_path() {
        assert_eq!(
            unwind_exit_diagnostic(false, UnwindSettlement::Fatal),
            ExitDiagnostic::WorkerUnwindLate
        );
        assert_eq!(
            unwind_exit_diagnostic(true, UnwindSettlement::Fatal),
            ExitDiagnostic::WorkerUnwindFatal
        );
        assert_eq!(
            unwind_exit_diagnostic(true, UnwindSettlement::Terminal),
            ExitDiagnostic::WorkerUnwindTerminal
        );
        assert_eq!(
            unwind_exit_diagnostic(true, UnwindSettlement::Recoverable),
            ExitDiagnostic::WorkerUnwindQuit
        );
    }

    #[test]
    fn silent_exit_paths_emit_their_line_before_exiting() {
        let source = include_str!("qualification.rs");
        let body_of = |name: &str| {
            let start = source.find(name).expect("function is present");
            let rest = &source[start..];
            let end = rest.find("\n}\n").expect("function body terminator");
            &rest[..end]
        };

        let teardown = body_of("fn fail_closed_before_teardown");
        let emit = teardown
            .find("emit_exit_diagnostic(ExitDiagnostic::PublicationFatal)")
            .expect("the fatal publication names itself");
        let commit = teardown.find("commit_quit()").expect("Quit is committed");
        assert!(emit < commit, "the line is written before teardown starts");

        let unwind = body_of("pub(super) fn finish_unwound_worker");
        let emit = unwind
            .find("emit_exit_diagnostic(unwind_exit_diagnostic(")
            .expect("an exiting unwind names itself");
        let exit = unwind
            .find("state.exit_with(app, 1)")
            .expect("the unwind requests the nonzero exit");
        assert!(emit < exit, "the line is written before the exit request");
    }
}
