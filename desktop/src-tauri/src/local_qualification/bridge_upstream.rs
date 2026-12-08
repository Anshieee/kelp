#![forbid(unsafe_code)]
//! Cancel-safe, one-turn relay between one owned gateway session and the later
//! local bridge socket.
//!
//! This is a private research slice. It is not declared by the product module
//! shim and nothing links it; the sealed Gate 2 scratch build stages it only so
//! its tests can compile beside the frozen client. It is not a listener, an
//! HTTP server, an FD owner, a credential minter, a provider adapter, a retry
//! loop, or a product runtime path. It performs no socket, TLS, file,
//! environment, log, clock-source or persistence access of its own. It consumes
//! only the frozen typed client entry point [`GatewaySession::start_chat`], the
//! frozen typed [`GatewayChatBody`] and [`InferenceRequestId`] values, the
//! frozen [`GatewayChatStream`] / [`ChatStreamItem`] stream contract, and the
//! frozen pure encoders [`encode_delta`] and [`encode_success`].
//!
//! # One turn
//!
//! [`BridgeTurn::open`] starts exactly one live upstream turn by awaiting the
//! one frozen `start_chat` future. It races that single future against an
//! owned cancellation wake and one exact absolute Tokio [`Instant`] deadline
//! (the caller's Tokio instant, passed unchanged to the frozen guard) rather
//! than retrying. The frozen client already bounds its own send and refusal
//! body with `Guard::bounded`, which observes the same absolute deadline but is
//! deadline-only. The outer race here is what covers TCP/TLS connect, response
//! headers, and the bounded refusal body for the caller's cancellation flag as
//! well as the deadline; a cancelled `open` drops the in-flight future, and
//! therefore its request/response, instead of waiting for the frozen phase to
//! finish.
//!
//! Cancellation has priority over a pending or late success. The flag is
//! checked before the race, the wake is selected ahead of the deadline and the
//! future, and both the flag and the exact deadline are re-observed after the
//! await. A result that arrives after cancellation is dropped, never
//! published.
//!
//! [`BridgeTurn::next`] races the same wake and deadline around exactly one
//! [`GatewayChatStream::next`] call. The turn owns the stream in an
//! `Option` and takes it out for each call. On cancellation, a client
//! failure, or an end of stream that has not produced the typed completion
//! proof, the taken stream is dropped immediately and no frame is published.
//! There is no retry on any path.
//!
//! # Frames and the single terminal
//!
//! The only output is the opaque [`ProviderFrame`] struct with two private
//! kinds:
//!
//! * a provisional frame wraps the exact frozen [`encode_delta`] frame for one
//!   validated provisional text delta. It never contains a `finish_reason` or
//!   a `[DONE]` marker.
//! * the terminal frame wraps the exact frozen [`encode_success`] frame, which
//!   emits the fixed `finish_reason: "stop"` record and the `data: [DONE]`
//!   record together. Its fields and kind are private, there is no
//!   crate-visible constructor, and it can only be produced by the
//!   module-private relay converter consuming the opaque
//!   [`crate::local_qualification::sse::CompletedStream`] proof that the
//!   frozen decoder mints after the exact gateway terminal/`[DONE]` sequence
//!   and a clean decoded end of body. No refusal, replay value, provisional
//!   delta, transport error, or truncated prefix can mint it, and no sibling
//!   module can fabricate or relabel a frame.
//!
//! A turn publishes exactly one terminal frame. After that the stream is
//! dropped and any further [`BridgeTurn::next`] call is a fixed
//! [`BridgeFailure::Malformed`] error: this bridge never returns a second
//! terminal, never returns a further delta, and never represents end of stream
//! as a clean zero-length or bare EOF claim. A missing or premature end of
//! stream is also a fixed [`BridgeFailure::Malformed`] error, not `Ok(None)`.
//!
//! # Outer socket ownership
//!
//! This module does not own an HTTP connection, a deadline policy beyond the
//! exact absolute one it is given, chunking, or closing. The outer socket
//! caller is responsible for honoring its own response deadline, writing each
//! returned frame as exactly one successful HTTP chunk, writing the final
//! zero-length chunk and closing only after it has observed
//! [`ProviderFrame::is_terminal`], and treating any [`BridgeFailure`] as the
//! end of that turn without a terminal frame. Dropping the turn or the stream
//! is this bridge's only upstream-close action; the bridge makes no claim that
//! the peer observed a FIN, that a provider was dispatched, or that a gateway
//! committed anything. The documented proof is bridge-level only.
//!
//! # Failure classes
//!
//! [`BridgeFailure`] is a closed, content-free classification:
//! [`BridgeFailure::Cancelled`], [`BridgeFailure::Deadline`],
//! [`BridgeFailure::Refused`], [`BridgeFailure::Unavailable`], and
//! [`BridgeFailure::Malformed`]. No variant, `Display`, or `Debug` renders a
//! URL, method, header, bearer, body byte, account, generation, request
//! identifier, status text, peer address, or underlying transport cause.
//! [`BridgeFailure::pre_header_http_status`] exposes only a static status the
//! outer caller may use before it has written any response header. It is not
//! an upstream status claim and must not be used after a response has begun.

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::watch;
use tokio::time::Instant;

use crate::local_qualification::gateway_wire::GatewayRefusal;
use crate::local_qualification::profile::{
    ChatStreamItem, GatewayChatBody, GatewayChatStream, GatewayClientError, GatewaySession,
    InferenceRequestId,
};
use crate::local_qualification::sidecar_stream::{encode_delta, encode_success};

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

/// One owned, one-way cancellation flag plus its persistent level signal.
///
/// The eventual worker owns one value (directly or behind an `Arc`), shares it
/// by reference with [`BridgeTurn::open`], and may call
/// [`BridgeCancellation::request_cancel`] from any task or thread. There is no
/// reset API and no re-arm. `flag` is the same atomic the frozen `start_chat`
/// receives, so the frozen stream also observes the cancellation on its next
/// check.
///
/// Waking uses a safe Tokio `watch` channel as a persistent level signal
/// rather than a bespoke `Mutex<Vec<Waker>>` registry and manual waiter ids:
/// `request_cancel` stores the atomic and publishes `true`, and
/// [`BridgeCancellation::wait`] subscribes, reads the current level, and then
/// awaits the next change. A cancellation that arrived before the wait
/// subscribed is seen by the level read; one that arrives after subscription
/// changes the version and wakes every receiver. Therefore no notification is
/// lost, any number of waiters observe the same one-way level, and dropping a
/// wait only drops its own receiver. The channel is never closed and the value
/// never returns to `false`.
pub(crate) struct BridgeCancellation {
    flag: AtomicBool,
    signal: watch::Sender<bool>,
}

impl BridgeCancellation {
    /// Create a live, not-yet-cancelled source.
    pub(crate) fn new() -> Self {
        let (signal, _receiver) = watch::channel(false);
        Self {
            flag: AtomicBool::new(false),
            signal,
        }
    }

    /// Permanently set the level flag and wake every current waiter.
    ///
    /// Calling this more than once is harmless and has no additional effect.
    pub(crate) fn request_cancel(&self) {
        self.flag.store(true, Ordering::Release);
        let _previous = self.signal.send_replace(true);
    }

    /// Observe the one-way level flag.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// The exact atomic the frozen client and stream observe.
    ///
    /// Crate-visible so the eventual bridge wiring can pass the same flag into
    /// [`GatewaySession::start_chat`] without a second, independently set
    /// cancellation source.
    pub(crate) fn flag(&self) -> &AtomicBool {
        &self.flag
    }

    /// Wait until the level flag is set.
    ///
    /// The returned future is cancellation-safe: dropping it only drops its
    /// own `watch` receiver. It never reports a wake that did not correspond
    /// to a completed [`BridgeCancellation::request_cancel`].
    pub(crate) async fn wait(&self) {
        let mut receiver = self.signal.subscribe();
        if *receiver.borrow() {
            return;
        }
        // `subscribe` marks the current version seen, so a cancellation that
        // happened before it is already visible in `borrow`, and one that
        // happens after it bumps the version so `changed` resolves. Neither
        // path can miss the level.
        let _ = receiver.changed().await;
    }
}

impl Default for BridgeCancellation {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Failure classes
// ---------------------------------------------------------------------------

/// One reviewed static status selected for a pre-header socket response.
///
/// The value can only be built from the frozen typed
/// [`GatewayRefusal::status`] selection or the local signed-expiry `401`
/// classification; no caller-supplied status enters the bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefusalStatus(u16);

impl RefusalStatus {
    const UNAUTHORIZED: Self = Self(401);

    const fn from_gateway(refusal: GatewayRefusal) -> Self {
        Self(refusal.status())
    }

    /// The exact static status number.
    pub(crate) const fn http(self) -> u16 {
        self.0
    }
}

/// Content-free semantic failure class for one bridge turn.
///
/// See the module documentation for the custody and outer-socket rules.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeFailure {
    /// The owned cancellation flag was set, including after a late success.
    Cancelled,
    /// The one exact absolute deadline elapsed, including after a late success.
    Deadline,
    /// A reviewed typed gateway refusal, or the local signed-expiry check.
    Refused(RefusalStatus),
    /// Connect/transport failure or a service-level `503`-class refusal.
    Unavailable,
    /// A framing, stream, projection, or turn-state violation.
    Malformed,
}

impl BridgeFailure {
    /// Stable, non-secret top-level code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "bridge_cancelled",
            Self::Deadline => "bridge_deadline",
            Self::Refused(_) => "bridge_refused",
            Self::Unavailable => "bridge_unavailable",
            Self::Malformed => "bridge_malformed",
        }
    }

    /// A static status the outer caller may use only before any response byte.
    ///
    /// This is a bridge-chosen mapping, not an upstream/provider status claim.
    /// Once the outer caller has written headers it must not use this value; it
    /// must end the chunked body without a terminal frame instead.
    pub(crate) const fn pre_header_http_status(self) -> Option<u16> {
        match self {
            Self::Cancelled => None,
            Self::Deadline => Some(504),
            Self::Refused(status) => Some(status.http()),
            Self::Unavailable => Some(503),
            Self::Malformed => Some(502),
        }
    }
}

impl fmt::Display for BridgeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for BridgeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BridgeFailure({})", self.code())
    }
}

impl std::error::Error for BridgeFailure {}

/// Map one frozen client failure onto the closed bridge class.
fn classify(error: GatewayClientError) -> BridgeFailure {
    match error {
        GatewayClientError::Cancelled => BridgeFailure::Cancelled,
        GatewayClientError::DeadlineExpired | GatewayClientError::RequestTimedOut => {
            BridgeFailure::Deadline
        }
        GatewayClientError::AccessExpired => BridgeFailure::Refused(RefusalStatus::UNAUTHORIZED),
        GatewayClientError::Refused(refusal) => match refusal {
            GatewayRefusal::ServicePaused | GatewayRefusal::ServiceUnavailable => {
                BridgeFailure::Unavailable
            }
            _ => BridgeFailure::Refused(RefusalStatus::from_gateway(refusal)),
        },
        GatewayClientError::ConnectFailed | GatewayClientError::TransportFailed => {
            BridgeFailure::Unavailable
        }
        _ => BridgeFailure::Malformed,
    }
}

// ---------------------------------------------------------------------------
// Bounded race
// ---------------------------------------------------------------------------

/// Await one future under the exact absolute deadline and the owned
/// cancellation level.
///
/// The caller must not retry on any error. Cancellation is checked before the
/// race and again after the future resolves, so it wins over a pending or late
/// success; the resolved value is dropped on that path. The deadline is the
/// same exact absolute Tokio instant passed to the frozen client, so a paused
/// or manually advanced test clock observes exactly the production ordering.
async fn race_bounded<F, T>(
    future: F,
    deadline: Instant,
    cancel: &BridgeCancellation,
) -> Result<T, BridgeFailure>
where
    F: Future<Output = T>,
{
    if cancel.is_cancelled() {
        return Err(BridgeFailure::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(BridgeFailure::Deadline);
    }

    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(future);
    tokio::pin!(sleep);

    let value = tokio::select! {
        biased;
        () = cancel.wait() => return Err(BridgeFailure::Cancelled),
        () = &mut sleep => return Err(BridgeFailure::Deadline),
        value = &mut future => value,
    };

    // Cancellation and the deadline are re-observed after the await so a
    // success that raced them is never published.
    if cancel.is_cancelled() {
        return Err(BridgeFailure::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(BridgeFailure::Deadline);
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// Provider frames
// ---------------------------------------------------------------------------

/// The closed provider-shaped frame set for one bridge turn.
///
/// The bytes are always the exact current frozen encoder output. The kind is a
/// private field: there is no crate-visible constructor and no way to change a
/// frame's kind after construction, so no sibling module can fabricate a
/// terminal frame or relabel a delta. Only the module-private relay converter
/// [`frame_for_item`], fed by the opaque
/// [`crate::local_qualification::sse::CompletedStream`] proof minted by
/// the frozen decoder, can build a terminal. There is no `Debug`
/// implementation because the bytes carry prompt text.
pub(crate) struct ProviderFrame {
    bytes: Vec<u8>,
    kind: FrameKind,
}

/// The private frame kind. No accessor and no mutation are exposed.
enum FrameKind {
    /// One provisional provider-shaped frame; never contains completion.
    Delta,
    /// The one terminal `finish_reason` plus `[DONE]` frame built only from a
    /// real typed completion proof.
    Terminal,
}

impl ProviderFrame {
    /// Wrap already-encoded provisional bytes. Module-private: only the relay
    /// converter may call this.
    fn delta(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            kind: FrameKind::Delta,
        }
    }

    /// Wrap the exact frozen [`encode_success`] output. Module-private: only
    /// the relay converter may call this, and only with encoder output derived
    /// from a decoder-minted
    /// [`crate::local_qualification::sse::CompletedStream`].
    fn terminal(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            kind: FrameKind::Terminal,
        }
    }

    /// The exact bounded frame bytes.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Whether this frame is the one terminal frame.
    pub(crate) const fn is_terminal(&self) -> bool {
        matches!(self.kind, FrameKind::Terminal)
    }
}

/// The turn's frame state, used to enforce exactly one terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnPhase {
    /// Provisional deltas or the one completion proof may still publish.
    Open,
    /// The one terminal frame was published; nothing else may.
    Terminal,
}

/// Convert one typed stream item into one bounded provider frame.
///
/// This is the sole mapping point: a delta goes through the frozen
/// [`encode_delta`], and only an already-minted
/// [`crate::local_qualification::sse::CompletedStream`] can go through the
/// frozen [`encode_success`]. A second conversion after the terminal is a fixed
/// malformed error.
fn frame_for_item(
    item: ChatStreamItem,
    phase: &mut TurnPhase,
) -> Result<ProviderFrame, BridgeFailure> {
    if *phase == TurnPhase::Terminal {
        return Err(BridgeFailure::Malformed);
    }
    match item {
        ChatStreamItem::Delta(text) => encode_delta(&text)
            .map(ProviderFrame::delta)
            .map_err(|_error| BridgeFailure::Malformed),
        ChatStreamItem::Completed(proof) => {
            // The sole `encode_success` call site: the proof was minted by
            // `SseDecoder::finish_at_eof` and is consumed here.
            let bytes = encode_success(proof).map_err(|_error| BridgeFailure::Malformed)?;
            *phase = TurnPhase::Terminal;
            Ok(ProviderFrame::terminal(bytes))
        }
    }
}

// ---------------------------------------------------------------------------
// One turn
// ---------------------------------------------------------------------------

/// One opened, cancel-safe live upstream turn.
///
/// The value borrows the session and the cancellation source only through the
/// `open` call; afterwards it owns the response stream until it publishes the
/// terminal frame or drops the turn. It implements neither `Debug`, `Clone`,
/// nor `Serialize`.
pub(crate) struct BridgeTurn<'a> {
    deadline: Instant,
    cancel: &'a BridgeCancellation,
    phase: TurnPhase,
    stream: Option<GatewayChatStream<'a>>,
}

impl<'a> BridgeTurn<'a> {
    /// Start exactly one live upstream turn.
    ///
    /// The one frozen `start_chat` future is raced against the cancellation
    /// level and the exact absolute deadline. Cancellation or deadline drops
    /// the in-flight future (including a connect, header wait, or refusal-body
    /// read) and returns the fixed class; no retry is attempted. On success the
    /// owned stream is retained for [`BridgeTurn::next`].
    pub(crate) async fn open(
        session: &'a GatewaySession,
        request_id: &InferenceRequestId,
        body: GatewayChatBody,
        deadline: Instant,
        cancel: &'a BridgeCancellation,
    ) -> Result<Self, BridgeFailure> {
        let opened = race_bounded(
            session.start_chat(request_id, body, deadline, cancel.flag()),
            deadline,
            cancel,
        )
        .await?;

        // The race already re-observed both, but keep the check adjacent to
        // publication so a late change still wins over the stored stream.
        if cancel.is_cancelled() {
            return Err(BridgeFailure::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(BridgeFailure::Deadline);
        }

        let stream = opened.map_err(classify)?;
        Ok(Self {
            deadline,
            cancel,
            phase: TurnPhase::Open,
            stream: Some(stream),
        })
    }

    /// Produce the next bounded provider frame.
    ///
    /// One `next` call is raced against the same cancellation level and exact
    /// absolute deadline. On cancellation, a client failure, or an end of
    /// stream before the typed completion proof, the owned stream is dropped
    /// immediately and no frame is published. On the typed completion proof
    /// the turn emits exactly one terminal [`ProviderFrame`], drops the
    /// stream, and refuses any further call. There is no retry and no clean
    /// zero/EOF representation.
    pub(crate) async fn next(&mut self) -> Result<ProviderFrame, BridgeFailure> {
        if self.phase == TurnPhase::Terminal {
            return Err(BridgeFailure::Malformed);
        }
        let Some(mut stream) = self.stream.take() else {
            return Err(BridgeFailure::Malformed);
        };

        let outcome = race_bounded(stream.next(), self.deadline, self.cancel).await;

        match outcome {
            // `stream` is dropped with this arm.
            Err(failure) => Err(failure),
            Ok(Err(error)) => Err(classify(error)),
            Ok(Ok(None)) => Err(BridgeFailure::Malformed),
            Ok(Ok(Some(item))) => {
                let frame = match frame_for_item(item, &mut self.phase) {
                    Ok(frame) => frame,
                    Err(failure) => return Err(failure),
                };
                // A cancellation or deadline that landed while the frame was
                // being encoded still wins; the frame and stream are dropped
                // and no terminal is recorded as published.
                if self.cancel.is_cancelled() {
                    self.phase = TurnPhase::Open;
                    return Err(BridgeFailure::Cancelled);
                }
                if Instant::now() >= self.deadline {
                    self.phase = TurnPhase::Open;
                    return Err(BridgeFailure::Deadline);
                }
                if frame.is_terminal() {
                    // The stream stays dropped: exactly one terminal.
                } else {
                    self.stream = Some(stream);
                }
                Ok(frame)
            }
        }
    }

    /// The exact absolute deadline this turn was opened with.
    pub(crate) const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether the one terminal frame has already been published.
    pub(crate) const fn is_terminal(&self) -> bool {
        matches!(self.phase, TurnPhase::Terminal)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use super::*;
    use crate::local_qualification::sidecar_stream::MAX_WIRE_BYTES;
    use crate::local_qualification::sse::{CompletedStream, SseDecoder, MAX_DELTA_UTF8_BYTES};

    /// Exact terminal record followed by the exact `[DONE]` record, matching
    /// the accepted gateway codec.
    const TERMINAL_AND_DONE: &str = concat!(
        "id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n",
        "data: [DONE]\n\n",
    );

    /// One accepted gateway delta record.
    fn delta_frame(seq: u8, json_string: &str) -> Vec<u8> {
        format!("id: {seq}\nevent: delta\ndata: {{\"text\":{json_string}}}\n\n").into_bytes()
    }

    /// The exact accepted four-record gateway stream.
    fn accepted_stream() -> Vec<u8> {
        let mut bytes = delta_frame(1, "\"alpha\"");
        bytes.extend_from_slice(&delta_frame(2, "\"beta\""));
        bytes.extend_from_slice(TERMINAL_AND_DONE.as_bytes());
        bytes
    }

    /// The exact terminal frame the frozen encoder must produce.
    fn expected_terminal() -> Vec<u8> {
        concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},",
            "\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        )
        .as_bytes()
        .to_vec()
    }

    /// A future that never resolves while it holds the drop spy.
    struct PendingSpy(Option<DropSpy>);

    impl Future for PendingSpy {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<()> {
            Poll::Pending
        }
    }

    /// Records its own drop.
    struct DropSpy(Arc<AtomicBool>);

    impl Drop for DropSpy {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn cancellation_is_a_one_way_level_flag_on_the_frozen_atomic() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<BridgeCancellation>();

        let cancel = BridgeCancellation::new();
        assert!(!cancel.is_cancelled());
        assert!(!cancel.flag().load(Ordering::Acquire));
        cancel.request_cancel();
        assert!(cancel.is_cancelled());
        assert!(cancel.flag().load(Ordering::Acquire));
        cancel.request_cancel();
        assert!(cancel.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn waiter_started_after_cancel_resolves_without_registration() {
        let cancel = BridgeCancellation::new();
        cancel.request_cancel();
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_secs(1), cancel.wait())
                .await
                .expect("already-cancelled wait returns");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn multiple_waiters_all_observe_one_cancel() {
        let cancel = Arc::new(BridgeCancellation::new());
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let cancel = Arc::clone(&cancel);
            tasks.push(tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(5), cancel.wait()).await
            }));
        }
        tokio::task::yield_now().await;
        cancel.request_cancel();
        for task in tasks {
            task.await.expect("waiter joined").expect("waiter woke");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_after_registration_wakes_every_waiter() {
        let cancel = BridgeCancellation::new();
        let (first, second, third, ()) = tokio::join!(
            async { tokio::time::timeout(Duration::from_secs(5), cancel.wait()).await },
            async { tokio::time::timeout(Duration::from_secs(5), cancel.wait()).await },
            async { tokio::time::timeout(Duration::from_secs(5), cancel.wait()).await },
            async {
                tokio::task::yield_now().await;
                cancel.request_cancel();
            },
        );
        first.expect("first waiter");
        second.expect("second waiter");
        third.expect("third waiter");
        assert!(cancel.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn ready_success_does_not_leave_a_spurious_wake() {
        let cancel = BridgeCancellation::new();
        let result = race_bounded(
            async { 5_u32 },
            Instant::now() + Duration::from_secs(30),
            &cancel,
        )
        .await;
        assert_eq!(result.unwrap(), 5);
        // A successful race must not have cancelled anything: a fresh waiter
        // stays pending until its own timeout elapses.
        assert!(tokio::time::timeout(Duration::from_secs(1), cancel.wait())
            .await
            .is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn pre_cancelled_race_does_not_poll_the_future() {
        let cancel = BridgeCancellation::new();
        cancel.request_cancel();
        let polled = Arc::new(AtomicBool::new(false));
        let marker = polled.clone();
        let future = poll_fn(move |_| {
            marker.store(true, Ordering::SeqCst);
            Poll::Ready(())
        });
        let result = race_bounded(future, Instant::now() + Duration::from_secs(30), &cancel).await;
        assert!(matches!(result, Err(BridgeFailure::Cancelled)));
        assert!(!polled.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn pre_expired_deadline_does_not_poll_the_future() {
        let cancel = BridgeCancellation::new();
        let polled = Arc::new(AtomicBool::new(false));
        let marker = polled.clone();
        let future = poll_fn(move |_| {
            marker.store(true, Ordering::SeqCst);
            Poll::Ready(())
        });
        let result = race_bounded(future, Instant::now() - Duration::from_secs(1), &cancel).await;
        assert!(matches!(result, Err(BridgeFailure::Deadline)));
        assert!(!polled.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn pending_open_or_body_operation_is_dropped_on_caller_cancellation() {
        let cancel = Arc::new(BridgeCancellation::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let spy = DropSpy(dropped.clone());
        let waiter = Arc::clone(&cancel);
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            waiter.request_cancel();
        });

        let result = race_bounded(
            PendingSpy(Some(spy)),
            Instant::now() + Duration::from_secs(30),
            &cancel,
        )
        .await;

        assert!(matches!(result, Err(BridgeFailure::Cancelled)));
        assert!(dropped.load(Ordering::SeqCst));
        trigger.await.expect("cancel trigger");
    }

    #[tokio::test(start_paused = true)]
    async fn exact_deadline_drops_a_pending_operation() {
        let cancel = BridgeCancellation::new();
        let dropped = Arc::new(AtomicBool::new(false));
        let spy = DropSpy(dropped.clone());

        let result = race_bounded(
            PendingSpy(Some(spy)),
            Instant::now() + Duration::from_millis(20),
            &cancel,
        )
        .await;

        assert!(matches!(result, Err(BridgeFailure::Deadline)));
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn late_cancellation_beats_an_already_ready_success() {
        let cancel = Arc::new(BridgeCancellation::new());
        let trigger = Arc::clone(&cancel);
        let future = poll_fn(move |_| {
            trigger.request_cancel();
            Poll::Ready(7_u32)
        });

        let result = race_bounded(future, Instant::now() + Duration::from_secs(30), &cancel).await;

        assert!(matches!(result, Err(BridgeFailure::Cancelled)));
    }

    #[test]
    fn provisional_delta_is_the_exact_frozen_encoder_frame() {
        let mut phase = TurnPhase::Open;
        let frame = frame_for_item(ChatStreamItem::Delta("alpha".to_owned()), &mut phase)
            .expect("provisional delta");

        assert!(!frame.is_terminal());
        assert_eq!(phase, TurnPhase::Open);
        assert_eq!(frame.as_bytes(), encode_delta("alpha").unwrap().as_slice());
        assert!(!frame
            .as_bytes()
            .windows(b"finish_reason".len())
            .any(|window| window == b"finish_reason"));
        assert!(!frame
            .as_bytes()
            .windows(b"[DONE]".len())
            .any(|window| window == b"[DONE]"));
        assert!(frame.as_bytes().len() <= MAX_WIRE_BYTES);
    }

    #[test]
    fn terminal_requires_a_real_decoder_proof_and_is_single() {
        let mut decoder = SseDecoder::new();
        let texts = decoder.feed(&accepted_stream()).expect("accepted feed");
        assert_eq!(texts, ["alpha", "beta"]);
        let proof: CompletedStream = decoder.finish_at_eof().expect("clean EOF proof");

        let mut phase = TurnPhase::Open;
        let frame =
            frame_for_item(ChatStreamItem::Completed(proof), &mut phase).expect("terminal frame");

        assert!(frame.is_terminal());
        assert_eq!(phase, TurnPhase::Terminal);
        assert_eq!(frame.as_bytes(), expected_terminal().as_slice());
        assert!(frame.as_bytes().ends_with(b"data: [DONE]\n\n"));
        assert!(frame
            .as_bytes()
            .windows(b"finish_reason".len())
            .any(|window| window == b"finish_reason"));
        assert!(frame.as_bytes().len() <= MAX_WIRE_BYTES);

        let second = frame_for_item(ChatStreamItem::Delta("late".to_owned()), &mut phase);
        assert!(matches!(second, Err(BridgeFailure::Malformed)));
    }

    #[test]
    fn decoder_refuses_every_incomplete_prefix() {
        let stream = accepted_stream();
        for end in 0..stream.len() {
            let mut decoder = SseDecoder::new();
            if decoder.feed(&stream[..end]).is_ok() {
                assert!(
                    decoder.finish_at_eof().is_err(),
                    "completion at prefix {end}"
                );
            }
        }
    }

    #[test]
    fn empty_nul_or_oversized_delta_is_a_fixed_malformed_error() {
        let mut phase = TurnPhase::Open;
        assert!(matches!(
            frame_for_item(ChatStreamItem::Delta(String::new()), &mut phase),
            Err(BridgeFailure::Malformed)
        ));
        assert!(matches!(
            frame_for_item(ChatStreamItem::Delta("a\u{0}b".to_owned()), &mut phase),
            Err(BridgeFailure::Malformed)
        ));
        let oversized = "a".repeat(MAX_DELTA_UTF8_BYTES + 1);
        assert!(matches!(
            frame_for_item(ChatStreamItem::Delta(oversized), &mut phase),
            Err(BridgeFailure::Malformed)
        ));
        assert_eq!(phase, TurnPhase::Open);
    }

    #[test]
    fn failure_classes_are_content_free_and_status_is_static() {
        assert!(matches!(
            classify(GatewayClientError::Cancelled),
            BridgeFailure::Cancelled
        ));
        assert!(matches!(
            classify(GatewayClientError::DeadlineExpired),
            BridgeFailure::Deadline
        ));
        assert!(matches!(
            classify(GatewayClientError::ConnectFailed),
            BridgeFailure::Unavailable
        ));
        assert!(matches!(
            classify(GatewayClientError::Refused(
                GatewayRefusal::ServiceUnavailable
            )),
            BridgeFailure::Unavailable
        ));
        assert!(matches!(
            classify(GatewayClientError::Refused(
                GatewayRefusal::PreviewNotEnabled
            )),
            BridgeFailure::Refused(_)
        ));
        assert!(matches!(
            classify(GatewayClientError::InvalidStream),
            BridgeFailure::Malformed
        ));

        let refusal = classify(GatewayClientError::Refused(
            GatewayRefusal::PreviewNotEnabled,
        ));
        assert_eq!(refusal.pre_header_http_status(), Some(403));
        assert_eq!(
            classify(GatewayClientError::Refused(
                GatewayRefusal::TemporarilyLimited
            ))
            .pre_header_http_status(),
            Some(429)
        );
        assert_eq!(
            classify(GatewayClientError::AccessExpired).pre_header_http_status(),
            Some(401)
        );
        assert_eq!(BridgeFailure::Deadline.pre_header_http_status(), Some(504));
        assert_eq!(
            BridgeFailure::Unavailable.pre_header_http_status(),
            Some(503)
        );
        assert_eq!(BridgeFailure::Malformed.pre_header_http_status(), Some(502));
        assert_eq!(BridgeFailure::Cancelled.pre_header_http_status(), None);

        for failure in [
            BridgeFailure::Cancelled,
            BridgeFailure::Deadline,
            BridgeFailure::Refused(RefusalStatus(403)),
            BridgeFailure::Unavailable,
            BridgeFailure::Malformed,
        ] {
            assert_eq!(format!("{failure}"), failure.code());
            assert_eq!(
                format!("{failure:?}"),
                format!("BridgeFailure({})", failure.code())
            );
            assert!(!format!("{failure:?}").contains("Bearer"));
            assert!(!format!("{failure:?}").contains("SECRET"));
        }
    }
}
