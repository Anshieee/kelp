#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![forbid(unsafe_code)]
//! One private, cancellable native sign-in attempt for the local qualification
//! slice.
//!
//! This module is deliberately **not** declared by the product module shim
//! (`local_qualification/mod.rs`); nothing links it. It is the single-attempt
//! sign-in core that a later, separately reviewed setup flow will call after an
//! explicit user gesture. It adds no IPC command, no status payload, no view,
//! no progress writer and no persisted state.
//!
//! [`sign_in`] runs exactly one attempt in this order:
//!
//! 1. one frozen issuer preflight under the caller's exact
//!    `Arc<QualificationProfile>`, before any socket is bound;
//! 2. one frozen [`CallbackListener::bind`] (ephemeral `127.0.0.1:0`);
//! 3. one hand-off of the reviewed authorization URL to the injected async
//!    [`BrowserOpener`] — the value is non-`Clone`/non-`Debug` and is moved
//!    once; this module makes no copy, retry or log, and the trusted opener may
//!    read [`AuthorizationUrl::as_str`] at the hand-off point. The hand-off is
//!    itself raced against the same cancellation source and absolute deadline;
//! 4. one frozen blocking [`CallbackListener::wait`] on the blocking pool,
//!    raced against the same cancellation source and the same absolute
//!    deadline;
//! 5. only after the listener returns the decoded, verified `CodeExchange`:
//!    one consuming `PreparedGatewayIssuer::exchange_for_gateway` and one
//!    `bootstrap`.
//!
//! The returned [`GatewaySession`] is the frozen typed value. This module adds
//! no bearer getter, no session constructor, no token constructor, no raw
//! accessor and no debug rendering of any protocol value.
//!
//! # One deadline, one cancellation source
//!
//! The caller supplies (a) the already-parsed profile, (b) one absolute Tokio
//! [`Instant`] deadline, (c) one `Arc<BridgeCancellation>` created fresh for
//! this attempt, and (d) the opener seam. There is no budget, URL, key, pin or
//! descriptor input.
//!
//! The same `Arc` is used for every phase: its flag is the exact
//! `&AtomicBool` handed to the frozen preflight, exchange, bootstrap and
//! listener, and its persistent `watch` level is the wake used by every race.
//! It is one-way and has no reset or re-arm; a fresh attempt must get a fresh
//! `Arc` from the caller. Cancellation outranks the deadline and any late
//! result: every race is re-observed after the await, so a value that arrived
//! after cancellation or at/after the deadline is dropped instead of
//! published.
//!
//! [`CancelGuard`] owns one clone of the `Arc` and is armed from the first
//! `await` until the final successful publish. Dropping the guard stores the
//! cancellation level through [`BridgeCancellation::request_cancel`], so a
//! failed phase, a bounded join that gives up, or an outer future that is
//! simply dropped all stop the blocking callback worker instead of letting it
//! outlive the attempt. Only the one success path disarms it.
//!
//! # Blocking callback wait
//!
//! [`CallbackListener::wait`] is synchronous socket code. It is moved onto
//! `tokio::task::spawn_blocking` and never polled on the async thread. The
//! reviewed listener observes cancellation at least every
//! `CANCEL_POLL_SLICE` (25 ms) while accepting and reading, but its fixed
//! 200/400 response write is bounded only by its own `TRANSFER_BUDGET` (3 s)
//! and does **not** consult cancellation. [`CALLBACK_JOIN_GRACE`] is that 3 s
//! transfer budget plus a 250 ms scheduling margin, and it is the bound used
//! when this module re-joins the worker after cancellation or deadline.
//!
//! Giving up on that join cannot stop a worker that ignores cancellation.
//! [`sign_in`] creates no runtime and takes no runtime argument, so the owner
//! of the runtime has one obligation on every exit path: after
//! `block_on`/`block_on`-equivalent returns, call `Runtime::shutdown_timeout`
//! with at least [`OWNED_RUNTIME_SHUTDOWN_BOUND`]. Plain `Runtime::drop` waits
//! indefinitely for a non-cooperating blocking worker and is forbidden there.
//! Because the worker already owns the cancelled level, that bound only has to
//! cover one in-flight fixed response write. It does not bound a browser
//! process; the opener owner supplies whatever process shutdown it needs.
//!
//! # Browser hand-off
//!
//! [`BrowserOpener`] is the typed async seam. The production system-browser
//! adapter lives in the separate, not-yet-linked `browser_gio` module and uses
//! the cached GIO default-URI launch on Linux; this module never spawns a
//! process, shells out to `xdg-open`, opens a webview, or accepts a
//! caller-supplied browser or endpoint. [`AuthorizationUrl`] is
//! non-`Clone`/non-`Debug` and is moved once, so this module cannot copy, retry
//! or re-enter the hand-off; `as_str()` exists for the trusted opener at the
//! point of hand-off, and the no-log/no-copy rule is a requirement on that
//! adapter, not something this module can enforce.
//!
//! The single call is wrapped in the same [`guarded`] race as every other
//! phase: cancellation and the absolute deadline are checked before it, the
//! opener future is raced against both, and both are re-observed afterwards.
//! The opener receives the same one-way attempt `Arc` and deadline, so it can
//! stop its own dispatch on cancellation, the deadline or an outer future drop.
//! The seam must not start detached browser work: the implementation owns the
//! exact dispatch lifetime and must drop any pending source and URL when its
//! returned future is dropped.
//!
//! Opening is irreversible once the URL reaches the external handler; a
//! cancellation or deadline observed after the actual OS hand-off cannot undo
//! a navigation or process the user's desktop already started, and this module
//! makes no such claim. There is no child process for this module to kill or
//! reap. Because the hand-off is a single owning move, no copy, retry or
//! alternate URL exists here.
//!
//! # Deliberate limits
//!
//! This module makes no access, grant, consent or revoke decision, reads no
//! credential, writes no storage, starts no process, and performs no retry or
//! alternate exchange. Live authority, bearer expiry, account binding and
//! stale-attempt revalidation against the current setup state are explicitly
//! owned by that later setup integration, not here. A `GatewaySession` handed
//! back by this function is a transport-level success only. An endpoint refusal
//! carried by [`SignInFailure::Bootstrap`] (for example a
//! `preview_not_enabled` refusal) is likewise not an access decision: the later
//! setup integration still owns the separate `GatewayAccess` result, including
//! the distinct no-enrollment and access-grant outcomes.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use qualification_attempt::AuthorizationUrl;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::local_qualification::bridge_upstream::BridgeCancellation;
use crate::local_qualification::callback_listener::{CallbackError, CallbackListener};
use crate::local_qualification::profile::{
    bootstrap, prepare_gateway_issuer, GatewayClientError, GatewaySession, QualificationProfile,
};

/// Fixed bound for re-joining the blocking callback worker.
///
/// The reviewed listener's fixed response write may take its full 3 s
/// `TRANSFER_BUDGET` without consulting cancellation; this adds a 250 ms
/// scheduling margin.
pub(crate) const CALLBACK_JOIN_GRACE: Duration = Duration::from_millis(3_250);

/// Minimum finite `Runtime::shutdown_timeout` for the owner of this attempt.
///
/// One in-flight fixed response write (3 s) plus the join grace margin. A
/// caller that tears the owning runtime down with plain `Runtime::drop` can
/// block indefinitely on a non-cooperating blocking worker.
pub(crate) const OWNED_RUNTIME_SHUTDOWN_BOUND: Duration = Duration::from_millis(3_500);

// ---------------------------------------------------------------------------
// Injected browser seam
// ---------------------------------------------------------------------------

/// Fixed, payload-free browser hand-off failure.
///
/// It carries no OS error, path, exit status, program name or URL fragment.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpenFailure;

/// The one typed async seam for the single browser hand-off.
///
/// # Contract
///
/// An implementation receives the one-use [`AuthorizationUrl`] by value, at
/// most once per attempt, together with the same absolute [`Instant`] deadline
/// and one-way attempt [`BridgeCancellation`] used by the surrounding
/// [`sign_in`] race, and must:
///
/// * complete only after it has either dispatched the URL to the platform
///   handler or abandoned the attempt; it must not leave detached browser work
///   behind when its future is dropped;
/// * check the attempt cancellation level, the absolute deadline and whether
///   its own result receiver is still live immediately before dispatching;
/// * drop any pending source and the [`AuthorizationUrl`] on cancellation, the
///   deadline, or an outer future drop;
/// * treat the hand-off as irreversible: once the URL is passed to the platform
///   handler, no cancellation or deadline in this module can undo it;
/// * never log, format, copy, persist or retain the URL, its query, or any part
///   of it (the type prevents `Debug`/`Clone`, but `as_str()` is deliberately
///   available to the trusted adapter);
/// * never retry, never open an alternate URL, never accept a caller-supplied
///   browser or endpoint, and never fall back to another mechanism;
/// * report only [`OpenFailure`], never an OS error string.
///
/// `AuthorizationUrl` is not `Clone`, `Debug` or `Serialize`, and is moved by
/// value, so this module enforces a single hand-off. This module never spawns a
/// process. The production GIO adapter is reviewed separately in `browser_gio`.
pub(crate) trait BrowserOpener {
    /// Start the browser for the one authorization URL.
    ///
    /// `deadline` and `cancel` are the exact same values the surrounding
    /// [`sign_in`] race uses; the future must not outlive them.
    async fn open_authorization_url(
        &mut self,
        url: AuthorizationUrl,
        deadline: Instant,
        cancel: Arc<BridgeCancellation>,
    ) -> Result<(), OpenFailure>;
}

// ---------------------------------------------------------------------------
// Fixed failure classification
// ---------------------------------------------------------------------------

/// Closed, content-free classification of one attempt.
///
/// No variant carries a URL, port, code, verifier, nonce, state, bearer,
/// account, generation, request identifier, peer address, OS error or product
/// error text. Phase variants carry only the frozen, payload-free error types
/// ([`GatewayClientError`], [`CallbackError`]), whose own `Display`/`Debug` are
/// bounded. `Display`/`Debug` here render one bounded top-level phase code;
/// [`SignInFailure::nested_code`] exposes only the frozen inner code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignInFailure {
    /// The caller's one-way cancellation level was observed.
    Cancelled,
    /// The caller's one absolute deadline was reached.
    Deadline,
    /// The frozen issuer preflight failed before any socket was bound.
    Preflight(GatewayClientError),
    /// Binding the loopback listener failed.
    Listener(CallbackError),
    /// The injected opener reported failure.
    Browser,
    /// The blocking callback wait or its worker failed.
    Callback(CallbackFailure),
    /// The consumed code exchange failed.
    Exchange(GatewayClientError),
    /// The same-origin bootstrap failed.
    Bootstrap(GatewayClientError),
}

/// Fixed callback-phase detail.
///
/// [`CallbackError`] already carries a closed, payload-free class for every
/// listener refusal. A worker panic or join failure has no listener class, so
/// it is the one additional variant. Neither carries request bytes, a peer
/// address, an OS error or a panic payload.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallbackFailure {
    /// The frozen listener returned one of its fixed classes.
    Failed(CallbackError),
    /// The blocking worker panicked or could not be joined.
    WorkerPanic,
}

impl CallbackFailure {
    /// Stable inner code for diagnostics.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Failed(error) => error.code(),
            Self::WorkerPanic => "worker_panic",
        }
    }
}

/// The deepest fixed code a gateway failure can name, without any text.
const fn gateway_inner_code(error: GatewayClientError) -> &'static str {
    match error.nested_code() {
        Some(code) => code,
        None => error.code(),
    }
}

impl SignInFailure {
    /// Stable caller-visible label. These are the only strings `Display` and
    /// `Debug` render; phase detail is available by matching the typed payload.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Deadline => "deadline",
            Self::Preflight(_) => "preflight",
            Self::Listener(_) => "listener",
            Self::Browser => "browser",
            Self::Callback(_) => "callback",
            Self::Exchange(_) => "exchange",
            Self::Bootstrap(_) => "bootstrap",
        }
    }

    /// The frozen inner code for a phase failure, when one exists.
    pub(crate) const fn nested_code(self) -> Option<&'static str> {
        match self {
            Self::Preflight(error) | Self::Exchange(error) | Self::Bootstrap(error) => {
                Some(gateway_inner_code(error))
            }
            Self::Listener(error) => Some(error.code()),
            Self::Callback(error) => Some(error.code()),
            Self::Cancelled | Self::Deadline | Self::Browser => None,
        }
    }
}

impl fmt::Display for SignInFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for SignInFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "SignInFailure({})", self.code())
    }
}

// ---------------------------------------------------------------------------
// Cancel-on-drop
// ---------------------------------------------------------------------------

/// Arms the shared cancellation level for the lifetime of one attempt.
///
/// Dropping while armed permanently sets the caller's level, so an early
/// return, a bounded join that gave up, or a dropped outer future all cancel
/// the blocking worker. Only the final success path disarms it.
struct CancelGuard {
    cancel: Arc<BridgeCancellation>,
    armed: bool,
}

impl CancelGuard {
    fn new(cancel: Arc<BridgeCancellation>) -> Self {
        Self {
            cancel,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.request_cancel();
        }
    }
}

// ---------------------------------------------------------------------------
// Attempt
// ---------------------------------------------------------------------------

/// Run exactly one native sign-in attempt and return the typed gateway session.
///
/// See the module documentation for the sequence, the deadline/cancellation
/// contract, the blocking-wait join bound, and the owning-runtime shutdown
/// obligation. The opener is called once, between two gates, with the single
/// authorization URL moved into it.
pub(crate) async fn sign_in<O>(
    profile: &Arc<QualificationProfile>,
    deadline: Instant,
    cancel: Arc<BridgeCancellation>,
    opener: &mut O,
) -> Result<GatewaySession, SignInFailure>
where
    O: BrowserOpener + ?Sized,
{
    let mut guard = CancelGuard::new(Arc::clone(&cancel));
    gate(&cancel, deadline)?;

    // Phase 1: the one frozen issuer preflight over this exact Arc, before any
    // listener exists. The same atomic cancellation level is passed inside.
    let prepared = guarded(
        async {
            prepare_gateway_issuer(profile, deadline, cancel.flag())
                .await
                .map_err(|error| gateway_failure(GatewayStep::Preflight, error))
        },
        deadline,
        &cancel,
    )
    .await?;

    gate(&cancel, deadline)?;

    // Phase 2: one ephemeral IPv4 loopback listener.
    let listener = CallbackListener::bind().map_err(listener_failure)?;
    gate(&cancel, deadline)?;

    // The one hand-off. `AuthorizationUrl` is non-`Clone`/non-`Debug` and is
    // moved into the opener, so this module cannot duplicate or print it. The
    // trusted adapter may read `as_str()` at the hand-off point; no retry exists.
    // The call is raced like every other phase, and the opener receives the
    // same owned attempt Arc so it can stop its own dispatch.
    let authorization = listener.authorization_url();
    gate(&cancel, deadline)?;
    let handoff_cancel = Arc::clone(&cancel);
    guarded(
        async move {
            opener
                .open_authorization_url(authorization, deadline, handoff_cancel)
                .await
                .map_err(|_| SignInFailure::Browser)
        },
        deadline,
        &cancel,
    )
    .await?;
    gate(&cancel, deadline)?;

    // Phase 3: the frozen blocking wait, raced on the same level and deadline.
    let wait_cancel = Arc::clone(&cancel);
    let exchange = await_blocking(
        move || listener.wait(wait_cancel.flag()).map_err(callback_failure),
        SignInFailure::Callback(CallbackFailure::WorkerPanic),
        deadline,
        &cancel,
        CALLBACK_JOIN_GRACE,
    )
    .await?;

    gate(&cancel, deadline)?;

    // Phase 4a: the one consuming code exchange. The decoded, verified
    // `CodeExchange` is moved in and cannot be reused afterwards.
    let input = guarded(
        async {
            prepared
                .exchange_for_gateway(exchange, deadline, cancel.flag())
                .await
                .map_err(|error| gateway_failure(GatewayStep::Exchange, error))
        },
        deadline,
        &cancel,
    )
    .await?;

    gate(&cancel, deadline)?;

    // Phase 4b: the one same-origin bootstrap.
    let session = guarded(
        async {
            bootstrap(input, deadline, cancel.flag())
                .await
                .map_err(|error| gateway_failure(GatewayStep::Bootstrap, error))
        },
        deadline,
        &cancel,
    )
    .await?;

    // Last gate before publishing: a session that completed after
    // cancellation or at/after the deadline is dropped, never returned.
    let session = settle(
        Ok(session),
        cancel.is_cancelled(),
        Instant::now() >= deadline,
    )?;
    guard.disarm();
    Ok(session)
}

// ---------------------------------------------------------------------------
// Pure boundary helpers
// ---------------------------------------------------------------------------

/// The three phases that consume the frozen gateway client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GatewayStep {
    Preflight,
    Exchange,
    Bootstrap,
}

/// Classify one frozen gateway client failure without erasing its closed type.
///
/// Cancellation and the absolute deadline become the native top-level classes
/// so a phase never nests a second cancellation/deadline label. Every other
/// fixed class (endpoint refusal, invalid token/session, transient, protocol,
/// local access expiry, issuer exchange class) stays attached to its phase.
fn gateway_failure(step: GatewayStep, error: GatewayClientError) -> SignInFailure {
    match error {
        GatewayClientError::Cancelled => SignInFailure::Cancelled,
        GatewayClientError::DeadlineExpired => SignInFailure::Deadline,
        error => match step {
            GatewayStep::Preflight => SignInFailure::Preflight(error),
            GatewayStep::Exchange => SignInFailure::Exchange(error),
            GatewayStep::Bootstrap => SignInFailure::Bootstrap(error),
        },
    }
}

/// Classify one frozen callback failure.
///
/// The listener's own `DeadlineExceeded`/`Cancelled` are the native classes.
/// Transfer/response timeouts, socket/protocol refusals and rejected request
/// classes remain callback-phase failures with their typed code.
fn callback_failure(error: CallbackError) -> SignInFailure {
    match error {
        CallbackError::Cancelled => SignInFailure::Cancelled,
        CallbackError::DeadlineExceeded => SignInFailure::Deadline,
        error => SignInFailure::Callback(CallbackFailure::Failed(error)),
    }
}

/// Classify the bind step. Cancellation/deadline keep native precedence; every
/// other fixed bind/socket class remains a listener-phase failure.
fn listener_failure(error: CallbackError) -> SignInFailure {
    match error {
        CallbackError::Cancelled => SignInFailure::Cancelled,
        CallbackError::DeadlineExceeded => SignInFailure::Deadline,
        error => SignInFailure::Listener(error),
    }
}

/// The purely observed outcome of the blocking race after the deadline branch
/// won, before this module sets its own cancellation level.
///
/// A cancellation already observed at that decision point wins. Otherwise the
/// result stays [`SignInFailure::Deadline`] through bounded cleanup even if an
/// external actor cancels the same monotone flag during the grace period: the
/// flag cannot distinguish sources after the decision point, and this helper
/// therefore makes no claim that it can.
fn elapsed_failure(externally_cancelled: bool) -> SignInFailure {
    if externally_cancelled {
        SignInFailure::Cancelled
    } else {
        SignInFailure::Deadline
    }
}

/// Cancellation/deadline precedence for one already-observed state.
///
/// Cancellation wins over the deadline, and the deadline is inclusive: a
/// `now` exactly equal to `deadline` is expired.
fn gate_at(cancelled: bool, now: Instant, deadline: Instant) -> Result<(), SignInFailure> {
    if cancelled {
        Err(SignInFailure::Cancelled)
    } else if now >= deadline {
        Err(SignInFailure::Deadline)
    } else {
        Ok(())
    }
}

/// Observe the shared level and the clock once.
fn gate(cancel: &BridgeCancellation, deadline: Instant) -> Result<(), SignInFailure> {
    gate_at(cancel.is_cancelled(), Instant::now(), deadline)
}

/// Settle one raced phase after re-observing cancellation and the deadline.
///
/// A late value never wins: if cancellation was observed after the await, or
/// the deadline had been reached, the value (or phase error) is dropped and
/// replaced by the fixed classification.
fn settle<T>(
    raced: Result<T, SignInFailure>,
    cancelled_after: bool,
    deadline_elapsed_after: bool,
) -> Result<T, SignInFailure> {
    if cancelled_after {
        Err(SignInFailure::Cancelled)
    } else if deadline_elapsed_after {
        Err(SignInFailure::Deadline)
    } else {
        raced
    }
}

/// Race one frozen async phase against the shared cancellation level and the
/// caller's absolute deadline, then re-observe both before publishing.
async fn guarded<F, T>(
    future: F,
    deadline: Instant,
    cancel: &BridgeCancellation,
) -> Result<T, SignInFailure>
where
    F: Future<Output = Result<T, SignInFailure>>,
{
    // `biased` polls cancellation first, then the deadline, then the phase, so
    // a wake that is already due wins even when the phase future is ready.
    let raced = tokio::select! {
        biased;
        () = cancel.wait() => Err(SignInFailure::Cancelled),
        () = tokio::time::sleep_until(deadline) => Err(SignInFailure::Deadline),
        value = future => value,
    };
    settle(raced, cancel.is_cancelled(), Instant::now() >= deadline)
}

/// Which branch of a blocking-phase race completed.
enum BlockingRace<R> {
    Joined(Result<R, tokio::task::JoinError>),
    Cancelled,
    Elapsed,
}

/// Run one blocking closure on the pool, bounded by cancellation and deadline.
///
/// `work` runs only if the attempt is live at entry. On cancellation or
/// deadline the shared level is set and the join is bounded by `join_grace` so
/// a non-cooperating worker cannot extend the attempt; a worker that still
/// does not finish is detached, and the owning-runtime shutdown obligation
/// documented at module level applies. `join_failure` labels a worker panic,
/// unless cancellation or the deadline was observed after the join, in which
/// case the fixed cancellation/deadline classification wins. In the deadline
/// branch the external level is re-read exactly once immediately before this
/// module sets it; that observation is the documented decision point.
async fn await_blocking<R, F>(
    work: F,
    join_failure: SignInFailure,
    deadline: Instant,
    cancel: &Arc<BridgeCancellation>,
    join_grace: Duration,
) -> Result<R, SignInFailure>
where
    F: FnOnce() -> Result<R, SignInFailure> + Send + 'static,
    R: Send + 'static,
{
    gate(cancel, deadline)?;

    let mut handle: JoinHandle<Result<R, SignInFailure>> = tokio::task::spawn_blocking(work);
    let race = tokio::select! {
        biased;
        () = cancel.wait() => BlockingRace::Cancelled,
        () = tokio::time::sleep_until(deadline) => BlockingRace::Elapsed,
        joined = &mut handle => BlockingRace::Joined(joined),
    };

    match race {
        BlockingRace::Joined(Ok(value)) => {
            settle(value, cancel.is_cancelled(), Instant::now() >= deadline)
        }
        BlockingRace::Joined(Err(_join_error)) => settle::<R>(
            Err(join_failure),
            cancel.is_cancelled(),
            Instant::now() >= deadline,
        ),
        BlockingRace::Cancelled => {
            cancel_and_join(&mut handle, cancel, join_grace).await;
            Err(SignInFailure::Cancelled)
        }
        BlockingRace::Elapsed => {
            // Decision point: re-observe the external level immediately before
            // this module signals its own stop. A cancellation already visible
            // here wins; otherwise the outcome stays Deadline through bounded
            // cleanup even if an external actor sets the same monotone flag
            // during the grace period. After `request_cancel` the flag cannot
            // distinguish the external source from this module, so no later
            // recheck can recover that information.
            let externally_cancelled = cancel.is_cancelled();
            cancel_and_join(&mut handle, cancel, join_grace).await;
            Err(elapsed_failure(externally_cancelled))
        }
    }
}

/// Set the shared level and wait at most `join_grace` for the worker.
async fn cancel_and_join<R>(
    handle: &mut JoinHandle<R>,
    cancel: &BridgeCancellation,
    join_grace: Duration,
) {
    cancel.request_cancel();
    let _ = tokio::time::timeout(join_grace, &mut *handle).await;
}

// ---------------------------------------------------------------------------
// Tests: pure helpers and pre-phase entry guards
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::Ordering;

    use crate::local_qualification::callback_listener::{
        CallbackError, CANCEL_POLL_SLICE, TOTAL_ATTEMPT_BUDGET, TRANSFER_BUDGET,
    };
    use crate::local_qualification::gateway_wire::GatewayRefusal;
    use crate::local_qualification::profile::IssuerTransportError;
    use crate::local_qualification::support::embedded_profile;

    fn live() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    fn live_source() -> Arc<BridgeCancellation> {
        Arc::new(BridgeCancellation::new())
    }

    struct RecordingOpener {
        opened: Arc<std::sync::atomic::AtomicBool>,
    }

    impl BrowserOpener for RecordingOpener {
        async fn open_authorization_url(
            &mut self,
            _url: AuthorizationUrl,
            _deadline: Instant,
            _cancel: Arc<BridgeCancellation>,
        ) -> Result<(), OpenFailure> {
            self.opened.store(true, Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn gate_prefers_cancellation_and_treats_the_deadline_as_inclusive() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);

        assert_eq!(gate_at(false, now, deadline), Ok(()));
        assert_eq!(
            gate_at(false, deadline, deadline),
            Err(SignInFailure::Deadline)
        );
        assert_eq!(
            gate_at(false, deadline + Duration::from_millis(1), deadline),
            Err(SignInFailure::Deadline)
        );
        assert_eq!(gate_at(true, now, deadline), Err(SignInFailure::Cancelled));
        assert_eq!(
            gate_at(true, deadline, deadline),
            Err(SignInFailure::Cancelled),
            "cancellation must outrank an expired deadline"
        );
    }

    #[test]
    fn settle_drops_late_values_and_preserves_live_phase_errors() {
        assert_eq!(settle(Ok(7u8), false, false), Ok(7));
        assert_eq!(settle(Ok(7u8), true, false), Err(SignInFailure::Cancelled));
        assert_eq!(
            settle(Ok(7u8), true, true),
            Err(SignInFailure::Cancelled),
            "cancellation must outrank the deadline"
        );
        assert_eq!(settle(Ok(7u8), false, true), Err(SignInFailure::Deadline));

        let phase = SignInFailure::Preflight(GatewayClientError::ConnectFailed);
        assert_eq!(settle::<u8>(Err(phase), false, false), Err(phase));
        assert_eq!(
            settle::<u8>(Err(phase), true, false),
            Err(SignInFailure::Cancelled),
            "a late phase error is relabelled by the observed cancellation"
        );
        assert_eq!(
            settle::<u8>(
                Err(SignInFailure::Exchange(GatewayClientError::RequestTimedOut)),
                false,
                true
            ),
            Err(SignInFailure::Deadline)
        );
    }

    #[test]
    fn failure_labels_are_the_fixed_closed_set_and_leak_nothing() {
        let failures = [
            (SignInFailure::Cancelled, "cancelled"),
            (SignInFailure::Deadline, "deadline"),
            (
                SignInFailure::Preflight(GatewayClientError::ConnectFailed),
                "preflight",
            ),
            (SignInFailure::Listener(CallbackError::Bind), "listener"),
            (SignInFailure::Browser, "browser"),
            (
                SignInFailure::Callback(CallbackFailure::Failed(CallbackError::TransferTimeout)),
                "callback",
            ),
            (
                SignInFailure::Callback(CallbackFailure::WorkerPanic),
                "callback",
            ),
            (
                SignInFailure::Exchange(GatewayClientError::RequestTimedOut),
                "exchange",
            ),
            (
                SignInFailure::Bootstrap(GatewayClientError::AccessExpired),
                "bootstrap",
            ),
        ];

        for (failure, label) in failures {
            assert_eq!(failure.code(), label);
            assert_eq!(failure.to_string(), label);
            assert_eq!(format!("{failure:?}"), format!("SignInFailure({label})"));
            assert!(failure.code().is_ascii());
            assert!(!failure.code().contains(' '));
        }

        let mut labels: Vec<&str> = failures.iter().map(|(failure, _)| failure.code()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), 8, "one bounded top-level code per phase");

        // Every payload is a fixed, Copy, content-free closed type, so the
        // classification owns no heap value that could carry request content.
        assert!(!std::mem::needs_drop::<SignInFailure>());
    }

    #[test]
    fn gateway_phase_failures_preserve_closed_detail_and_map_cancel_and_deadline() {
        for step in [
            GatewayStep::Preflight,
            GatewayStep::Exchange,
            GatewayStep::Bootstrap,
        ] {
            assert_eq!(
                gateway_failure(step, GatewayClientError::Cancelled),
                SignInFailure::Cancelled,
                "{step:?} must map its cancellation class to the native level"
            );
            assert_eq!(
                gateway_failure(step, GatewayClientError::DeadlineExpired),
                SignInFailure::Deadline,
                "{step:?} must map its deadline class to the native level"
            );
        }

        assert_eq!(
            gateway_failure(
                GatewayStep::Bootstrap,
                GatewayClientError::Refused(GatewayRefusal::PreviewNotEnabled)
            ),
            SignInFailure::Bootstrap(GatewayClientError::Refused(
                GatewayRefusal::PreviewNotEnabled
            )),
            "no-enrollment must stay distinct from a later access-grant decision"
        );
        assert_eq!(
            gateway_failure(
                GatewayStep::Bootstrap,
                GatewayClientError::Refused(GatewayRefusal::InvalidToken)
            ),
            SignInFailure::Bootstrap(GatewayClientError::Refused(GatewayRefusal::InvalidToken))
        );
        assert_eq!(
            gateway_failure(
                GatewayStep::Bootstrap,
                GatewayClientError::Refused(GatewayRefusal::SessionExpired)
            ),
            SignInFailure::Bootstrap(GatewayClientError::Refused(GatewayRefusal::SessionExpired))
        );
        assert_eq!(
            gateway_failure(
                GatewayStep::Bootstrap,
                GatewayClientError::Refused(GatewayRefusal::ServiceUnavailable)
            ),
            SignInFailure::Bootstrap(GatewayClientError::Refused(
                GatewayRefusal::ServiceUnavailable
            )),
            "a transient 503 must not collapse into a generic bootstrap label"
        );
        assert_eq!(
            gateway_failure(GatewayStep::Bootstrap, GatewayClientError::AccessExpired),
            SignInFailure::Bootstrap(GatewayClientError::AccessExpired),
            "the local signed-expiry refusal is its own fixed class"
        );
        assert_eq!(
            gateway_failure(
                GatewayStep::Exchange,
                GatewayClientError::Issuer(IssuerTransportError::UnexpectedStatus)
            ),
            SignInFailure::Exchange(GatewayClientError::Issuer(
                IssuerTransportError::UnexpectedStatus
            )),
            "the closed issuer transport classes must survive exchange"
        );
        assert_eq!(
            gateway_failure(GatewayStep::Preflight, GatewayClientError::RequestTimedOut),
            SignInFailure::Preflight(GatewayClientError::RequestTimedOut)
        );
        assert_eq!(
            gateway_failure(GatewayStep::Exchange, GatewayClientError::ConnectFailed),
            SignInFailure::Exchange(GatewayClientError::ConnectFailed)
        );
        assert_eq!(
            gateway_failure(GatewayStep::Bootstrap, GatewayClientError::TransportFailed),
            SignInFailure::Bootstrap(GatewayClientError::TransportFailed)
        );
        assert_eq!(
            gateway_failure(GatewayStep::Exchange, GatewayClientError::InvalidStream),
            SignInFailure::Exchange(GatewayClientError::InvalidStream),
            "a protocol refusal stays a typed phase failure"
        );

        let no_enrollment = gateway_failure(
            GatewayStep::Bootstrap,
            GatewayClientError::Refused(GatewayRefusal::PreviewNotEnabled),
        );
        assert_eq!(no_enrollment.code(), "bootstrap");
        assert_eq!(no_enrollment.nested_code(), Some("preview_not_enabled"));
        assert_eq!(format!("{no_enrollment:?}"), "SignInFailure(bootstrap)");
    }

    #[test]
    fn callback_failures_map_deadline_and_cancellation_but_keep_phase_classes() {
        assert_eq!(
            callback_failure(CallbackError::Cancelled),
            SignInFailure::Cancelled
        );
        assert_eq!(
            callback_failure(CallbackError::DeadlineExceeded),
            SignInFailure::Deadline
        );

        for error in [
            CallbackError::TransferTimeout,
            CallbackError::ResponseTimeout,
            CallbackError::Socket,
            CallbackError::PeerNotLoopback,
        ] {
            assert_eq!(
                callback_failure(error),
                SignInFailure::Callback(CallbackFailure::Failed(error)),
                "non-cancel/deadline listener class must remain a phase failure"
            );
        }
        assert_eq!(
            SignInFailure::Callback(CallbackFailure::Failed(CallbackError::TransferTimeout))
                .nested_code(),
            Some("transfer_timeout")
        );
    }

    #[test]
    fn elapsed_decision_prefers_observed_cancellation_and_keeps_deadline_otherwise() {
        assert_eq!(elapsed_failure(true), SignInFailure::Cancelled);
        assert_eq!(elapsed_failure(false), SignInFailure::Deadline);
    }

    #[tokio::test]
    async fn sign_in_refuses_a_pre_cancelled_attempt_before_the_opener() {
        let profile = embedded_profile().expect("embedded inert profile parses");
        let cancel = live_source();
        cancel.request_cancel();
        let opened = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut opener = RecordingOpener {
            opened: Arc::clone(&opened),
        };

        let outcome = sign_in(&profile, live(), cancel, &mut opener).await;

        assert_eq!(outcome.err(), Some(SignInFailure::Cancelled));
        assert!(
            !opened.load(Ordering::Acquire),
            "the browser seam must not be reached after cancellation"
        );
    }

    #[tokio::test]
    async fn sign_in_refuses_an_expired_deadline_before_the_opener() {
        let profile = embedded_profile().expect("embedded inert profile parses");
        let opened = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut opener = RecordingOpener {
            opened: Arc::clone(&opened),
        };

        let outcome = sign_in(&profile, Instant::now(), live_source(), &mut opener).await;

        assert_eq!(outcome.err(), Some(SignInFailure::Deadline));
        assert!(
            !opened.load(Ordering::Acquire),
            "the browser seam must not be reached at/after the deadline"
        );
    }

    #[test]
    fn join_grace_covers_the_reviewed_response_write() {
        assert_eq!(CALLBACK_JOIN_GRACE, Duration::from_millis(3_250));
        assert!(
            CALLBACK_JOIN_GRACE > TRANSFER_BUDGET,
            "the grace must exceed the fixed 3 s response write"
        );
        assert!(CALLBACK_JOIN_GRACE >= TRANSFER_BUDGET + Duration::from_millis(250));
        assert!(CALLBACK_JOIN_GRACE < TOTAL_ATTEMPT_BUDGET);
        assert!(
            CALLBACK_JOIN_GRACE > CANCEL_POLL_SLICE * 100,
            "the grace must cover many cancellation poll slices"
        );
    }

    #[test]
    fn owned_runtime_shutdown_bound_covers_the_join_grace() {
        assert_eq!(OWNED_RUNTIME_SHUTDOWN_BOUND, Duration::from_millis(3_500));
        assert!(OWNED_RUNTIME_SHUTDOWN_BOUND > CALLBACK_JOIN_GRACE);
        assert!(OWNED_RUNTIME_SHUTDOWN_BOUND < TOTAL_ATTEMPT_BUDGET);
    }

    #[test]
    fn cancel_guard_marks_the_shared_level_only_while_armed() {
        let cancel = live_source();
        assert!(!cancel.is_cancelled());
        {
            let _guard = CancelGuard::new(Arc::clone(&cancel));
        }
        assert!(cancel.is_cancelled(), "a dropped armed guard cancels");

        let cancel = live_source();
        {
            let mut guard = CancelGuard::new(Arc::clone(&cancel));
            guard.disarm();
        }
        assert!(!cancel.is_cancelled(), "a disarmed guard publishes live");
    }

    #[tokio::test(start_paused = true)]
    async fn guarded_publishes_a_live_value() {
        let cancel = live_source();
        let outcome = guarded(
            std::future::ready(Ok::<u8, SignInFailure>(7)),
            live(),
            &cancel,
        )
        .await;
        assert_eq!(outcome, Ok(7));
    }

    #[tokio::test(start_paused = true)]
    async fn guarded_refuses_a_value_after_cancellation() {
        let cancel = live_source();
        cancel.request_cancel();
        let outcome = guarded(
            std::future::ready(Ok::<u8, SignInFailure>(7)),
            live(),
            &cancel,
        )
        .await;
        assert_eq!(outcome, Err(SignInFailure::Cancelled));
    }

    #[tokio::test(start_paused = true)]
    async fn guarded_refuses_a_value_at_the_deadline() {
        let cancel = live_source();
        let now = Instant::now();
        let outcome = guarded(std::future::ready(Ok::<u8, SignInFailure>(7)), now, &cancel).await;
        assert_eq!(outcome, Err(SignInFailure::Deadline));
    }

    #[tokio::test(start_paused = true)]
    async fn guarded_relabels_a_late_phase_error_with_the_observed_cancellation() {
        let cancel = live_source();
        cancel.request_cancel();
        let outcome = guarded(
            std::future::ready(Err::<u8, SignInFailure>(SignInFailure::Preflight(
                GatewayClientError::ConnectFailed,
            ))),
            live(),
            &cancel,
        )
        .await;
        assert_eq!(outcome, Err(SignInFailure::Cancelled));
    }

    #[tokio::test(start_paused = true)]
    async fn guarded_maps_an_opener_failure_to_the_fixed_browser_label() {
        let cancel = live_source();
        let outcome = guarded(
            std::future::ready(Err::<u8, SignInFailure>(SignInFailure::Browser)),
            live(),
            &cancel,
        )
        .await;
        assert_eq!(outcome, Err(SignInFailure::Browser));
        assert_eq!(SignInFailure::Browser.code(), "browser");
    }

    #[tokio::test]
    async fn blocking_wait_publishes_a_live_completion() {
        let cancel = live_source();
        let outcome = await_blocking(
            || Ok::<u8, SignInFailure>(5),
            SignInFailure::Callback(CallbackFailure::WorkerPanic),
            live(),
            &cancel,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(outcome, Ok(5));
        assert!(!cancel.is_cancelled());
    }

    #[tokio::test]
    async fn blocking_wait_does_not_spawn_after_cancellation() {
        let cancel = live_source();
        cancel.request_cancel();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let outcome = await_blocking(
            move || {
                flag.store(true, Ordering::Release);
                Ok::<u8, SignInFailure>(1)
            },
            SignInFailure::Callback(CallbackFailure::WorkerPanic),
            live(),
            &cancel,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(outcome, Err(SignInFailure::Cancelled));
        assert!(!ran.load(Ordering::Acquire), "cancelled work must not run");
    }

    #[tokio::test]
    async fn blocking_wait_does_not_spawn_at_the_deadline() {
        let cancel = live_source();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let outcome = await_blocking(
            move || {
                flag.store(true, Ordering::Release);
                Ok::<u8, SignInFailure>(1)
            },
            SignInFailure::Callback(CallbackFailure::WorkerPanic),
            Instant::now(),
            &cancel,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(outcome, Err(SignInFailure::Deadline));
        assert!(!ran.load(Ordering::Acquire), "expired work must not run");
    }

    #[tokio::test]
    async fn blocking_wait_drops_a_late_value_after_cancellation() {
        let cancel = live_source();
        let canceller = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            canceller.request_cancel();
        });

        let started = std::time::Instant::now();
        let outcome = await_blocking(
            || {
                std::thread::sleep(Duration::from_millis(60));
                Ok::<u8, SignInFailure>(9)
            },
            SignInFailure::Callback(CallbackFailure::WorkerPanic),
            live(),
            &cancel,
            Duration::from_millis(250),
        )
        .await;
        assert_eq!(outcome, Err(SignInFailure::Cancelled));
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn blocking_wait_bounds_a_stubborn_worker_after_the_deadline() {
        let cancel = live_source();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let outcome = await_blocking(
            move || {
                let _ = release_rx.recv_timeout(Duration::from_millis(400));
                Ok::<u8, SignInFailure>(9)
            },
            SignInFailure::Callback(CallbackFailure::WorkerPanic),
            Instant::now() + Duration::from_millis(10),
            &cancel,
            Duration::from_millis(25),
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(outcome, Err(SignInFailure::Deadline));
        assert!(
            elapsed < Duration::from_millis(250),
            "bounded join waited {elapsed:?}"
        );
        assert!(cancel.is_cancelled(), "the join must set the level first");
        let _ = release_tx.send(());
    }

    #[tokio::test]
    async fn blocking_wait_labels_a_worker_panic_without_payload() {
        let cancel = live_source();
        let outcome = await_blocking(
            || -> Result<u8, SignInFailure> { panic!("synthetic worker panic") },
            SignInFailure::Callback(CallbackFailure::WorkerPanic),
            live(),
            &cancel,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(
            outcome,
            Err(SignInFailure::Callback(CallbackFailure::WorkerPanic))
        );
    }
}
