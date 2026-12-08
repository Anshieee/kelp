//! One already-accepted loopback connection for the owned preview bridge.
//!
//! This module is a private, bounded slice. It is not declared by the product
//! module shim and nothing links it; the sealed scratch build stages it only so
//! its tests compile beside the frozen parser, support primitives, and relay.
//! It owns exactly one request on one already-accepted Tokio [`TcpStream`]. It
//! creates no listener, accepts no connection, starts no browser, signs in no
//! user, selects no thread lifecycle, and never retries or re-dispatches.
//!
//! # Accepted shape
//!
//! The caller supplies the exact [`SocketAddrV4`] the listener bound. It must be
//! `127.0.0.1:<nonzero ephemeral port>`. [`serve_connection`] additionally
//! reads the socket's real local and peer addresses: the local address must be
//! exactly that bound value, and the peer address must be IPv4 loopback. No
//! IPv6 loopback, wildcard, or non-loopback peer is accepted. The pure
//! [`validate_connection_addresses`] predicate is unit-tested without a socket.
//!
//! The request head is parsed only by the reviewed
//! [`crate::local_qualification::bridge_request`] parser: exactly one `POST
//! /v1/chat/completions HTTP/1.1` head, the exact numeric `Host`, and the
//! closed header set. The declared body is the reviewed
//! [`crate::local_qualification::sidecar_wire::MAX_RAW_BYTES`] cap.
//!
//! # Credential custody
//!
//! One head-and-body buffer is allocated once, at its exact maximum
//! ([`MAX_REQUEST_BYTES`]), and is only ever read into in place: no growth
//! reallocation copies the live credential or raw request bytes. The buffer is
//! a [`Zeroizing`] allocation, so the head, the raw bearer bytes, and the raw
//! body are zeroized on every return path. The credential is checked with
//! [`ProviderSecret::matches`] against the borrowed parser slice immediately
//! after a complete head is parsed and before any further body read,
//! projection, or upstream work. A single socket read may coalesce a bounded
//! body prefix with the head; that prefix is already inside the fixed buffer
//! and is not read again before the check.
//!
//! # Turn
//!
//! One call computes one absolute [`tokio::time::Instant`] deadline
//! ([`TURN_BUDGET`], two seconds below the frozen twelve-second request
//! timeout). Head reads, body reads, the pre-upstream probe, the upstream
//! `open`, every frame read, and every response write share that exact
//! deadline; no step gets a fresh budget. The launch cancellation level is the
//! reviewed [`BridgeCancellation`] and is checked before and during every
//! await.
//!
//! After the exact declared body has been read, the bridge performs one
//! non-blocking one-byte probe on its owned read half. A zero-byte read (a
//! request-side half-close) or a byte (an overrun/pipelined request) is a
//! protocol failure: the bridge does not treat `FIN` as end-of-request because
//! the declared length already bounded it, and the supported Python `httpx`
//! client keeps its write side open until the response completes. While the
//! upstream turn is opening, while each frame is awaited, and while each
//! response write is in flight, the same read half is watched independently;
//! cancellation, deadline, EOF, or an extra byte drops the entire owned
//! turn/future without a new terminal and without retry. This is per
//! connection, not a global shutdown.
//!
//! A canonical idempotency key is minted exactly once, only after the body is
//! projected through the frozen
//! [`GatewayChatBody::from_provider_request`], and is used for the one
//! upstream open. There is no second attempt.
//!
//! # Response
//!
//! Only after the typed upstream open succeeds does the bridge write one fixed
//! `HTTP/1.1 200 OK` response head with `Content-Type: text/event-stream` and
//! `Transfer-Encoding: chunked`. Each opaque
//! [`crate::local_qualification::bridge_upstream::ProviderFrame`] becomes
//! exactly one lowercase-hex HTTP chunk. The terminal frame is written, then
//! the zero-length chunk, and only then does the handler return. A refusal,
//! cancellation, deadline, disconnect, partial read, partial write, or
//! upstream error after the head has begun aborts the body without a terminal
//! frame and without a retry.
//!
//! Before any response byte, a failure may be reported with a fixed status and
//! fixed body from a closed allowlist. No request byte, header value, peer
//! address, path, or credential is echoed. The failure is written only while
//! the turn is still live: cancellation wins with no response, and an elapsed
//! absolute deadline closes instead of writing.
//!
//! The bridge makes no claim that the peer observed the entire body or a
//! `FIN`. It only proves the bytes it wrote and the frame kind it observed.

#![forbid(unsafe_code)]

use std::fmt;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::local_qualification::bridge_request::{
    parse_request_head, BridgeHeadError, HeadProgress, MAX_HEAD_BYTES,
};
use crate::local_qualification::bridge_upstream::{
    BridgeCancellation, BridgeFailure, BridgeTurn, ProviderFrame,
};
use crate::local_qualification::profile::{GatewayChatBody, GatewaySession, InferenceRequestId};
use crate::local_qualification::sidecar_stream::MAX_WIRE_BYTES;
use crate::local_qualification::sidecar_wire::MAX_RAW_BYTES;
use crate::local_qualification::support::{mint_inference_operation_id, ProviderSecret};

/// One absolute turn budget.
///
/// The frozen gateway client keeps a private twelve-second request timeout.
/// This handler is deliberately two seconds below it so the bridge's own
/// cancellation and deadline win before the client's internal cut-off and no
/// second budget can be derived from it.
pub(crate) const TURN_BUDGET: Duration = Duration::from_secs(10);

/// Exact maximum request bytes held for one connection: the parser head cap
/// plus the frozen raw body cap. Allocated once and never grown.
pub(crate) const MAX_REQUEST_BYTES: usize = MAX_HEAD_BYTES + MAX_RAW_BYTES;

/// Exact maximum bytes in one provider frame, inherited from the frozen
/// encoder's wire bound.
pub(crate) const MAX_FRAME_BYTES: usize = MAX_WIRE_BYTES;

/// The single fixed success head. It is written only after a typed open.
const SUCCESS_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream\r\n\
Cache-Control: no-store\r\n\
Connection: close\r\n\
Transfer-Encoding: chunked\r\n\
\r\n";

/// The final zero-length chunk. Written only after the terminal frame.
const ZERO_CHUNK: &[u8] = b"0\r\n\r\n";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free refusal for one bridge connection.
///
/// No variant, `Display`, or `Debug` renders request bytes, header values, a
/// credential, a path, a peer address, a frame, or an underlying transport
/// cause. `Head` and `Upstream` delegate only to the nested fixed codes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeConnectionError {
    /// The trusted bound was not exactly `127.0.0.1:<nonzero>`.
    UntrustedBound,
    /// The real local/peer socket addresses did not match the trusted shape.
    AddressMismatch,
    /// The launch cancellation level was observed set.
    Cancelled,
    /// The one absolute turn deadline elapsed.
    Deadline,
    /// The request side closed before the exact declared body completed, or
    /// half-closed before the response head.
    Disconnected,
    /// Bytes beyond the exact declared body, including a pipelined request.
    ExtraBytes,
    /// The per-launch credential did not match the parsed bearer.
    Unauthorized,
    /// Clean EOF arrived before the request head completed.
    Truncated,
    /// The reviewed request parser refused the head or its buffered overrun.
    Head(BridgeHeadError),
    /// The frozen typed provider-body projector refused the exact body.
    BodyProjection,
    /// The pinned system CSPRNG refused the one idempotency-key draw.
    Entropy,
    /// The minted canonical identifier did not re-parse as a request id.
    Idempotency,
    /// The reviewed relay returned a fixed failure class.
    Upstream(BridgeFailure),
    /// A read or write on the owned socket failed.
    Io,
}

impl BridgeConnectionError {
    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::UntrustedBound => "bridge_connection_untrusted_bound",
            Self::AddressMismatch => "bridge_connection_address_mismatch",
            Self::Cancelled => "bridge_connection_cancelled",
            Self::Deadline => "bridge_connection_deadline",
            Self::Disconnected => "bridge_connection_disconnected",
            Self::ExtraBytes => "bridge_connection_extra_bytes",
            Self::Unauthorized => "bridge_connection_unauthorized",
            Self::Truncated => "bridge_connection_truncated",
            Self::Head(error) => error.code(),
            Self::BodyProjection => "bridge_connection_body_projection",
            Self::Entropy => "bridge_connection_entropy",
            Self::Idempotency => "bridge_connection_idempotency",
            Self::Upstream(error) => error.code(),
            Self::Io => "bridge_connection_io",
        }
    }

    /// The closed static status/body pair for a live pre-header failure.
    ///
    /// `None` means the connection is already past the live window (cancel or
    /// deadline) or the failure is a local/transport refusal that must simply
    /// close. No caller-supplied status can enter this mapping.
    const fn pre_header_response(self) -> Option<FixedResponse> {
        let status = match self {
            Self::UntrustedBound
            | Self::AddressMismatch
            | Self::Cancelled
            | Self::Deadline
            | Self::Io => return None,
            Self::Disconnected | Self::ExtraBytes | Self::Truncated | Self::BodyProjection => 400,
            Self::Unauthorized => 401,
            Self::Head(error) => error.http_status(),
            Self::Entropy | Self::Idempotency => 500,
            Self::Upstream(error) => match error.pre_header_http_status() {
                Some(status) => status,
                None => return None,
            },
        };
        FixedResponse::for_status(status)
    }
}

impl fmt::Display for BridgeConnectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for BridgeConnectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BridgeConnectionError({})", self.code())
    }
}

impl std::error::Error for BridgeConnectionError {}

// ---------------------------------------------------------------------------
// Fixed pre-header responses
// ---------------------------------------------------------------------------

/// One fixed status, reason, and body from the closed pre-header allowlist.
#[derive(Clone, Copy)]
struct FixedResponse {
    status: u16,
    reason: &'static str,
    body: &'static [u8],
}

impl FixedResponse {
    /// Map a status produced by a closed enum in this crate to its fixed
    /// status/body pair. An unknown status is refused rather than formatted.
    const fn for_status(status: u16) -> Option<Self> {
        let reason = match status {
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            409 => "Conflict",
            411 => "Length Required",
            413 => "Payload Too Large",
            415 => "Unsupported Media Type",
            429 => "Too Many Requests",
            431 => "Request Header Fields Too Large",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            505 => "HTTP Version Not Supported",
            _ => return None,
        };
        Some(Self {
            status,
            reason,
            body: body_for(status),
        })
    }
}

/// One fixed body per allowed status. Bodies are deliberately generic so the
/// specific validation failure is not observable across responses.
const fn body_for(status: u16) -> &'static [u8] {
    match status {
        400 => b"{\"error\":\"bad_request\"}\n",
        401 => b"{\"error\":\"unauthorized\"}\n",
        403 => b"{\"error\":\"forbidden\"}\n",
        404 => b"{\"error\":\"not_found\"}\n",
        405 => b"{\"error\":\"method_not_allowed\"}\n",
        409 => b"{\"error\":\"conflict\"}\n",
        411 => b"{\"error\":\"length_required\"}\n",
        413 => b"{\"error\":\"payload_too_large\"}\n",
        415 => b"{\"error\":\"unsupported_media_type\"}\n",
        429 => b"{\"error\":\"too_many_requests\"}\n",
        431 => b"{\"error\":\"request_header_fields_too_large\"}\n",
        500 => b"{\"error\":\"internal_server_error\"}\n",
        502 => b"{\"error\":\"bad_gateway\"}\n",
        503 => b"{\"error\":\"service_unavailable\"}\n",
        504 => b"{\"error\":\"gateway_timeout\"}\n",
        505 => b"{\"error\":\"http_version_not_supported\"}\n",
        _ => b"{\"error\":\"bridge_error\"}\n",
    }
}

// ---------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------

/// Whether `bound` is the only trusted loopback authority shape.
pub(crate) fn trusted_bound(bound: SocketAddrV4) -> bool {
    bound.ip() == &Ipv4Addr::LOCALHOST && bound.port() != 0
}

/// Verify the real socket addresses against the trusted bound.
///
/// The local address must be exactly the caller-supplied bound value and the
/// peer must be IPv4 loopback. This is pure so it can be tested without a
/// kernel socket.
pub(crate) fn validate_connection_addresses(
    bound: SocketAddrV4,
    local: SocketAddr,
    peer: SocketAddr,
) -> Result<(), BridgeConnectionError> {
    if !trusted_bound(bound) {
        return Err(BridgeConnectionError::UntrustedBound);
    }
    let SocketAddr::V4(local) = local else {
        return Err(BridgeConnectionError::AddressMismatch);
    };
    if local != bound {
        return Err(BridgeConnectionError::AddressMismatch);
    }
    let SocketAddr::V4(peer) = peer else {
        return Err(BridgeConnectionError::AddressMismatch);
    };
    if !peer.ip().is_loopback() {
        return Err(BridgeConnectionError::AddressMismatch);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reviewed relay view
// ---------------------------------------------------------------------------

/// The response writer's view of one opaque provider frame.
///
/// The production implementation is only [`ProviderFrame`]. The trait exists
/// so the response phase and chunk syntax can be unit-tested with inert bytes
/// without adding a constructor to the opaque relay type or forging a verified
/// gateway success.
pub(crate) trait Frame {
    /// The exact bounded frame bytes.
    fn frame_bytes(&self) -> &[u8];

    /// Whether this is the one terminal frame.
    fn is_terminal(&self) -> bool;
}

impl Frame for ProviderFrame {
    fn frame_bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    fn is_terminal(&self) -> bool {
        ProviderFrame::is_terminal(self)
    }
}

/// The response writer's view of one already-opened relay turn.
pub(crate) trait Turn {
    /// The frame type this turn publishes.
    type Frame: Frame;

    /// Produce the next frame, or the relay's fixed failure.
    fn next_frame(&mut self) -> impl Future<Output = Result<Self::Frame, BridgeFailure>> + '_;
}

impl Turn for BridgeTurn<'_> {
    type Frame = ProviderFrame;

    fn next_frame(&mut self) -> impl Future<Output = Result<ProviderFrame, BridgeFailure>> + '_ {
        BridgeTurn::next(self)
    }
}

// ---------------------------------------------------------------------------
// One connection
// ---------------------------------------------------------------------------

/// The per-turn trusted bound, owned credential, absolute deadline, and launch
/// cancellation level. Bundling them keeps the read/write helpers small and
/// makes it impossible to pass a different deadline to one step.
struct TurnConfig<'a> {
    bound: SocketAddrV4,
    secret: &'a ProviderSecret,
    deadline: Instant,
    cancel: &'a BridgeCancellation,
}

/// Handle exactly one already-accepted loopback connection.
///
/// The caller has already accepted the stream and owns its listener and
/// lifecycle. This function verifies the real local/peer addresses, splits the
/// stream into owned halves, computes the one absolute deadline, and runs one
/// request inline. It spawns no task and retries nothing.
pub(crate) async fn serve_connection(
    stream: TcpStream,
    bound: SocketAddrV4,
    secret: &ProviderSecret,
    session: &GatewaySession,
    cancel: &BridgeCancellation,
) -> Result<(), BridgeConnectionError> {
    if !trusted_bound(bound) {
        return Err(BridgeConnectionError::UntrustedBound);
    }
    let local = stream
        .local_addr()
        .map_err(|_| BridgeConnectionError::AddressMismatch)?;
    let peer = stream
        .peer_addr()
        .map_err(|_| BridgeConnectionError::AddressMismatch)?;
    validate_connection_addresses(bound, local, peer)?;

    let deadline = Instant::now() + TURN_BUDGET;
    let (read_half, write_half) = stream.into_split();
    let config = TurnConfig {
        bound,
        secret,
        deadline,
        cancel,
    };
    let open = move |body: GatewayChatBody, request_id: InferenceRequestId, deadline: Instant| async move {
        BridgeTurn::open(session, &request_id, body, deadline, cancel).await
    };
    run_connection(read_half, write_half, &config, open).await
}

/// Run one request, then report a fixed pre-header failure only while live.
///
/// The owned halves are dropped when this future completes, which is the only
/// close action. The bridge never claims the peer observed a `FIN`.
async fn run_connection<R, W, O, F, T>(
    mut read_half: R,
    mut write_half: W,
    config: &TurnConfig<'_>,
    open: O,
) -> Result<(), BridgeConnectionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    O: FnOnce(GatewayChatBody, InferenceRequestId, Instant) -> F,
    F: Future<Output = Result<T, BridgeFailure>>,
    T: Turn,
{
    let mut phase = ResponsePhase::PreHeader;
    let result =
        run_connection_inner(&mut read_half, &mut write_half, config, &mut phase, open).await;
    if let Err(error) = result {
        if phase == ResponsePhase::PreHeader
            && !config.cancel.is_cancelled()
            && Instant::now() < config.deadline
        {
            if let Some(fixed) = error.pre_header_response() {
                let _ = write_fixed_response(&mut write_half, fixed, config).await;
            }
        }
        return Err(error);
    }
    Ok(())
}

/// The one request/response state machine. `phase` becomes `Streaming` before
/// the first success byte, so a later failure can never emit a pre-header
/// response.
async fn run_connection_inner<R, W, O, F, T>(
    read_half: &mut R,
    write_half: &mut W,
    config: &TurnConfig<'_>,
    phase: &mut ResponsePhase,
    open: O,
) -> Result<(), BridgeConnectionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    O: FnOnce(GatewayChatBody, InferenceRequestId, Instant) -> F,
    F: Future<Output = Result<T, BridgeFailure>>,
    T: Turn,
{
    if !trusted_bound(config.bound) {
        return Err(BridgeConnectionError::UntrustedBound);
    }

    // One allocation at the exact maximum. No growth means no reallocation can
    // copy the live credential or raw request bytes.
    let mut buffer = Zeroizing::new(vec![0u8; MAX_REQUEST_BYTES]);
    let mut filled = 0usize;

    let (head_bytes, body_len) = loop {
        ensure_live(config)?;
        match parse_request_head(&buffer[..filled], config.bound) {
            Ok(HeadProgress::Complete(head)) => {
                // Authenticate the borrowed credential immediately. No further
                // body read, projection, allocation of request bytes, or
                // upstream work happens before this check.
                if !config.secret.matches(head.credential().as_bytes()) {
                    return Err(BridgeConnectionError::Unauthorized);
                }
                break (head.head_bytes(), head.body_len());
            }
            Ok(HeadProgress::NeedMore) => {}
            Err(error) => return Err(BridgeConnectionError::Head(error)),
        }
        if filled == MAX_REQUEST_BYTES {
            return Err(BridgeConnectionError::Head(BridgeHeadError::HeadTooLarge));
        }
        let read = read_bounded(read_half, &mut buffer[filled..], config).await?;
        if read == 0 {
            return Err(BridgeConnectionError::Truncated);
        }
        filled += read;
    };

    let mut body_filled = filled.saturating_sub(head_bytes);
    if body_filled > body_len {
        // The parser already refuses this in the same buffer; keep the exact
        // overrun classification if a future parser change ever misses it.
        return Err(BridgeConnectionError::Head(
            BridgeHeadError::BodyExceedsDeclaredLength,
        ));
    }
    while body_filled < body_len {
        let remaining = body_len - body_filled;
        let read = read_bounded(read_half, &mut buffer[filled..filled + remaining], config).await?;
        if read == 0 {
            return Err(BridgeConnectionError::Truncated);
        }
        filled += read;
        body_filled += read;
    }
    debug_assert_eq!(filled, head_bytes + body_len);
    debug_assert_eq!(body_filled, body_len);

    // After the exact declared body, observe any EOF or extra byte before the
    // upstream turn starts. A half-close here is a protocol failure, not an
    // alternative end-of-request.
    probe_downstream(read_half, config).await?;

    // Project only through the frozen typed constructor. The projection copies
    // the accepted body into its own zeroizing buffer, then the raw request
    // buffer is dropped and zeroized.
    let body = GatewayChatBody::from_provider_request(&buffer[head_bytes..head_bytes + body_len])
        .map_err(|_| BridgeConnectionError::BodyProjection)?;
    drop(buffer);

    let operation = mint_inference_operation_id().map_err(|_| BridgeConnectionError::Entropy)?;
    let request_id = InferenceRequestId::parse(operation.as_str())
        .map_err(|_| BridgeConnectionError::Idempotency)?;

    let mut turn = open_bounded(open(body, request_id, config.deadline), read_half, config).await?;

    // From here the success head may be written. Any later failure aborts the
    // chunked body without a new terminal.
    *phase = ResponsePhase::Streaming;
    await_write_streaming(
        async {
            write_half.write_all(SUCCESS_HEAD).await?;
            write_half.flush().await
        },
        read_half,
        config,
    )
    .await?;

    loop {
        let frame = next_frame_bounded(&mut turn, read_half, config).await?;
        let terminal = write_frame_chunk(write_half, read_half, &frame, config).await?;
        if terminal {
            await_write_streaming(
                async {
                    write_half.write_all(ZERO_CHUNK).await?;
                    write_half.flush().await
                },
                read_half,
                config,
            )
            .await?;
            return Ok(());
        }
    }
}

/// Response phase. Set to `Streaming` immediately before the success head is
/// attempted so a partial head never becomes a pre-header failure.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponsePhase {
    PreHeader,
    Streaming,
}

// ---------------------------------------------------------------------------
// Bounded I/O
// ---------------------------------------------------------------------------

fn ensure_live(config: &TurnConfig<'_>) -> Result<(), BridgeConnectionError> {
    if config.cancel.is_cancelled() {
        return Err(BridgeConnectionError::Cancelled);
    }
    if Instant::now() >= config.deadline {
        return Err(BridgeConnectionError::Deadline);
    }
    Ok(())
}

/// One request read, raced against the one deadline and launch cancellation.
async fn read_bounded<R>(
    read_half: &mut R,
    buffer: &mut [u8],
    config: &TurnConfig<'_>,
) -> Result<usize, BridgeConnectionError>
where
    R: AsyncRead + Unpin,
{
    let read = read_half.read(buffer);
    tokio::pin!(read);
    let sleep = tokio::time::sleep_until(config.deadline);
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        () = config.cancel.wait() => Err(BridgeConnectionError::Cancelled),
        () = &mut sleep => Err(BridgeConnectionError::Deadline),
        result = &mut read => result.map_err(|_| BridgeConnectionError::Io),
    }
}

/// One non-blocking one-byte probe after the exact body.
///
/// The read future is polled first. If a byte or EOF is already available it
/// wins; otherwise the `yield_now` arm returns `Ok(())` so a normal client that
/// keeps its write side open is not blocked.
async fn probe_downstream<R>(
    read_half: &mut R,
    config: &TurnConfig<'_>,
) -> Result<(), BridgeConnectionError>
where
    R: AsyncRead + Unpin,
{
    let mut probe = [0u8; 1];
    let read = read_half.read(&mut probe);
    tokio::pin!(read);
    let sleep = tokio::time::sleep_until(config.deadline);
    tokio::pin!(sleep);
    let yield_once = tokio::task::yield_now();
    tokio::pin!(yield_once);
    tokio::select! {
        biased;
        () = config.cancel.wait() => Err(BridgeConnectionError::Cancelled),
        () = &mut sleep => Err(BridgeConnectionError::Deadline),
        result = &mut read => Err(disconnect_from_read(result)),
        () = &mut yield_once => Ok(()),
    }
}

/// Await exactly one upstream open while independently watching downstream
/// EOF/extra bytes, cancellation, and the absolute deadline.
async fn open_bounded<R, F, T>(
    open: F,
    read_half: &mut R,
    config: &TurnConfig<'_>,
) -> Result<T, BridgeConnectionError>
where
    R: AsyncRead + Unpin,
    F: Future<Output = Result<T, BridgeFailure>>,
{
    let mut probe = [0u8; 1];
    let read = read_half.read(&mut probe);
    tokio::pin!(read);
    let sleep = tokio::time::sleep_until(config.deadline);
    tokio::pin!(sleep);
    tokio::pin!(open);
    tokio::select! {
        biased;
        () = config.cancel.wait() => Err(BridgeConnectionError::Cancelled),
        () = &mut sleep => Err(BridgeConnectionError::Deadline),
        result = &mut read => Err(disconnect_from_read(result)),
        result = &mut open => result.map_err(BridgeConnectionError::Upstream),
    }
}

/// Await one frame read while independently watching downstream EOF/extra
/// bytes, cancellation, and the absolute deadline.
async fn next_frame_bounded<R, T>(
    turn: &mut T,
    read_half: &mut R,
    config: &TurnConfig<'_>,
) -> Result<T::Frame, BridgeConnectionError>
where
    R: AsyncRead + Unpin,
    T: Turn,
{
    let next = turn.next_frame();
    tokio::pin!(next);
    let mut probe = [0u8; 1];
    let read = read_half.read(&mut probe);
    tokio::pin!(read);
    let sleep = tokio::time::sleep_until(config.deadline);
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        () = config.cancel.wait() => Err(BridgeConnectionError::Cancelled),
        () = &mut sleep => Err(BridgeConnectionError::Deadline),
        result = &mut read => Err(disconnect_from_read(result)),
        result = &mut next => result.map_err(BridgeConnectionError::Upstream),
    }
}

/// Map one probe-read outcome to the fixed disconnect class.
fn disconnect_from_read(result: io::Result<usize>) -> BridgeConnectionError {
    match result {
        Ok(0) | Err(_) => BridgeConnectionError::Disconnected,
        Ok(_) => BridgeConnectionError::ExtraBytes,
    }
}

/// Await one write future while watching downstream EOF/extra bytes,
/// cancellation, and the absolute deadline.
async fn await_write_streaming<R, F>(
    future: F,
    read_half: &mut R,
    config: &TurnConfig<'_>,
) -> Result<(), BridgeConnectionError>
where
    R: AsyncRead + Unpin,
    F: Future<Output = io::Result<()>>,
{
    let mut probe = [0u8; 1];
    let read = read_half.read(&mut probe);
    tokio::pin!(read);
    let sleep = tokio::time::sleep_until(config.deadline);
    tokio::pin!(sleep);
    tokio::pin!(future);
    tokio::select! {
        biased;
        () = config.cancel.wait() => Err(BridgeConnectionError::Cancelled),
        () = &mut sleep => Err(BridgeConnectionError::Deadline),
        result = &mut read => Err(disconnect_from_read(result)),
        result = &mut future => result.map_err(|_| BridgeConnectionError::Io),
    }
}

/// Write one fixed pre-header response. This write is only reached while live
/// and never observes the downstream read half: a request-side half-close may
/// still read the fixed refusal.
async fn write_fixed_response<W>(
    write_half: &mut W,
    fixed: FixedResponse,
    config: &TurnConfig<'_>,
) -> Result<(), BridgeConnectionError>
where
    W: AsyncWrite + Unpin,
{
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        fixed.status,
        fixed.reason,
        fixed.body.len(),
    );
    await_write_control(write_half.write_all(header.as_bytes()), config).await?;
    await_write_control(write_half.write_all(fixed.body), config).await?;
    await_write_control(write_half.flush(), config).await
}

/// Await one control-only write: cancellation and the absolute deadline, no
/// downstream observation.
async fn await_write_control<F>(
    future: F,
    config: &TurnConfig<'_>,
) -> Result<(), BridgeConnectionError>
where
    F: Future<Output = io::Result<()>>,
{
    let sleep = tokio::time::sleep_until(config.deadline);
    tokio::pin!(sleep);
    tokio::pin!(future);
    tokio::select! {
        biased;
        () = config.cancel.wait() => Err(BridgeConnectionError::Cancelled),
        () = &mut sleep => Err(BridgeConnectionError::Deadline),
        result = &mut future => result.map_err(|_| BridgeConnectionError::Io),
    }
}

/// Write one bounded HTTP chunk for one frame and report whether it was the
/// terminal frame.
async fn write_frame_chunk<W, R, F>(
    write_half: &mut W,
    read_half: &mut R,
    frame: &F,
    config: &TurnConfig<'_>,
) -> Result<bool, BridgeConnectionError>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    F: Frame,
{
    let bytes = frame.frame_bytes();
    if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES {
        return Err(BridgeConnectionError::Upstream(BridgeFailure::Malformed));
    }
    let size_line = format!("{:x}\r\n", bytes.len());
    let terminal = frame.is_terminal();
    await_write_streaming(
        async {
            write_half.write_all(size_line.as_bytes()).await?;
            write_half.write_all(bytes).await?;
            write_half.write_all(b"\r\n").await?;
            write_half.flush().await
        },
        read_half,
        config,
    )
    .await?;
    Ok(terminal)
}

// ---------------------------------------------------------------------------
// Tests: pure addresses and duplex response phases, no real sockets or session
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::Ipv6Addr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::local_qualification::bridge_request::MAX_HEADER_FIELDS;
    use crate::local_qualification::support::mint_provider_secret;

    const PORT: u16 = 49_152;
    const HOLD_OPEN: bool = false;
    const SHUT_WRITE: bool = true;

    /// A valid Python-shaped provider request accepted by the frozen
    /// projector.
    const PROVIDER_BODY: &[u8] = br#"{"model":"kelp-preview-local","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"again"}],"stream":true}"#;

    fn bound() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, PORT)
    }

    fn request(token: &str, body: &[u8]) -> Vec<u8> {
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\n\
Host: {}:{}\r\n\
Connection: keep-alive\r\n\
User-Agent: python-httpx/0.28.1\r\n\
Authorization: Bearer {token}\r\n\
Content-Type: application/json\r\n\
Accept: text/event-stream\r\n\
Accept-Encoding: identity\r\n\
Content-Length: {}\r\n\
\r\n",
            bound().ip(),
            bound().port(),
            body.len(),
        );
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    fn request_with_declared_length(token: &str, body: &[u8], declared: usize) -> Vec<u8> {
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\n\
Host: {}:{}\r\n\
Authorization: Bearer {token}\r\n\
Content-Type: application/json\r\n\
Content-Length: {declared}\r\n\
\r\n",
            bound().ip(),
            bound().port(),
        );
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    /// A test-only frame. It is inert bytes plus a terminal flag; it is not a
    /// `ProviderFrame` and makes no gateway-success claim.
    struct TestFrame {
        bytes: Vec<u8>,
        terminal: bool,
    }

    impl Frame for TestFrame {
        fn frame_bytes(&self) -> &[u8] {
            &self.bytes
        }

        fn is_terminal(&self) -> bool {
            self.terminal
        }
    }

    struct TestTurn {
        frames: VecDeque<TestFrame>,
        failure: Option<BridgeFailure>,
        calls: Arc<AtomicUsize>,
    }

    impl TestTurn {
        fn frames(frames: Vec<TestFrame>) -> Self {
            Self {
                frames: frames.into(),
                failure: None,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn with_calls(
            frames: Vec<TestFrame>,
            failure: BridgeFailure,
            calls: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                frames: frames.into(),
                failure: Some(failure),
                calls,
            }
        }
    }

    impl Turn for TestTurn {
        type Frame = TestFrame;

        fn next_frame(&mut self) -> impl Future<Output = Result<TestFrame, BridgeFailure>> + '_ {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let outcome = match self.frames.pop_front() {
                Some(frame) => Ok(frame),
                None => Err(self.failure.unwrap_or(BridgeFailure::Malformed)),
            };
            std::future::ready(outcome)
        }
    }

    fn frame(bytes: &[u8], terminal: bool) -> TestFrame {
        TestFrame {
            bytes: bytes.to_vec(),
            terminal,
        }
    }

    fn ready_open(
        frames: Vec<TestFrame>,
    ) -> impl FnOnce(
        GatewayChatBody,
        InferenceRequestId,
        Instant,
    ) -> std::future::Ready<Result<TestTurn, BridgeFailure>> {
        move |_body, _request_id, _deadline| std::future::ready(Ok(TestTurn::frames(frames)))
    }

    fn not_called_open(
        called: Arc<AtomicBool>,
    ) -> impl FnOnce(
        GatewayChatBody,
        InferenceRequestId,
        Instant,
    ) -> std::future::Ready<Result<TestTurn, BridgeFailure>> {
        move |_body, _request_id, _deadline| {
            called.store(true, Ordering::SeqCst);
            std::future::ready(Err(BridgeFailure::Malformed))
        }
    }

    fn pending_open(
        called: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    ) -> impl FnOnce(GatewayChatBody, InferenceRequestId, Instant) -> PendingOpen {
        move |_body, _request_id, _deadline| {
            called.store(true, Ordering::SeqCst);
            PendingOpen(Some(DropSpy(dropped)))
        }
    }

    /// A future that never resolves while holding a drop spy.
    struct PendingOpen(Option<DropSpy>);

    impl Future for PendingOpen {
        type Output = Result<TestTurn, BridgeFailure>;

        fn poll(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            std::task::Poll::Pending
        }
    }

    struct DropSpy(Arc<AtomicBool>);

    impl Drop for DropSpy {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Run one connection over a duplex pair. The peer writes the request and
    /// optionally half-closes, then reads to EOF. The handler owns the other
    /// endpoint split into read and write halves.
    async fn exchange<O, F, T>(
        request: &[u8],
        secret: ProviderSecret,
        deadline: Instant,
        cancel: Arc<BridgeCancellation>,
        open: O,
        shut_write: bool,
    ) -> (Result<(), BridgeConnectionError>, Vec<u8>)
    where
        O: FnOnce(GatewayChatBody, InferenceRequestId, Instant) -> F,
        F: Future<Output = Result<T, BridgeFailure>>,
        T: Turn,
    {
        let (client, server) = tokio::io::duplex(MAX_REQUEST_BYTES * 2);
        let (mut client_read, mut client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);

        let config = TurnConfig {
            bound: bound(),
            secret: &secret,
            deadline,
            cancel: cancel.as_ref(),
        };
        let handler = async { run_connection(server_read, server_write, &config, open).await };
        let peer = async {
            client_write
                .write_all(request)
                .await
                .expect("write request");
            if shut_write {
                client_write.shutdown().await.expect("shut request side");
            }
            let mut response = Vec::new();
            client_read
                .read_to_end(&mut response)
                .await
                .expect("read response");
            response
        };
        let (result, response) = tokio::join!(handler, peer);
        (result, response)
    }

    fn expected_chunk(bytes: &[u8]) -> Vec<u8> {
        let mut chunk = format!("{:x}\r\n", bytes.len()).into_bytes();
        chunk.extend_from_slice(bytes);
        chunk.extend_from_slice(b"\r\n");
        chunk
    }

    fn expected_success(frames: &[&[u8]]) -> Vec<u8> {
        let mut response = SUCCESS_HEAD.to_vec();
        for bytes in frames {
            response.extend_from_slice(&expected_chunk(bytes));
        }
        response.extend_from_slice(ZERO_CHUNK);
        response
    }

    #[test]
    fn frozen_bounds_are_exact() {
        assert_eq!(MAX_HEAD_BYTES, 8 * 1024);
        assert_eq!(MAX_HEADER_FIELDS, 16);
        assert_eq!(MAX_RAW_BYTES, 64 * 1024);
        assert_eq!(MAX_REQUEST_BYTES, 8 * 1024 + 64 * 1024);
        assert_eq!(MAX_FRAME_BYTES, 24_632);
        assert_eq!(TURN_BUDGET, Duration::from_secs(10));
        assert_eq!(
            TURN_BUDGET + Duration::from_secs(2),
            Duration::from_secs(12)
        );
        assert_eq!(
            SUCCESS_HEAD,
            b"HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream\r\n\
Cache-Control: no-store\r\n\
Connection: close\r\n\
Transfer-Encoding: chunked\r\n\
\r\n"
        );
        assert_eq!(ZERO_CHUNK, b"0\r\n\r\n");
    }

    #[test]
    fn trusted_bound_and_real_addresses_are_exact() {
        assert!(trusted_bound(bound()));

        let local: SocketAddr = bound().into();
        let peer: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000));
        assert_eq!(validate_connection_addresses(bound(), local, peer), Ok(()));
        let peer_other_loopback =
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), 5000));
        assert_eq!(
            validate_connection_addresses(bound(), local, peer_other_loopback),
            Ok(())
        );

        for bad_bound in [
            SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), PORT),
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PORT),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        ] {
            assert!(!trusted_bound(bad_bound));
            assert_eq!(
                validate_connection_addresses(bad_bound, local, peer),
                Err(BridgeConnectionError::UntrustedBound)
            );
        }

        let wrong_local: SocketAddr =
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, PORT + 1));
        assert_eq!(
            validate_connection_addresses(bound(), wrong_local, peer),
            Err(BridgeConnectionError::AddressMismatch)
        );
        let ipv6_local: SocketAddr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), PORT);
        assert_eq!(
            validate_connection_addresses(bound(), ipv6_local, peer),
            Err(BridgeConnectionError::AddressMismatch)
        );
        let ipv6_peer: SocketAddr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 5000);
        assert_eq!(
            validate_connection_addresses(bound(), local, ipv6_peer),
            Err(BridgeConnectionError::AddressMismatch)
        );
        let non_loopback: SocketAddr =
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 7), 5000));
        assert_eq!(
            validate_connection_addresses(bound(), local, non_loopback),
            Err(BridgeConnectionError::AddressMismatch)
        );
    }

    #[tokio::test]
    async fn wrong_credential_refuses_before_body_read_or_open() {
        let secret = mint_provider_secret().expect("system entropy");
        let wrong_token = "0".repeat(64);
        // Declare a body that is never sent: the 401 must not wait for it.
        let request = request_with_declared_length(&wrong_token, b"", 1024);
        let called = Arc::new(AtomicBool::new(false));
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            Arc::new(BridgeCancellation::new()),
            not_called_open(Arc::clone(&called)),
            HOLD_OPEN,
        )
        .await;

        assert!(matches!(result, Err(BridgeConnectionError::Unauthorized)));
        assert!(!called.load(Ordering::SeqCst));
        assert!(response.starts_with(b"HTTP/1.1 401 Unauthorized\r\n"));
        assert!(response.ends_with(b"{\"error\":\"unauthorized\"}\n"));
        assert!(!response
            .windows(wrong_token.len())
            .any(|window| window == wrong_token.as_bytes()));
        assert!(!response
            .windows(b"Host:".len())
            .any(|window| window == b"Host:"));
        assert!(!response
            .windows(b"Bearer".len())
            .any(|window| window == b"Bearer"));
    }

    #[tokio::test]
    async fn complete_request_streams_exactly_one_terminal_and_zero_chunk() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request(&token, PROVIDER_BODY);
        let delta = b"data: one\n\n";
        let terminal = b"data: [DONE]\n\n";
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            Arc::new(BridgeCancellation::new()),
            ready_open(vec![frame(delta, false), frame(terminal, true)]),
            HOLD_OPEN,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(response, expected_success(&[delta, terminal]));
        // Exactly one zero chunk and exactly one terminal record.
        assert_eq!(
            response
                .windows(ZERO_CHUNK.len())
                .filter(|window| *window == ZERO_CHUNK)
                .count(),
            1
        );
        assert_eq!(
            response
                .windows(b"[DONE]".len())
                .filter(|w| *w == b"[DONE]")
                .count(),
            1
        );
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(response
            .windows(b"Content-Type: text/event-stream".len())
            .any(|w| { w == b"Content-Type: text/event-stream" }));
    }

    #[tokio::test]
    async fn peer_half_close_before_success_is_refused() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request(&token, PROVIDER_BODY);
        let called = Arc::new(AtomicBool::new(false));
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            Arc::new(BridgeCancellation::new()),
            not_called_open(Arc::clone(&called)),
            SHUT_WRITE,
        )
        .await;

        assert!(matches!(result, Err(BridgeConnectionError::Disconnected)));
        assert!(!called.load(Ordering::SeqCst));
        assert!(response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
        assert!(response.ends_with(b"{\"error\":\"bad_request\"}\n"));
    }

    #[tokio::test]
    async fn already_buffered_overrun_is_refused_without_a_second_request() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let mut request = request(&token, b"{}");
        // The declared length is two; append a second complete request in the
        // same peer write. No second request may be parsed.
        request.extend_from_slice(&request.clone());
        let called = Arc::new(AtomicBool::new(false));
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            Arc::new(BridgeCancellation::new()),
            not_called_open(Arc::clone(&called)),
            HOLD_OPEN,
        )
        .await;

        assert!(matches!(
            result,
            Err(BridgeConnectionError::Head(
                BridgeHeadError::BodyExceedsDeclaredLength
            ))
        ));
        assert!(!called.load(Ordering::SeqCst));
        assert!(response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
    }

    #[tokio::test]
    async fn truncated_body_is_refused() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request_with_declared_length(&token, b"0123456789", 100);
        let called = Arc::new(AtomicBool::new(false));
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            Arc::new(BridgeCancellation::new()),
            not_called_open(Arc::clone(&called)),
            SHUT_WRITE,
        )
        .await;

        assert!(matches!(result, Err(BridgeConnectionError::Truncated)));
        assert!(!called.load(Ordering::SeqCst));
        assert!(response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
    }

    #[tokio::test]
    async fn invalid_body_is_refused_before_open() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request(&token, b"{\"model\":\"other\"}");
        let called = Arc::new(AtomicBool::new(false));
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            Arc::new(BridgeCancellation::new()),
            not_called_open(Arc::clone(&called)),
            HOLD_OPEN,
        )
        .await;

        assert!(matches!(result, Err(BridgeConnectionError::BodyProjection)));
        assert!(!called.load(Ordering::SeqCst));
        assert!(response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
    }

    #[tokio::test]
    async fn extra_bytes_while_opening_drop_the_open_future_and_refuse() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request(&token, PROVIDER_BODY);
        let (client, server) = tokio::io::duplex(MAX_REQUEST_BYTES * 2);
        let (mut client_read, mut client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);

        let called = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(BridgeCancellation::new());
        let config = TurnConfig {
            bound: bound(),
            secret: &secret,
            deadline: Instant::now() + Duration::from_secs(5),
            cancel: cancel.as_ref(),
        };
        let open = pending_open(Arc::clone(&called), Arc::clone(&dropped));
        let handler = async { run_connection(server_read, server_write, &config, open).await };
        let peer = async {
            client_write
                .write_all(&request)
                .await
                .expect("write request");
            for _ in 0..10_000 {
                if called.load(Ordering::SeqCst) {
                    break;
                }
                tokio::task::yield_now().await;
            }
            client_write.write_all(b"X").await.expect("extra byte");
            let mut response = Vec::new();
            client_read
                .read_to_end(&mut response)
                .await
                .expect("read response");
            response
        };
        let (result, response) = tokio::join!(handler, peer);

        assert!(called.load(Ordering::SeqCst), "opener was not reached");
        assert!(matches!(result, Err(BridgeConnectionError::ExtraBytes)));
        assert!(
            dropped.load(Ordering::SeqCst),
            "open future was not dropped"
        );
        assert!(response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
        assert!(!response.starts_with(b"HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn absolute_deadline_drops_open_without_a_success_response() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request(&token, PROVIDER_BODY);
        let dropped = Arc::new(AtomicBool::new(false));
        let called = Arc::new(AtomicBool::new(false));
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_millis(25),
            Arc::new(BridgeCancellation::new()),
            pending_open(Arc::clone(&called), Arc::clone(&dropped)),
            HOLD_OPEN,
        )
        .await;

        assert!(matches!(result, Err(BridgeConnectionError::Deadline)));
        assert!(called.load(Ordering::SeqCst));
        assert!(dropped.load(Ordering::SeqCst));
        assert!(response.is_empty(), "deadline must not write a response");
    }

    #[tokio::test]
    async fn launch_cancellation_drops_open_without_any_response() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request(&token, PROVIDER_BODY);
        let cancel = Arc::new(BridgeCancellation::new());
        let trigger = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            trigger.request_cancel();
        });
        let called = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            cancel,
            pending_open(Arc::clone(&called), Arc::clone(&dropped)),
            HOLD_OPEN,
        )
        .await;

        assert!(matches!(result, Err(BridgeConnectionError::Cancelled)));
        assert!(called.load(Ordering::SeqCst));
        assert!(dropped.load(Ordering::SeqCst));
        assert!(
            response.is_empty(),
            "cancellation must not write a response"
        );
    }

    #[tokio::test]
    async fn failure_after_the_head_has_no_terminal_and_no_retry() {
        let secret = mint_provider_secret().expect("system entropy");
        let token = secret.expose_hex().to_owned();
        let request = request(&token, PROVIDER_BODY);
        let delta = b"data: one\n\n";
        let calls = Arc::new(AtomicUsize::new(0));
        let turn_calls = Arc::clone(&calls);
        let (result, response) = exchange(
            &request,
            secret,
            Instant::now() + Duration::from_secs(5),
            Arc::new(BridgeCancellation::new()),
            move |_body, _request_id, _deadline| {
                std::future::ready(Ok(TestTurn::with_calls(
                    vec![frame(delta, false)],
                    BridgeFailure::Malformed,
                    Arc::clone(&turn_calls),
                )))
            },
            HOLD_OPEN,
        )
        .await;

        assert!(matches!(
            result,
            Err(BridgeConnectionError::Upstream(BridgeFailure::Malformed))
        ));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one delta and one failure; no retry"
        );
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(response.windows(delta.len()).any(|window| window == delta));
        assert!(
            !response
                .windows(ZERO_CHUNK.len())
                .any(|window| window == ZERO_CHUNK),
            "a failure after the head must not write the terminal zero chunk"
        );
    }

    #[test]
    fn fixed_response_allowlist_is_closed_and_content_free() {
        for (status, reason) in [
            (400, "Bad Request"),
            (401, "Unauthorized"),
            (403, "Forbidden"),
            (404, "Not Found"),
            (405, "Method Not Allowed"),
            (409, "Conflict"),
            (411, "Length Required"),
            (413, "Payload Too Large"),
            (415, "Unsupported Media Type"),
            (429, "Too Many Requests"),
            (431, "Request Header Fields Too Large"),
            (500, "Internal Server Error"),
            (502, "Bad Gateway"),
            (503, "Service Unavailable"),
            (504, "Gateway Timeout"),
            (505, "HTTP Version Not Supported"),
        ] {
            let fixed = FixedResponse::for_status(status).expect("allowed status");
            assert_eq!(fixed.status, status);
            assert_eq!(fixed.reason, reason);
            assert!(!fixed.body.is_empty());
            assert!(fixed.body.ends_with(b"\n"));
        }
        assert!(FixedResponse::for_status(418).is_none());
        assert!(FixedResponse::for_status(200).is_none());
        assert!(FixedResponse::for_status(0).is_none());

        for error in [
            BridgeConnectionError::UntrustedBound,
            BridgeConnectionError::AddressMismatch,
            BridgeConnectionError::Cancelled,
            BridgeConnectionError::Deadline,
            BridgeConnectionError::Disconnected,
            BridgeConnectionError::ExtraBytes,
            BridgeConnectionError::Unauthorized,
            BridgeConnectionError::Truncated,
            BridgeConnectionError::Head(BridgeHeadError::HeadTooLarge),
            BridgeConnectionError::BodyProjection,
            BridgeConnectionError::Entropy,
            BridgeConnectionError::Idempotency,
            BridgeConnectionError::Upstream(BridgeFailure::Cancelled),
            BridgeConnectionError::Upstream(BridgeFailure::Deadline),
            BridgeConnectionError::Upstream(BridgeFailure::Unavailable),
            BridgeConnectionError::Io,
        ] {
            assert_eq!(format!("{error}"), error.code());
            assert_eq!(
                format!("{error:?}"),
                format!("BridgeConnectionError({})", error.code())
            );
            assert!(!format!("{error:?}").contains("SECRET"));
            assert!(!format!("{error:?}").contains("Bearer"));
        }
    }

    #[test]
    fn failure_response_mapping_is_closed_and_live_aware() {
        assert!(BridgeConnectionError::Cancelled
            .pre_header_response()
            .is_none());
        assert!(BridgeConnectionError::Deadline
            .pre_header_response()
            .is_none());
        assert!(BridgeConnectionError::Io.pre_header_response().is_none());
        assert!(BridgeConnectionError::UntrustedBound
            .pre_header_response()
            .is_none());

        let unauthorized = BridgeConnectionError::Unauthorized
            .pre_header_response()
            .expect("401");
        assert_eq!(unauthorized.status, 401);
        let head = BridgeConnectionError::Head(BridgeHeadError::HeadTooLarge)
            .pre_header_response()
            .expect("431");
        assert_eq!(head.status, 431);
        let upstream = BridgeConnectionError::Upstream(BridgeFailure::Unavailable)
            .pre_header_response()
            .expect("503");
        assert_eq!(upstream.status, 503);
        assert!(BridgeConnectionError::Upstream(BridgeFailure::Cancelled)
            .pre_header_response()
            .is_none());
    }
}
