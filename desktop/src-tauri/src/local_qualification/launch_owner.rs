#![cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    feature = "local-qualification",
    feature = "bundled-runtime"
))]
#![forbid(unsafe_code)]
//! One owned launch runtime and the explicit arm/stop policy for a prepared
//! qualification session.
//!
//! This is a private, source-only slice. It is not declared by the product
//! module shim and nothing links it. It composes only the already-reviewed
//! values: [`GatewaySession`], [`ReadyLaunch`], [`RevalidatedLaunch`],
//! [`PreparedBridge`], [`QuiescentBridge`] through its consuming `revoke`,
//! [`BridgeCancellation`], and [`LocalSession::start_qualification`]. It adds
//! no session constructor, no raw accessor, no IPC command, no setup path, no
//! browser launch, and no listener of its own.
//!
//! # Owned runtime
//!
//! [`LaunchOwner::new`] creates exactly one private current-thread Tokio
//! runtime for this launch. The accepted caller runs its one
//! `native_sign_in::sign_in` future through [`LaunchOwner::accept_sign_in`],
//! which uses that exact runtime and binds the exact deadline and cancellation
//! source into the resulting [`VerifiedSession`]; [`LaunchOwner::prepare`] then
//! consumes that session and can use no other context. A `VerifiedSession` has
//! no public constructor and carries the owner's private identity token, so a
//! caller cannot move a session from another owner into `prepare`.
//!
//! The runtime is wrapped in a private [`OwnedRuntime`]. The ordinary drop path
//! calls `Runtime::shutdown_timeout` with the fixed
//! [`RUNTIME_SHUTDOWN_TIMEOUT`] (3.5 s). That bound covers one outstanding
//! frozen callback response write; it is not a claim that a browser process, a
//! child process, a kernel buffer, or a remote operation finished. Plain
//! `Runtime::drop` would wait without a bound for a non-cooperating blocking
//! worker and is therefore never used here. A nested-context refusal is the one
//! exception: it takes the runtime out and uses `shutdown_background`, which
//! neither blocks nor claims a join.
//!
//! # Blocking contract
//!
//! [`LaunchOwner::accept_sign_in`], [`LaunchOwner::prepare`],
//! [`PreparedLaunch::revalidate_for_install`], [`ActivationCandidate::arm`], and
//! [`ActiveStopHandle::stop`] are synchronous and must be invoked outside every
//! Tokio `block_on`/runtime context, including Tauri's async thread and a
//! blocking-pool context entered by `tauri::async_runtime::spawn_blocking`
//! (Tokio sets the runtime handle on its blocking threads).
//! `LocalSession::start_qualification` itself calls Tauri's global runtime
//! `block_on` for the guard probe, and `stop` waits on the bounded worker
//! report. Every one of those entry points refuses a nested context with a
//! fixed refusal before doing remote work. The consuming refusals use
//! [`OwnedRuntime::shutdown_without_blocking`] so the timeout is never taken
//! from inside Tokio; `stop` returns [`StopCompletion::NestedRuntime`] before
//! committing any revocation request. Dropping an unarmed [`LaunchOwner`],
//! [`PreparedLaunch`], or [`ActivationCandidate`] outside those refusal paths
//! must still happen outside a Tokio context, because [`OwnedRuntime`]'s drop
//! calls `shutdown_timeout`; a successful [`ActivationCandidate::arm`] moves
//! the runtime to its worker thread before any such drop can occur.
//!
//! # Prepare order
//!
//! `prepare` performs this exact order using the context bound by
//! `accept_sign_in`:
//!
//! 1. a launch cancellation/deadline gate;
//! 2. the one [`ReadyLaunch::prepare`] access observation on the owning
//!    runtime. Only an exact typed `Ready` reaches the account database leaf.
//!    A non-`Ready` status still creates no account directory and binds no
//!    socket;
//! 3. a second gate, then exactly one [`PreparedBridge::bind`] on that same
//!    runtime. The bound listener is not armed and no `accept` is polled;
//! 4. a third gate, then [`LocalSession::start_qualification`] synchronously
//!    outside any `block_on`, borrowing the original `ReadyLaunch` and the
//!    exact `PreparedBridge`. That handshake is not cancellable mid-call and is
//!    not a timeout-wrapped detached spawn; the gates before and after are the
//!    only cancellation/deadline observations around it;
//! 5. the post-call gate, then the sidecar result, then a final gate. The
//!    post-call gate is observed even when the handshake failed, so a stale
//!    attempt reports [`LaunchError::Cancelled`] or
//!    [`LaunchError::DeadlineExpired`] instead of an ordinary
//!    [`LaunchError::Sidecar`] failure.
//!
//! Any failure before step 5 drops the child, the listener, the account
//! descriptors, the session, and the runtime through the existing
//! [`LocalRuntime`](crate::local_runtime::LocalRuntime) and [`OwnedRuntime`]
//! drop paths. Nothing is armed, revoked, or retried, and no live authority is
//! claimed.
//!
//! # Post-handshake revalidation and arm
//!
//! [`PreparedLaunch::revalidate_for_install`] consumes the prepared value and
//! runs the one [`ReadyLaunch::revalidate_for_install`] access/path/policy
//! revalidation on the owning runtime under a caller-supplied fresh absolute
//! deadline and the same one-way launch cancellation. It returns the distinct
//! opaque [`ActivationCandidate`]. The candidate still owns the child, the
//! bound listener, the revalidated session, the runtime, and that exact
//! deadline, and has not started an `accept` loop.
//!
//! [`ActivationCandidate::arm`] is the only activation call. A future fresh
//! setup activation gate must call it explicitly after its own attempt identity
//! and activation-phase check; this slice contains no such caller. `arm`
//! re-observes the carried deadline and the launch cancellation before it
//! starts anything, then mints a fresh one-way [`BridgeCancellation`] for the
//! worker and drops the sign-in source, so external mutation of that source can
//! no longer stop an armed launch. `arm` moves the exact bridge, session,
//! fresh cancellation, and runtime onto one owned thread, starts the single
//! inline [`PreparedBridge::run`] loop there, and returns the owned
//! [`LocalSession`] to the Tauri future caller plus an [`ActiveStopHandle`].
//! The supervisor child stays Rust-owned by that `LocalSession` and must be
//! reaped separately by the future application stop path. `arm` spawns no task
//! per request, opens no new URL or credential, and returns no raw session.
//!
//! # Stop and revocation
//!
//! Normal stop is [`ActiveStopHandle::stop`]. It first commits an explicit
//! revocation request flag, then requests launch cancellation, and only then
//! waits for the worker's completion message with a fixed bounded
//! `recv_timeout` on its plain calling thread. The worker first collects the
//! opaque [`QuiescentBridge`] from `run`, then applies one closed decision:
//! an earliest fatal `accept` retirement is revoked immediately with exactly
//! one consuming attempt and no wait for a user stop; a normal retirement
//! revokes only when the committed request flag is set; a drop-only
//! cancellation-only abort revokes nothing. A revocation uses a fresh,
//! separate cancellation source and deadline created after quiescence. There is
//! no post-quiescence wait and no revocation retry.
//!
//! [`StopReport::acknowledged`] is true only for the exact
//! [`RevocationOutcome::Acknowledged`] returned by that one attempt. A timeout,
//! a disconnected channel, a worker that was never joined, a definitive
//! refusal, an unconfirmed attempt, and a nested-context refusal are never
//! confirmation. Dropping an [`ActiveStopHandle`] requests launch cancellation
//! only: no remote revocation is attempted from `Drop`, no thread join is
//! attempted, and no remote or OS cleanup is claimed. The worker and its
//! runtime remain finite because the run loop observes cancellation and every
//! runtime drop uses `shutdown_timeout`; whether the peer observed a close
//! remains unproven. An acknowledgement reports the exact gateway outcome, not
//! that runtime teardown or the supervisor child finished.
//!
//! # Out of scope
//!
//! No app, main, setup, supervisor, Python, ledger, Git, or product module edit
//! belongs to this slice. No Tauri window, service launch, browser, packaged
//! behavior, or live authentication is exercised.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use tokio::runtime::{Builder, Runtime};
use tokio::time::Instant;

use crate::local_qualification::bridge_server::{
    BridgeServerError, PreparedBridge, RevocationOutcome,
};
use crate::local_qualification::bridge_upstream::BridgeCancellation;
use crate::local_qualification::profile::GatewaySession;
use crate::local_qualification::qualified_access::{
    AdmissionError, ReadyLaunch, RevalidatedLaunch,
};
use crate::local_runtime::LocalSession;

/// Fixed bound for `Runtime::shutdown_timeout` after `block_on` has returned.
///
/// This covers one outstanding frozen callback response write. It says nothing
/// about a browser process or any remote operation.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(3_500);

/// Fixed budget for the one consuming self-revocation attempt.
///
/// The worker constructs this deadline inside its own runtime after it has
/// collected the quiescent bridge; it is not the launch deadline.
const REVOKE_BUDGET: Duration = Duration::from_secs(2);

/// Fixed bound for [`ActiveStopHandle::stop`] waiting on the worker message.
///
/// It exceeds the revocation budget plus the runtime shutdown bound so a
/// cooperative worker can report before this expires. Expiry is never
/// confirmation.
const STOP_WAIT_BOUND: Duration = Duration::from_secs(6);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// One fixed, payload-free launch-owner refusal.
///
/// No variant carries a path, account identifier, bearer, socket address,
/// request identifier, policy version, or OS error text. `SignedIn` and other
/// caller-owned attempt errors are deliberately not nested here.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchError {
    /// The synchronous entry point was called inside a Tokio runtime context.
    NestedRuntime,
    /// A trusted launch path was empty or relative.
    InvalidPaths,
    /// The private current-thread runtime could not be built.
    Runtime,
    /// The supplied verified session belongs to a different owner.
    ForeignSession,
    /// Admission refused with its fixed class.
    Admission(AdmissionError),
    /// Binding the exact loopback listener refused with its fixed class.
    Bridge(BridgeServerError),
    /// The guarded sidecar spawn or its shared guard probe failed.
    Sidecar,
    /// The worker thread could not be spawned.
    WorkerSpawn,
    /// The caller's cancellation flag was observed set at a fence.
    Cancelled,
    /// The caller's absolute deadline had elapsed at a fence.
    DeadlineExpired,
}

impl LaunchError {
    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::NestedRuntime => "launch_owner_nested_runtime",
            Self::InvalidPaths => "launch_owner_invalid_paths",
            Self::Runtime => "launch_owner_runtime",
            Self::ForeignSession => "launch_owner_foreign_session",
            Self::Admission(error) => error.code(),
            Self::Bridge(error) => error.code(),
            Self::Sidecar => "launch_owner_sidecar",
            Self::WorkerSpawn => "launch_owner_worker_spawn",
            Self::Cancelled => "launch_owner_cancelled",
            Self::DeadlineExpired => "launch_owner_deadline_expired",
        }
    }
}

impl fmt::Display for LaunchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for LaunchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "LaunchError({})", self.code())
    }
}

impl std::error::Error for LaunchError {}

/// The fixed refusal from [`LaunchOwner::accept_sign_in`].
///
/// `Attempt` carries the caller's own sign-in error unchanged so the eventual
/// setup flow keeps its reviewed refusal classification. This module never
/// renders or inspects it. `NestedRuntime` is the only owner-defined refusal.
pub(crate) enum SignInAcceptError<E> {
    /// Called inside a Tokio runtime context.
    NestedRuntime,
    /// The caller's one sign-in attempt failed.
    Attempt(E),
}

impl<E> SignInAcceptError<E> {
    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(&self) -> &'static str {
        match self {
            Self::NestedRuntime => "launch_owner_nested_runtime",
            Self::Attempt(_) => "launch_owner_sign_in_attempt",
        }
    }
}

// ---------------------------------------------------------------------------
// Owned runtime
// ---------------------------------------------------------------------------

/// Exactly one current-thread Tokio runtime owned by this launch.
///
/// The runtime is `None` only after the bounded shutdown began. It is moved to
/// the one worker thread at [`ActivationCandidate::arm`] and is never shared.
struct OwnedRuntime {
    runtime: Option<Runtime>,
}

impl OwnedRuntime {
    fn new() -> Result<Self, LaunchError> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| LaunchError::Runtime)?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        let runtime = self
            .runtime
            .as_ref()
            .expect("owned runtime is present until bounded shutdown");
        runtime.block_on(future)
    }

    /// Discard the runtime from a context where blocking is forbidden.
    ///
    /// This is the only shutdown used by a nested-context refusal. It takes the
    /// runtime out first, so the subsequent [`OwnedRuntime`] drop sees `None`
    /// and never calls [`Runtime::shutdown_timeout`]. `shutdown_background`
    /// performs no blocking wait and makes no claim that spawned work, a
    /// blocking worker, a child process, or the bridge finished; it only
    /// guarantees this thread does not block or panic.
    fn shutdown_without_blocking(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
        }
    }
}

// ---------------------------------------------------------------------------
// Stop control
// ---------------------------------------------------------------------------

/// The worker-visible stop decision.
///
/// The explicit revocation flag is committed before launch cancellation. The
/// worker reads it once, after the serve loop has returned its opaque
/// quiescent value, so observing cancellation first cannot hide an already
/// committed revocation request. There is deliberately no post-quiescence wait:
/// a fatal `accept` retirement must not pin the session waiting for a user stop
/// that may never arrive.
struct StopControl {
    revoke_requested: AtomicBool,
    cancel: Arc<BridgeCancellation>,
}

impl StopControl {
    fn new(cancel: Arc<BridgeCancellation>) -> Self {
        Self {
            revoke_requested: AtomicBool::new(false),
            cancel,
        }
    }

    /// Commit revocation first, then publish the stop level.
    ///
    /// The ordering is the whole contract: a worker that wakes on the
    /// cancellation level must already see `revoke_requested == true`.
    fn request_revocation(&self) {
        self.revoke_requested.store(true, Ordering::SeqCst);
        self.cancel.request_cancel();
    }

    /// Cancellation-only stop used by [`ActiveStopHandle`]'s destructor.
    ///
    /// This never commits a revocation request and never touches the gateway.
    fn cancel_only(&self) {
        self.cancel.request_cancel();
    }

    fn revocation_requested(&self) -> bool {
        self.revoke_requested.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Owner
// ---------------------------------------------------------------------------

/// One exact session produced on this owner's runtime.
///
/// Private fields only: no constructor, no session getter, no `Clone`, and no
/// `Debug`. The identity token makes [`LaunchOwner::prepare`] refuse a session
/// created by a different owner. The exact absolute deadline and the exact
/// one-way launch cancellation supplied to [`LaunchOwner::accept_sign_in`] are
/// bound into this value, so `prepare` cannot be given a different context than
/// the one the sign-in attempt actually observed.
pub(crate) struct VerifiedSession {
    session: GatewaySession,
    owner_token: Arc<()>,
    deadline: Instant,
    cancel: Arc<BridgeCancellation>,
}

impl fmt::Debug for VerifiedSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VerifiedSession(..)")
    }
}

/// One private runtime owner before and after the caller's one sign-in attempt.
pub(crate) struct LaunchOwner {
    runtime: OwnedRuntime,
    app_data: PathBuf,
    verified_python: PathBuf,
    owner_token: Arc<()>,
}

impl fmt::Debug for LaunchOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("LaunchOwner(..)")
    }
}

impl LaunchOwner {
    /// Create the one owned runtime and remember the trusted absolute paths.
    ///
    /// No process, socket, database, or gateway work happens here.
    pub(crate) fn new(app_data: &Path, verified_python: &Path) -> Result<Self, LaunchError> {
        if !trusted_absolute_path(app_data) || !trusted_absolute_path(verified_python) {
            return Err(LaunchError::InvalidPaths);
        }
        Ok(Self {
            runtime: OwnedRuntime::new()?,
            app_data: app_data.to_path_buf(),
            verified_python: verified_python.to_path_buf(),
            owner_token: Arc::new(()),
        })
    }

    /// Run the caller's one `native_sign_in::sign_in` future on this owner's
    /// exact runtime and bind this launch's context to the resulting session.
    ///
    /// The caller supplies a `FnOnce` that receives the exact absolute
    /// `deadline` and a clone of the exact one-way `cancel` stored in the
    /// returned [`VerifiedSession`], for example
    /// `|deadline, cancel| sign_in(&profile, deadline, cancel, &mut opener)`.
    /// The owner, not the caller, therefore decides the context value that
    /// [`LaunchOwner::prepare`] later uses. The returned [`VerifiedSession`] can
    /// only be consumed by [`LaunchOwner::prepare`] on this same owner.
    ///
    /// This synchronous call must run outside every Tokio runtime context.
    pub(crate) fn accept_sign_in<F, E, A>(
        &self,
        deadline: Instant,
        cancel: Arc<BridgeCancellation>,
        attempt: A,
    ) -> Result<VerifiedSession, SignInAcceptError<E>>
    where
        F: Future<Output = Result<GatewaySession, E>>,
        A: FnOnce(Instant, Arc<BridgeCancellation>) -> F,
    {
        if inside_runtime() {
            return Err(SignInAcceptError::NestedRuntime);
        }
        let attempt_cancel = Arc::clone(&cancel);
        match self.runtime.block_on(attempt(deadline, attempt_cancel)) {
            Ok(session) => Ok(VerifiedSession {
                session,
                owner_token: Arc::clone(&self.owner_token),
                deadline,
                cancel,
            }),
            Err(error) => Err(SignInAcceptError::Attempt(error)),
        }
    }

    /// Admit, bind, and spawn the guarded sidecar in the documented order.
    ///
    /// Consumes the owner because the runtime, the typed `Ready` observation,
    /// the bound listener, and the child now have one owner. The value is not
    /// armed: no `accept` is polled and no revocation is attempted.
    ///
    /// The absolute deadline and one-way cancellation are exactly the values
    /// bound into `verified` by [`LaunchOwner::accept_sign_in`]; this method
    /// takes no second context argument, so a stale or different cancellation
    /// source cannot be substituted. Every stage is fenced by a fresh gate.
    ///
    /// The synchronous `LocalSession::start_qualification` handshake is not
    /// cancellable mid-call and is not placed behind a timeout-wrapped detached
    /// spawn. It is fenced by a gate before and after the call. If it fails,
    /// the post-call gate is still observed first, so a failed attempt whose
    /// context expired during the call reports [`LaunchError::Cancelled`] or
    /// [`LaunchError::DeadlineExpired`] instead of an ordinary
    /// [`LaunchError::Sidecar`] failure.
    ///
    /// This synchronous method must run outside every Tokio runtime context.
    pub(crate) fn prepare(self, verified: VerifiedSession) -> Result<PreparedLaunch, LaunchError> {
        if inside_runtime() {
            let Self { mut runtime, .. } = self;
            runtime.shutdown_without_blocking();
            return Err(LaunchError::NestedRuntime);
        }
        if !Arc::ptr_eq(&self.owner_token, &verified.owner_token) {
            return Err(LaunchError::ForeignSession);
        }

        let Self {
            runtime,
            app_data,
            verified_python,
            owner_token: _,
        } = self;
        let VerifiedSession {
            session,
            owner_token: _,
            deadline,
            cancel,
        } = verified;
        gate(deadline, cancel.is_cancelled())?;

        // Typed Ready is the first effect. The account DB leaf is reached only
        // from `ReadyLaunch::prepare`'s exact `Ready` branch, and the listener
        // is bound only after a successful admission.
        let ready = runtime
            .block_on(ReadyLaunch::prepare(session, &app_data, deadline, &cancel))
            .map_err(LaunchError::Admission)?;
        gate(deadline, cancel.is_cancelled())?;

        let bridge = runtime
            .block_on(PreparedBridge::bind())
            .map_err(LaunchError::Bridge)?;
        gate(deadline, cancel.is_cancelled())?;

        // This blocking stage is intentionally outside `block_on`: the shared
        // guard probe calls Tauri's global `block_on`. It is a single
        // synchronous handshake, not a timeout-wrapped detached spawn, and it
        // cannot be aborted mid-call; the gates before and after are the only
        // cancellation/deadline observations around it.
        let started = LocalSession::start_qualification(&verified_python, &ready, &bridge);
        // Re-observe the bound context even when the handshake failed, so a
        // stale attempt cannot be misreported as an ordinary sidecar failure.
        gate(deadline, cancel.is_cancelled())?;
        let session = started.map_err(|_| LaunchError::Sidecar)?;
        gate(deadline, cancel.is_cancelled())?;

        Ok(PreparedLaunch {
            runtime,
            ready,
            bridge,
            session,
            cancel,
        })
    }
}

fn trusted_absolute_path(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.is_absolute()
}

fn inside_runtime() -> bool {
    tokio::runtime::Handle::try_current().is_ok()
}

fn gate(deadline: Instant, cancelled: bool) -> Result<(), LaunchError> {
    if cancelled {
        return Err(LaunchError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(LaunchError::DeadlineExpired);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Prepared launch
// ---------------------------------------------------------------------------

/// One prepared, unarmed launch: child, listener, original `Ready`, and runtime.
///
/// Private fields only. There is no session getter, no listener getter, no
/// endpoint or secret getter, and no `Clone`. Dropping this value reaps the
/// child through the existing `LocalRuntime` drop, closes the bound listener,
/// releases the account descriptors, and shuts the runtime down with the fixed
/// bound. It never revokes from drop.
pub(crate) struct PreparedLaunch {
    runtime: OwnedRuntime,
    ready: ReadyLaunch,
    bridge: PreparedBridge,
    session: LocalSession,
    cancel: Arc<BridgeCancellation>,
}

impl fmt::Debug for PreparedLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PreparedLaunch(..)")
    }
}

impl PreparedLaunch {
    /// Consume the prepared launch and run the one post-handshake
    /// revalidation on the owning runtime.
    ///
    /// The future [`ReadyLaunch::revalidate_for_install`] observes one fresh
    /// typed access read under `deadline` and the same launch cancellation,
    /// requires the exact retained policy version, and revalidates the retained
    /// descriptor path read-only. The result is the distinct
    /// [`ActivationCandidate`]; nothing is armed and no session is exposed.
    ///
    /// Any refusal drops the child, listener, descriptors, session, and runtime
    /// together. This synchronous method must run outside every Tokio runtime
    /// context.
    pub(crate) fn revalidate_for_install(
        self,
        deadline: Instant,
    ) -> Result<ActivationCandidate, LaunchError> {
        if inside_runtime() {
            let Self { mut runtime, .. } = self;
            runtime.shutdown_without_blocking();
            return Err(LaunchError::NestedRuntime);
        }
        let Self {
            runtime,
            ready,
            bridge,
            session,
            cancel,
        } = self;
        gate(deadline, cancel.is_cancelled())?;
        let revalidated = runtime
            .block_on(ready.revalidate_for_install(deadline, &cancel))
            .map_err(LaunchError::Admission)?;
        gate(deadline, cancel.is_cancelled())?;

        Ok(ActivationCandidate {
            runtime,
            revalidated,
            bridge,
            session,
            cancel,
            deadline,
        })
    }
}

/// The distinct opaque value produced by the post-handshake revalidation.
///
/// It owns the child, the bound listener, the opaque revalidated session, and
/// the runtime. It starts no `accept` loop and exposes no session. Only
/// [`ActivationCandidate::arm`] may consume it.
pub(crate) struct ActivationCandidate {
    runtime: OwnedRuntime,
    revalidated: RevalidatedLaunch,
    bridge: PreparedBridge,
    session: LocalSession,
    cancel: Arc<BridgeCancellation>,
    /// The exact absolute deadline the successful revalidation observed.
    ///
    /// `arm` re-observes it so activation cannot be installed after the
    /// revalidation context has expired.
    deadline: Instant,
}

impl fmt::Debug for ActivationCandidate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ActivationCandidate(..)")
    }
}

impl ActivationCandidate {
    /// Move the exact bridge, session, and runtime onto one owned thread and
    /// start the single inline serve loop.
    ///
    /// This is the only arm call. The eventual fresh setup activation gate must
    /// call it explicitly after its own attempt and activation-phase check; no
    /// app code exists in this slice. `arm` re-observes the exact post-handshake
    /// deadline carried in the candidate and the launch cancellation before it
    /// starts anything, so an activation that lost either race installs
    /// nothing.
    ///
    /// The active launch deliberately does not retain the sign-in cancellation
    /// source. `arm` mints one fresh one-way [`BridgeCancellation`] for the
    /// worker and the returned [`ActiveStopHandle`]; the context source held by
    /// the caller is dropped here, so external mutation of the sign-in source
    /// can no longer stop the armed launch. Only the user-facing stop handle
    /// owns the new source.
    ///
    /// The returned [`LocalSession`] still owns the supervisor child and must
    /// be reaped separately by the future app stop path. The returned
    /// [`ActiveStopHandle`] is the only stop surface.
    pub(crate) fn arm(self) -> Result<(LocalSession, ActiveStopHandle), LaunchError> {
        if inside_runtime() {
            let Self { mut runtime, .. } = self;
            runtime.shutdown_without_blocking();
            return Err(LaunchError::NestedRuntime);
        }
        let Self {
            runtime,
            revalidated,
            bridge,
            session,
            cancel,
            deadline,
        } = self;
        gate(deadline, cancel.is_cancelled())?;
        // The sign-in source is intentionally relinquished before the worker
        // starts; the fresh source below is the only thing stop can cancel.
        drop(cancel);

        let worker_cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&worker_cancel)));
        let worker_control = Arc::clone(&control);
        let (report, completion) = mpsc::sync_channel(1);

        std::thread::Builder::new()
            .name("kelp-qualification-launch".to_owned())
            .spawn(move || {
                run_worker(
                    runtime,
                    bridge,
                    revalidated,
                    worker_cancel,
                    worker_control,
                    report,
                );
            })
            .map_err(|_| LaunchError::WorkerSpawn)?;

        Ok((
            session,
            ActiveStopHandle {
                control,
                completion,
            },
        ))
    }
}

/// The closed post-quiescence retirement decision.
///
/// It is a pure function of the exact bridge stop reason and the committed
/// revocation request flag. It never inspects the session, never waits for a
/// stop, and never issues a revocation itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RetireDecision {
    /// Consume the quiescent bridge with exactly one revocation now.
    Revoke,
    /// Report without revocation.
    Stop,
}

/// Decide what to do after the serve loop returned its opaque quiescent value.
///
/// Fatal `accept` retirement is the explicit fail-closed case: the session is
/// retired immediately without waiting for a user stop that may never arrive,
/// and exactly one consuming revocation follows. A normal stop revokes only
/// when the user committed the explicit revocation request before launch
/// cancellation (or while the loop was already unwinding). A drop-only normal
/// abort commits no request and therefore revokes nothing.
fn retire_decision(
    bridge_stop: Result<(), BridgeServerError>,
    revocation_requested: bool,
) -> RetireDecision {
    match bridge_stop {
        Err(BridgeServerError::Accept) => RetireDecision::Revoke,
        _ if revocation_requested => RetireDecision::Revoke,
        _ => RetireDecision::Stop,
    }
}

/// The one worker entry point.
///
/// The opaque quiescent value is collected before any revocation decision.
/// There is no post-quiescence wait: the earliest fatal `accept` retirement is
/// copied into the report and triggers exactly one consuming revocation at
/// once, which lets the future Tauri consumer observe a fail-closed
/// notification instead of a session pinned until a user stop. A revocation
/// uses a fresh, separate cancellation source and deadline created after
/// quiescence, never the launch source or deadline.
fn run_worker(
    runtime: OwnedRuntime,
    bridge: PreparedBridge,
    revalidated: RevalidatedLaunch,
    launch_cancel: Arc<BridgeCancellation>,
    control: Arc<StopControl>,
    report: mpsc::SyncSender<WorkerReport>,
) {
    let report_value = runtime.block_on(async {
        let session = revalidated.into_gateway_session();
        let quiescent = bridge.run(session, &launch_cancel).await;
        let bridge_stop = quiescent.stop_result();

        let completion = match retire_decision(bridge_stop, control.revocation_requested()) {
            RetireDecision::Revoke => {
                let revoke_cancel = BridgeCancellation::new();
                let revoke_deadline = Instant::now() + REVOKE_BUDGET;
                StopCompletion::Revoked(quiescent.revoke(revoke_deadline, &revoke_cancel).await)
            }
            RetireDecision::Stop => StopCompletion::Stopped,
        };

        WorkerReport {
            completion,
            bridge_stop: Some(bridge_stop),
        }
    });

    // The report is observable before the bounded runtime shutdown. An
    // acknowledgement therefore never implies that runtime teardown finished.
    let _ = report.send(report_value);
    drop(runtime);
}

// ---------------------------------------------------------------------------
// Active stop
// ---------------------------------------------------------------------------

/// One observed worker completion. Private; [`StopReport`] is the surface.
#[derive(Clone, Copy)]
struct WorkerReport {
    completion: StopCompletion,
    bridge_stop: Option<Result<(), BridgeServerError>>,
}

/// The fixed completion class of one stop wait.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopCompletion {
    /// The worker attempted exactly one consuming revocation and observed this
    /// exact outcome.
    Revoked(RevocationOutcome),
    /// The worker stopped without a committed revocation request.
    Stopped,
    /// [`ActiveStopHandle::stop`] was called inside a Tokio runtime context.
    ///
    /// The call committed no revocation request and contacted no gateway. The
    /// consumed handle's destructor only requested local launch cancellation.
    NestedRuntime,
    /// The bounded wait expired. This is not confirmation.
    TimedOut,
    /// The worker channel disconnected before a report. This is not
    /// confirmation.
    Unjoined,
}

impl StopCompletion {
    const fn code(self) -> &'static str {
        match self {
            Self::Revoked(outcome) => outcome.code(),
            Self::Stopped => "stop_without_revocation",
            Self::NestedRuntime => "stop_nested_runtime",
            Self::TimedOut => "stop_timed_out",
            Self::Unjoined => "stop_unjoined",
        }
    }
}

/// The bounded result of one [`ActiveStopHandle::stop`].
///
/// `bridge_stop` preserves the earliest serve-loop retirement exactly as the
/// reviewed bridge reported it. It is absent when the wait timed out or the
/// channel disconnected. No value in this type is a remote or OS cleanup
/// claim beyond the one exact [`RevocationOutcome`] it may carry.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopReport {
    completion: StopCompletion,
    bridge_stop: Option<Result<(), BridgeServerError>>,
}

impl StopReport {
    /// True only for the exact [`RevocationOutcome::Acknowledged`].
    pub(crate) const fn acknowledged(self) -> bool {
        matches!(
            self.completion,
            StopCompletion::Revoked(RevocationOutcome::Acknowledged)
        )
    }

    /// The exact observed revocation outcome, if a revocation was attempted.
    pub(crate) const fn revocation_outcome(self) -> Option<RevocationOutcome> {
        match self.completion {
            StopCompletion::Revoked(outcome) => Some(outcome),
            _ => None,
        }
    }

    /// The earliest serve-loop retirement, if a worker report was observed.
    pub(crate) const fn bridge_stop(self) -> Option<Result<(), BridgeServerError>> {
        self.bridge_stop
    }

    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        self.completion.code()
    }
}

impl fmt::Display for StopReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for StopReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "StopReport({})", self.code())
    }
}

/// The only stop surface for one armed launch.
///
/// The value is `Send`, exposes no session or runtime, and never joins the
/// worker thread. Dropping it requests launch cancellation only.
pub(crate) struct ActiveStopHandle {
    control: Arc<StopControl>,
    completion: mpsc::Receiver<WorkerReport>,
}

impl fmt::Debug for ActiveStopHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ActiveStopHandle(..)")
    }
}

impl ActiveStopHandle {
    /// Commit revocation, cancel the launch, and wait for the bounded report.
    ///
    /// The request flag is stored before `BridgeCancellation::request_cancel`,
    /// so the worker cannot wake on cancellation and miss the request. There is
    /// no retry and no thread join.
    ///
    /// This synchronous call must run outside every Tokio runtime context,
    /// including a blocking-pool context entered by
    /// `tauri::async_runtime::spawn_blocking` (Tokio sets the runtime handle on
    /// its blocking threads). A call made inside such a context returns the
    /// distinct [`StopCompletion::NestedRuntime`] refusal and does not commit
    /// the revocation request or contact the gateway; the consumed handle's
    /// destructor still performs the ordinary local cancellation-only drop.
    /// The bounded wait itself stays on this plain thread.
    pub(crate) fn stop(self) -> StopReport {
        self.stop_within(STOP_WAIT_BOUND)
    }

    /// The same stop sequence with an explicit bounded wait.
    ///
    /// Module-private: the production surface is the fixed [`Self::stop`]
    /// bound. The pure smoke tests use this to prove expiry is not
    /// confirmation.
    fn stop_within(self, wait: Duration) -> StopReport {
        // Guard the mis-call before any remote intent is committed.
        if inside_runtime() {
            return StopReport {
                completion: StopCompletion::NestedRuntime,
                bridge_stop: None,
            };
        }
        self.control.request_revocation();
        match self.completion.recv_timeout(wait) {
            Ok(report) => StopReport {
                completion: report.completion,
                bridge_stop: report.bridge_stop,
            },
            Err(mpsc::RecvTimeoutError::Timeout) => StopReport {
                completion: StopCompletion::TimedOut,
                bridge_stop: None,
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => StopReport {
                completion: StopCompletion::Unjoined,
                bridge_stop: None,
            },
        }
    }
}

impl Drop for ActiveStopHandle {
    fn drop(&mut self) {
        // Drop is cancellation-only: no revocation request, no join, and no
        // claim that the worker or its remote session finished.
        self.control.cancel_only();
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_request_commits_revocation_before_launch_cancel() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = StopControl::new(Arc::clone(&cancel));

        assert!(!control.revocation_requested());
        assert!(!cancel.is_cancelled());

        control.request_revocation();

        // Cancellation is visible, and the flag the worker re-reads after that
        // wake is already committed.
        assert!(cancel.is_cancelled());
        assert!(control.revocation_requested());
    }

    #[test]
    fn drop_only_cancels_and_never_requests_revocation() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&cancel)));
        let (_sender, completion) = mpsc::sync_channel(1);

        {
            let _handle = ActiveStopHandle {
                control: Arc::clone(&control),
                completion,
            };
        }

        assert!(cancel.is_cancelled());
        assert!(!control.revocation_requested());
    }

    #[test]
    fn fatal_accept_without_a_stop_request_retires_immediately() {
        // The old worker waited for launch cancellation after collecting a
        // fatal `accept`, which pinned the session until a user stop. The
        // explicit fail-closed policy is an immediate single revocation.
        assert_eq!(
            retire_decision(Err(BridgeServerError::Accept), false),
            RetireDecision::Revoke
        );
        // A committed request does not change the fatal outcome; the
        // revocation is still attempted exactly once.
        assert_eq!(
            retire_decision(Err(BridgeServerError::Accept), true),
            RetireDecision::Revoke
        );
    }

    #[test]
    fn normal_stop_revokes_only_after_an_explicit_request() {
        assert_eq!(retire_decision(Ok(()), true), RetireDecision::Revoke);
        assert_eq!(retire_decision(Ok(()), false), RetireDecision::Stop);
    }

    #[test]
    fn drop_only_cancellation_never_revokes() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = StopControl::new(Arc::clone(&cancel));

        // The destructor path commits no revocation request.
        control.cancel_only();

        assert!(cancel.is_cancelled());
        assert!(!control.revocation_requested());
        assert_eq!(
            retire_decision(Ok(()), control.revocation_requested()),
            RetireDecision::Stop
        );
    }

    #[test]
    fn stop_inside_tokio_refuses_before_committing_remote_intent() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&cancel)));
        let (_sender, completion) = mpsc::sync_channel(1);
        let handle = ActiveStopHandle {
            control: Arc::clone(&control),
            completion,
        };

        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("outer runtime");
        let report = runtime.block_on(async { handle.stop_within(Duration::from_millis(1)) });

        assert_eq!(report.code(), "stop_nested_runtime");
        assert!(!report.acknowledged());
        assert_eq!(report.revocation_outcome(), None);
        assert_eq!(report.bridge_stop(), None);
        // No revocation request was committed. The consumed handle's own drop
        // only requested local cancellation.
        assert!(!control.revocation_requested());
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn stop_inside_a_blocking_pool_context_refuses() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&cancel)));
        let (_sender, completion) = mpsc::sync_channel(1);
        let handle = ActiveStopHandle {
            control: Arc::clone(&control),
            completion,
        };

        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("outer runtime");
        // `spawn_blocking` threads enter the runtime context, exactly like
        // `tauri::async_runtime::spawn_blocking`.
        let report = runtime.block_on(async move {
            tokio::task::spawn_blocking(move || handle.stop_within(Duration::from_millis(1)))
                .await
                .expect("join blocking task")
        });

        assert_eq!(report.code(), "stop_nested_runtime");
        assert!(!report.acknowledged());
        assert!(!control.revocation_requested());
    }

    #[test]
    fn bounded_wait_timeout_is_never_confirmation() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&cancel)));
        let (_sender, completion) = mpsc::sync_channel(1);
        let handle = ActiveStopHandle {
            control: Arc::clone(&control),
            completion,
        };

        let report = handle.stop_within(Duration::from_millis(1));

        assert_eq!(report.code(), "stop_timed_out");
        assert!(!report.acknowledged());
        assert_eq!(report.revocation_outcome(), None);
        assert_eq!(report.bridge_stop(), None);
        // The request was still committed before cancellation.
        assert!(control.revocation_requested());
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn a_late_acknowledgement_after_timeout_is_never_confirmation() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&cancel)));
        let (sender, completion) = mpsc::sync_channel(1);
        let handle = ActiveStopHandle {
            control,
            completion,
        };

        let report = handle.stop_within(Duration::from_millis(1));

        // The handle is consumed and its receiver is already dropped, so a
        // report that arrives after the bounded wait cannot mutate or
        // retroactively confirm the already-returned value.
        assert!(sender
            .send(WorkerReport {
                completion: StopCompletion::Revoked(RevocationOutcome::Acknowledged),
                bridge_stop: Some(Ok(())),
            })
            .is_err());

        assert_eq!(report.code(), "stop_timed_out");
        assert!(!report.acknowledged());
        assert_eq!(report.revocation_outcome(), None);
    }

    #[test]
    fn disconnected_channel_is_unjoined_and_not_confirmation() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&cancel)));
        let (sender, completion) = mpsc::sync_channel(1);
        drop(sender);

        let report = ActiveStopHandle {
            control,
            completion,
        }
        .stop_within(Duration::from_millis(1));

        assert_eq!(report.code(), "stop_unjoined");
        assert!(!report.acknowledged());
    }

    #[test]
    fn only_the_exact_acknowledgement_is_confirmed() {
        let acknowledged = StopReport {
            completion: StopCompletion::Revoked(RevocationOutcome::Acknowledged),
            bridge_stop: Some(Ok(())),
        };
        assert!(acknowledged.acknowledged());
        assert_eq!(
            acknowledged.revocation_outcome(),
            Some(RevocationOutcome::Acknowledged)
        );

        let not_confirmed = [
            StopCompletion::Revoked(RevocationOutcome::Refused),
            StopCompletion::Revoked(RevocationOutcome::Unconfirmed),
            StopCompletion::Stopped,
            StopCompletion::NestedRuntime,
            StopCompletion::TimedOut,
            StopCompletion::Unjoined,
        ];
        for completion in not_confirmed {
            let report = StopReport {
                completion,
                bridge_stop: None,
            };
            assert!(!report.acknowledged());
        }
    }

    #[test]
    fn a_report_is_returned_within_the_bound_and_keeps_the_retirement() {
        let cancel = Arc::new(BridgeCancellation::new());
        let control = Arc::new(StopControl::new(Arc::clone(&cancel)));
        let (sender, completion) = mpsc::sync_channel(1);
        sender
            .send(WorkerReport {
                completion: StopCompletion::Revoked(RevocationOutcome::Acknowledged),
                bridge_stop: Some(Err(BridgeServerError::Accept)),
            })
            .expect("send report");

        let report = ActiveStopHandle {
            control: Arc::clone(&control),
            completion,
        }
        .stop_within(Duration::from_secs(1));

        assert!(report.acknowledged());
        assert_eq!(report.bridge_stop(), Some(Err(BridgeServerError::Accept)));
        assert!(control.revocation_requested());
    }

    #[test]
    fn launch_errors_are_content_free() {
        let errors = [
            LaunchError::NestedRuntime,
            LaunchError::InvalidPaths,
            LaunchError::Runtime,
            LaunchError::ForeignSession,
            LaunchError::Admission(AdmissionError::Cancelled),
            LaunchError::Bridge(BridgeServerError::Bind),
            LaunchError::Sidecar,
            LaunchError::WorkerSpawn,
            LaunchError::Cancelled,
            LaunchError::DeadlineExpired,
        ];
        for error in errors {
            let code = error.code();
            assert_eq!(error.to_string(), code);
            assert_eq!(format!("{error:?}"), format!("LaunchError({code})"));
            assert!(!code.is_empty());
            assert!(!code.contains('/'));
        }
    }

    #[test]
    fn stop_reports_are_content_free() {
        let reports = [
            StopReport {
                completion: StopCompletion::Revoked(RevocationOutcome::Unconfirmed),
                bridge_stop: None,
            },
            StopReport {
                completion: StopCompletion::Stopped,
                bridge_stop: None,
            },
            StopReport {
                completion: StopCompletion::NestedRuntime,
                bridge_stop: None,
            },
            StopReport {
                completion: StopCompletion::TimedOut,
                bridge_stop: None,
            },
            StopReport {
                completion: StopCompletion::Unjoined,
                bridge_stop: None,
            },
        ];
        for report in reports {
            let code = report.code();
            assert_eq!(report.to_string(), code);
            assert_eq!(format!("{report:?}"), format!("StopReport({code})"));
            assert!(!code.contains('/'));
        }
    }

    #[test]
    fn runtime_owner_refusal_is_safe_inside_tokio() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("outer runtime");
        runtime.block_on(async {
            // The pre-fix refusal path returned with the runtime still owned, so
            // `OwnedRuntime`'s Drop called the blocking `shutdown_timeout` in a
            // Tokio context: that panics.
            let old = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(OwnedRuntime::new().expect("inner runtime"));
            }));
            assert!(
                old.is_err(),
                "the old runtime drop must panic inside a Tokio context"
            );

            // The fixed refusal takes the runtime out and shuts it down without
            // blocking. Nothing is joined and no child/bridge state is claimed.
            let mut owned = OwnedRuntime::new().expect("owned runtime");
            owned.shutdown_without_blocking();
            assert!(owned.runtime.is_none());
            // The now-empty owner drops without touching `shutdown_timeout`.
        });
    }

    #[test]
    fn public_shape_and_arm_policy_are_compile_time_fixed() {
        // `arm` is the only activation entry and returns the owned session plus
        // the stop handle, never a session or runtime getter.
        let _: fn(ActivationCandidate) -> Result<(LocalSession, ActiveStopHandle), LaunchError> =
            ActivationCandidate::arm;

        fn assert_send<T: Send>() {}
        assert_send::<LaunchOwner>();
        assert_send::<VerifiedSession>();
        assert_send::<PreparedLaunch>();
        assert_send::<ActivationCandidate>();
        assert_send::<ActiveStopHandle>();
        assert_send::<StopReport>();
    }
}
