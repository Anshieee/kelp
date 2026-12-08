//! Typed, fixed-shape JSON client for the local qualification gateway.
//!
//! This is the first serial transport slice over the pure
//! [`crate::local_qualification::gateway_wire`] codec and the post-Hyper
//! [`crate::local_qualification::gateway_response`] framing check. It owns the
//! four JSON bootstrap/access/consent/revoke operations, one live inference
//! stream request, and one committed replay read:
//!
//! * [`prepare_gateway_issuer`] runs the reviewed issuer preflight once against
//!   one borrowed `Arc<QualificationProfile>` and returns the opaque
//!   [`PreparedGatewayIssuer`] typestate. [`PreparedGatewayIssuer::exchange_for_gateway`]
//!   consumes it and one [`CodeExchange`] into the only value accepted by
//!   [`bootstrap`], [`GatewayBootstrapInput`]. That input carries the exact
//!   cloned profile plus the moved [`VerifiedIssuerSession`], so a verified
//!   issuer and a preflight profile can never be independently paired.
//! * [`bootstrap`] consumes one [`GatewayBootstrapInput`] and sends exactly
//!   `POST /desktop/v1/session` with `Authorization: Bearer …`,
//!   `Content-Length: 0`, no `Content-Type`, and no body. A `200` must parse to
//!   exactly `{"account_id": …, "generation": …}`; only then is the opaque
//!   [`GatewaySession`] published.
//! * [`GatewaySession::access`] sends exactly one `GET /desktop/v1/access`
//!   with the same bearer and no body, `Content-Type`, or caller-selected
//!   format, and returns the strict typed status document.
//! * [`GatewaySession::accept_text_consent`] sends exactly one
//!   `POST /desktop/v1/consent/text` for the caller's already-checked
//!   [`PolicyVersion`]. It never reads `access`, infers the current version,
//!   auto-consents, or grants eligibility.
//! * [`GatewaySession::revoke`] consumes the session and sends exactly one
//!   `POST /desktop/v1/session/revoke` whose body binds the caller's
//!   [`RevocationOperation`] to the stored [`GatewayGeneration`]. Only an exact
//!   acknowledgement for that operation and generation is published. Any
//!   ambiguous post-submit outcome is `Unconfirmed`, is never retried, and
//!   never claims a remote revocation. The local session and bearer are dropped
//!   on every path.
//! * [`GatewaySession::start_chat`] sends exactly one fixed
//!   `POST /desktop/v1/inference/chat` with the same bearer, an explicit typed
//!   `Idempotency-Key`, and a [`GatewayChatBody`] projected only by
//!   [`sidecar_wire::project_chat_body`]. It borrows the session for the full
//!   stream lifetime and returns [`GatewayChatStream`], which yields only
//!   validated provisional deltas and mints an opaque [`sse::CompletedStream`]
//!   only after the exact terminal/`[DONE]` records and a clean decoded end of
//!   body. A stream error or cancellation is sticky and never publishes
//!   completion. Replay is a separate serial slice.
//! * [`GatewaySession::replay`] sends exactly one fixed
//!   `GET /desktop/v1/inference/chat/{request_id}/events?after=<cursor>` with
//!   the same bearer and no body, `Content-Type`, idempotency key, or caller
//!   query. A `200` must be a chunked `text/event-stream`; the bounded body is
//!   decoded only after a clean decoded end of body into an opaque
//!   [`sse::ReplaySuffix`] for the exact cursor. It never mints
//!   [`sse::CompletedStream`], never re-dispatches, and `404`/`405` are surface
//!   classifications whose body is not interpreted.
//!
//! # Fixed producer, no generic transport
//!
//! The module is a private child of the `profile` module, so it can use that
//! module's private fixed [`FixedEndpoint`] request builder and private pinned
//! `reqwest::Client`, but it exposes neither. Method, origin, path, and `Host`
//! come only from reviewed constants; no caller URL, method, header, query,
//! `Client`, `RequestBuilder`, or `Request` enters this API. The sole closed
//! parameterization is the private typed replay URL: the pinned origin, the one
//! reviewed replay route, an already-validated request identifier, and a closed
//! cursor digit. There is no reusable caller-URL helper. Every operation
//! performs exactly one `Client::execute` on the same CA-only, IPv4-loopback,
//! no-redirect, no-proxy, no-retry client described by
//! [`QualificationProfile`]. There is no retry loop.
//!
//! The six route mechanics are implemented once in private route-specific
//! helpers that accept only one already-validated bearer for their own typed
//! operation. [`bootstrap`] and [`GatewaySession`] remain the sole wrappers
//! that perform prechecks, signed expiry, and session ownership; the helpers
//! construct no issuer or session and expose no method, URL, header, or send.
//!
//! # Response discipline
//!
//! The response head is checked by `gateway_response` as JSON before any body
//! byte is read. The reader then accumulates bounded chunks until the client
//! reports a clean end of body and requires the observed byte count to equal
//! the declared `Content-Length` exactly. Only then does the route-specific
//! `gateway_wire` parser see the bytes. For live and replay bodies the shared
//! chunk read receives the exact remaining aggregate room, so an over-limit
//! chunk is refused before its `Bytes` is copied into application memory; a
//! zero-length fragment at exhausted room is still progress, not end of body.
//! `404` and `405` are surface
//! classifications: their body is framed but never interpreted. Refusal
//! documents are endpoint-scoped by the pure codec. Response I/O failures map
//! to fixed classes without underlying error text or body content.
//!
//! # Deadline, cancellation, and signed expiry
//!
//! Each call takes the caller's one absolute monotonic deadline and one
//! read-only cancellation flag. The flag and deadline are checked before a
//! request is sent, the whole send-and-read future is bounded by
//! `tokio::time::timeout_at`, and both are checked again after the await and
//! before publication. The verified access-token `exp` is also checked
//! strictly before every authorized call; there is no expiry grace. A request
//! already serialized on the wire cannot be unsent. For self-revoke, a
//! cancellation, deadline, timeout, unreadable/truncated body, unexpected
//! status, `503`, acknowledgement mismatch, or any other ambiguity after the
//! send is reported as [`GatewayClientError::Unconfirmed`]. Only an exact
//! definitive `400`/`401`/`409` refusal document is separately rejected; that
//! rejection is not a revocation claim.
//!
//! # Custody
//!
//! The bearer header is built in a preallocated [`Zeroizing`] scratch string,
//! validated as nonempty graphic ASCII of at most 16 384 characters, copied
//! once into a `HeaderValue`, and marked sensitive. Consent and revoke bodies
//! are exact bounded serde JSON with an explicit decimal `Content-Length`.
//! [`GatewaySession`] owns the uncloneable verified issuer, the typed binding,
//! and an immutable shared profile; it implements neither `Clone`, `Debug`, nor
//! `Serialize`, and exposes no bearer getter. Buffers owned by `reqwest`,
//! `hyper`, and the kernel are outside this module's wipe guarantee.
//!
//! The frozen peer contract is `gateway_https.py`, `preview_gateway_https.py`,
//! `preview_wire_codec.py`, and the local qualification contract §§4.2, 5.2,
//! and 6. This slice is also recorded against the implementation ledger
//! `KELP-AUDIT-IMPLEMENTATION-PROGRESS-2026-11-29.md`. It contains no issuer
//! wire logic of its own, and performs no adapter, listener, TLS setup, or live
//! exercise. The inference stream and replay slices cover live body and
//! committed suffix framing semantics only; adapter translation and live FIN
//! verification remain later slices.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qualification_attempt::CodeExchange;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE,
};
use reqwest::StatusCode;
use serde::Serialize;
use zeroize::Zeroizing;

use super::{
    prepare_issuer, FixedEndpoint, IssuerTransportError, PreparedIssuer, ProfileError,
    QualificationProfile, VerifiedIssuerSession, GATEWAY_ORIGIN,
};
use crate::local_qualification::gateway_response::{
    check_gateway_response, CheckedGatewayResponse, GatewayResponseError, GatewayResponseKind,
};
use crate::local_qualification::gateway_wire::{
    self, AccountId, GatewayAccess, GatewayBootstrap, GatewayConsent, GatewayEndpoint,
    GatewayGeneration, GatewayRefusal, GatewayRevoke, GatewayWireError, PolicyVersion,
    RevocationOperation, MAX_WIRE_BYTES,
};
use crate::local_qualification::sidecar_wire;
use crate::local_qualification::sse::{
    parse_finalized_replay, CompletedStream, ReplayCursor, ReplaySuffix, SseDecoder,
};

/// Largest accepted access-token body, matching the frozen gateway bearer rule.
const MAX_BEARER_TOKEN_CHARS: usize = 16_384;

/// Exact RFC 6750 scheme prefix sent on every request.
const BEARER_SCHEME: &str = "Bearer ";

/// Exact JSON media type accepted by the frozen consent/revoke routes.
const JSON_MEDIA_TYPE: &str = "application/json";

/// Exact bootstrap framing: an explicit zero length and no body document.
const EMPTY_LENGTH: &str = "0";

/// Exact typed header carrying the caller's inference request identifier.
const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// Bound on how long one stalled body read may hold before the cancellation
/// flag and absolute deadline are re-observed. This is a poll interval, not a
/// second deadline.
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Maximum provisional deltas that one chunk can release for publication.
const MAX_QUEUED_DELTAS: usize = 2;

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// The closed set of JSON operations this slice can build.
#[derive(Clone, Copy)]
enum JsonOperation {
    Bootstrap,
    Access,
    Consent,
    Revoke,
}

impl JsonOperation {
    /// The one fixed profile endpoint for this operation.
    const fn endpoint(self) -> FixedEndpoint {
        match self {
            Self::Bootstrap => FixedEndpoint::GatewayBootstrap,
            Self::Access => FixedEndpoint::GatewayAccess,
            Self::Consent => FixedEndpoint::GatewayConsent,
            Self::Revoke => FixedEndpoint::GatewayRevoke,
        }
    }

    /// The matching pure-codec endpoint for an exact refusal document.
    const fn gateway_endpoint(self) -> GatewayEndpoint {
        match self {
            Self::Bootstrap => GatewayEndpoint::Bootstrap,
            Self::Access => GatewayEndpoint::Access,
            Self::Consent => GatewayEndpoint::Consent,
            Self::Revoke => GatewayEndpoint::Revoke,
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free refusal for one gateway operation.
///
/// No variant, `Display`, or `Debug` renders a URL, method, header value,
/// bearer, body byte, account, generation, operation, policy version, status
/// text, peer address, or underlying transport cause. Wrapped wire and framing
/// errors are equally fixed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatewayClientError {
    /// The private fixed request could not be built from a reviewed constant.
    Profile(ProfileError),
    /// The same-origin issuer preflight or code exchange refused the profile.
    Issuer(IssuerTransportError),
    /// The absolute monotonic deadline had already elapsed.
    DeadlineExpired,
    /// The caller's one-way cancellation flag was observed set.
    Cancelled,
    /// The verified access token's signed expiry is no longer in the future.
    AccessExpired,
    /// The system clock could not supply a non-negative UTC epoch.
    ClockUnavailable,
    /// The verified bearer was empty, non-ASCII, whitespace, or too long.
    InvalidBearer,
    /// The request could not be sent for a reason other than timeout/connect.
    TransportFailed,
    /// Establishing the TCP/TLS connection failed.
    ConnectFailed,
    /// The client's own request deadline elapsed.
    RequestTimedOut,
    /// A response body chunk could not be read or decoded.
    UnreadableBody,
    /// The already-parsed response head failed the shared framing check.
    Response(GatewayResponseError),
    /// A body chunk would grow the document past its declared bound.
    BodyTooLarge,
    /// Clean end of body arrived before the exact declared length.
    BodyLengthMismatch,
    /// The bounded decimal `Content-Length` for an owned request body could
    /// not be rendered; unreachable for the reviewed bounds.
    InvalidRequestBody,
    /// The guarded provider body did not project to an accepted gateway chat
    /// body.
    ChatBody,
    /// A live streamed body or a committed replay suffix violated the exact
    /// SSE sequence, exceeded a bound, or ended before its expected records.
    InvalidStream,
    /// The route-specific pure JSON parser refused the exact body.
    Wire(GatewayWireError),
    /// A `404` or `405` surface classification; its body was not interpreted.
    SurfaceMismatch,
    /// An exact endpoint-scoped refusal document.
    Refused(GatewayRefusal),
    /// A self-revoke outcome after submission that is not a verified bound
    /// acknowledgement and not a definitive refusal. Never a revocation claim.
    Unconfirmed,
}

impl GatewayClientError {
    /// Stable, non-secret top-level code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Profile(_) => "gateway_profile",
            Self::Issuer(_) => "gateway_issuer",
            Self::DeadlineExpired => "gateway_deadline_expired",
            Self::Cancelled => "gateway_cancelled",
            Self::AccessExpired => "gateway_access_expired",
            Self::ClockUnavailable => "gateway_clock_unavailable",
            Self::InvalidBearer => "gateway_invalid_bearer",
            Self::TransportFailed => "gateway_transport_failed",
            Self::ConnectFailed => "gateway_connect_failed",
            Self::RequestTimedOut => "gateway_request_timed_out",
            Self::UnreadableBody => "gateway_unreadable_body",
            Self::Response(_) => "gateway_response",
            Self::BodyTooLarge => "gateway_body_too_large",
            Self::BodyLengthMismatch => "gateway_body_length_mismatch",
            Self::InvalidRequestBody => "gateway_invalid_request_body",
            Self::ChatBody => "gateway_chat_body",
            Self::InvalidStream => "gateway_invalid_stream",
            Self::Wire(_) => "gateway_wire",
            Self::SurfaceMismatch => "gateway_surface_mismatch",
            Self::Refused(_) => "gateway_refused",
            Self::Unconfirmed => "gateway_unconfirmed",
        }
    }

    /// The wrapped inner code, when this variant carries one.
    pub(crate) const fn nested_code(self) -> Option<&'static str> {
        match self {
            Self::Profile(error) => Some(error.code()),
            Self::Issuer(error) => Some(error.code()),
            Self::Response(error) => Some(error.code()),
            Self::Wire(error) => Some(error.code()),
            Self::Refused(refusal) => Some(refusal.code()),
            _ => None,
        }
    }
}

impl fmt::Display for GatewayClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for GatewayClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "GatewayClientError({})", self.code())
    }
}

impl std::error::Error for GatewayClientError {}

/// Map one opaque `reqwest` failure onto a fixed class.
fn map_request_error(error: &reqwest::Error) -> GatewayClientError {
    if error.is_timeout() {
        GatewayClientError::RequestTimedOut
    } else if error.is_connect() {
        GatewayClientError::ConnectFailed
    } else if error.is_body() || error.is_decode() {
        GatewayClientError::UnreadableBody
    } else {
        GatewayClientError::TransportFailed
    }
}

// ---------------------------------------------------------------------------
// Deadline and cancellation
// ---------------------------------------------------------------------------

/// The caller's absolute monotonic deadline plus one-way cancellation flag.
struct Guard<'a> {
    deadline: tokio::time::Instant,
    cancelled: &'a AtomicBool,
}

impl<'a> Guard<'a> {
    const fn new(deadline: tokio::time::Instant, cancelled: &'a AtomicBool) -> Self {
        Self {
            deadline,
            cancelled,
        }
    }

    /// Refuse before any request work if cancelled or already out of time.
    fn check(&self) -> Result<(), GatewayClientError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(GatewayClientError::Cancelled);
        }
        if tokio::time::Instant::now() >= self.deadline {
            return Err(GatewayClientError::DeadlineExpired);
        }
        Ok(())
    }

    /// Bound one send-and-read future by the absolute deadline.
    async fn bounded<F>(&self, future: F) -> Result<F::Output, GatewayClientError>
    where
        F: std::future::Future,
    {
        self.check()?;
        tokio::time::timeout_at(self.deadline, future)
            .await
            .map_err(|_| GatewayClientError::DeadlineExpired)
    }
}

/// Read the real UTC epoch once before the signed-expiry check.
fn epoch_seconds() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
}

/// Require the signed `exp` to be strictly in the future with no grace.
fn ensure_expiry(now: i64, expires_at: i64) -> Result<(), GatewayClientError> {
    if now < expires_at {
        Ok(())
    } else {
        Err(GatewayClientError::AccessExpired)
    }
}

/// Check the verified access-token expiry before an authorized call.
fn ensure_access_current(issuer: &VerifiedIssuerSession) -> Result<(), GatewayClientError> {
    let now = epoch_seconds().ok_or(GatewayClientError::ClockUnavailable)?;
    ensure_expiry(now, issuer.access_expires_at())
}

// ---------------------------------------------------------------------------
// Request construction
// ---------------------------------------------------------------------------

/// Accept exactly a nonempty, graphic-ASCII bearer of the frozen bound.
fn valid_bearer_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_BEARER_TOKEN_CHARS
        && token.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Build the exact sensitive `Bearer <token>` header value.
///
/// The scheme and token are written once into a preallocated owned scratch
/// string; the single unavoidable copy into `HeaderValue` is marked sensitive.
fn bearer_header(token: &str) -> Result<HeaderValue, GatewayClientError> {
    if !valid_bearer_token(token) {
        return Err(GatewayClientError::InvalidBearer);
    }
    let mut scratch = Zeroizing::new(String::with_capacity(BEARER_SCHEME.len() + token.len()));
    scratch.push_str(BEARER_SCHEME);
    scratch.push_str(token);
    let mut value =
        HeaderValue::from_str(&scratch).map_err(|_| GatewayClientError::InvalidBearer)?;
    value.set_sensitive(true);
    Ok(value)
}

/// Attach the one exact bearer header. No caller header is accepted.
fn apply_bearer(request: &mut reqwest::Request, token: &str) -> Result<(), GatewayClientError> {
    request
        .headers_mut()
        .insert(AUTHORIZATION, bearer_header(token)?);
    Ok(())
}

/// Attach one exact bounded JSON body plus its explicit decimal length.
fn attach_json_body(
    request: &mut reqwest::Request,
    body: Vec<u8>,
) -> Result<(), GatewayClientError> {
    attach_json_body_bytes(request, &body)
}

/// Attach one exact bounded JSON body from a borrowed slice.
fn attach_json_body_bytes(
    request: &mut reqwest::Request,
    body: &[u8],
) -> Result<(), GatewayClientError> {
    request
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(JSON_MEDIA_TYPE));
    let length = HeaderValue::from_str(&body.len().to_string())
        .map_err(|_| GatewayClientError::InvalidRequestBody)?;
    request.headers_mut().insert(CONTENT_LENGTH, length);
    *request.body_mut() = Some(reqwest::Body::from(body.to_vec()));
    Ok(())
}

/// Render exactly one `{"policy_version": …}` document.
#[derive(Serialize)]
struct ConsentRequest<'a> {
    policy_version: &'a str,
}

fn encode_consent_body(version: &PolicyVersion) -> Result<Vec<u8>, GatewayClientError> {
    let body = serde_json::to_vec(&ConsentRequest {
        policy_version: version.as_str(),
    })
    .map_err(|_| GatewayClientError::Wire(GatewayWireError::MalformedJson))?;
    if body.is_empty() || body.len() > MAX_WIRE_BYTES {
        return Err(GatewayClientError::Wire(GatewayWireError::InputTooLarge));
    }
    Ok(body)
}

/// Build the sole bootstrap request: explicit zero length and no document.
fn build_bootstrap_request(
    profile: &QualificationProfile,
    bearer: &str,
) -> Result<reqwest::Request, GatewayClientError> {
    let mut request = profile
        .build_request(JsonOperation::Bootstrap.endpoint())
        .map_err(GatewayClientError::Profile)?;
    apply_bearer(&mut request, bearer)?;
    request
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static(EMPTY_LENGTH));
    *request.body_mut() = Some(reqwest::Body::from(Vec::new()));
    Ok(request)
}

/// Build the sole access request: bearer only, no body or format.
fn build_access_request(
    profile: &QualificationProfile,
    bearer: &str,
) -> Result<reqwest::Request, GatewayClientError> {
    let mut request = profile
        .build_request(JsonOperation::Access.endpoint())
        .map_err(GatewayClientError::Profile)?;
    apply_bearer(&mut request, bearer)?;
    Ok(request)
}

/// Build the sole consent request for the caller-checked policy version.
fn build_consent_request(
    profile: &QualificationProfile,
    bearer: &str,
    version: &PolicyVersion,
) -> Result<reqwest::Request, GatewayClientError> {
    let body = encode_consent_body(version)?;
    let mut request = profile
        .build_request(JsonOperation::Consent.endpoint())
        .map_err(GatewayClientError::Profile)?;
    apply_bearer(&mut request, bearer)?;
    attach_json_body(&mut request, body)?;
    Ok(request)
}

/// Build the sole revoke request bound to the stored generation.
fn build_revoke_request(
    profile: &QualificationProfile,
    bearer: &str,
    operation: &RevocationOperation,
    generation: &GatewayGeneration,
) -> Result<reqwest::Request, GatewayClientError> {
    let body = gateway_wire::encode_revoke_request(operation, generation)
        .map_err(GatewayClientError::Wire)?;
    let mut request = profile
        .build_request(JsonOperation::Revoke.endpoint())
        .map_err(GatewayClientError::Profile)?;
    apply_bearer(&mut request, bearer)?;
    attach_json_body(&mut request, body)?;
    Ok(request)
}

/// A caller-minted inference request identifier.
///
/// Exactly canonical lowercase RFC 4122 UUIDv4 and a distinct type from
/// [`GatewayGeneration`] and [`RevocationOperation`], so one role can never be
/// substituted for another. Validation reuses the reviewed canonical-UUIDv4
/// predicate through [`GatewayGeneration::parse`] rather than duplicating it;
/// this module does not edit or widen `gateway_wire`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct InferenceRequestId(String);

impl InferenceRequestId {
    /// Validate one canonical lowercase RFC 4122 UUIDv4 request identifier.
    pub(crate) fn parse(raw: &str) -> Result<Self, GatewayClientError> {
        GatewayGeneration::parse(raw)
            .map(|_generation| Self(raw.to_owned()))
            .map_err(GatewayClientError::Wire)
    }

    /// The exact accepted spelling.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for InferenceRequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("InferenceRequestId(..)")
    }
}

/// The exact gateway inference body projected from one guarded provider request.
///
/// Fields are private and there is no other constructor: the only way to build
/// one is [`GatewayChatBody::from_provider_request`], which delegates to
/// [`sidecar_wire::project_chat_body`]. No arbitrary bytes, header, credential,
/// model, metadata, or caller selector enters here.
pub(crate) struct GatewayChatBody {
    bytes: Zeroizing<Vec<u8>>,
}

impl GatewayChatBody {
    /// Project one guarded Local provider request body.
    ///
    /// Any malformed, unsupported, or oversized provider request is the fixed
    /// [`GatewayClientError::ChatBody`] refusal; provider content is never
    /// echoed.
    pub(crate) fn from_provider_request(raw: &[u8]) -> Result<Self, GatewayClientError> {
        let bytes =
            sidecar_wire::project_chat_body(raw).map_err(|_error| GatewayClientError::ChatBody)?;
        Ok(Self {
            bytes: Zeroizing::new(bytes),
        })
    }

    /// The exact compact JSON document the gateway will parse.
    fn as_bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// Attach the one typed `Idempotency-Key` header. No caller header is accepted.
fn apply_idempotency_key(
    request: &mut reqwest::Request,
    request_id: &InferenceRequestId,
) -> Result<(), GatewayClientError> {
    let value = HeaderValue::from_str(request_id.as_str())
        .map_err(|_| GatewayClientError::InvalidRequestBody)?;
    request
        .headers_mut()
        .insert(HeaderName::from_static(IDEMPOTENCY_HEADER), value);
    Ok(())
}

/// Build the sole inference request: fixed `GatewayInference` POST, the same
/// native bearer, one typed idempotency key, and the projected chat body.
fn build_inference_request(
    profile: &QualificationProfile,
    bearer: &str,
    request_id: &InferenceRequestId,
    body: &GatewayChatBody,
) -> Result<reqwest::Request, GatewayClientError> {
    let mut request = profile
        .build_request(FixedEndpoint::GatewayInference)
        .map_err(GatewayClientError::Profile)?;
    apply_bearer(&mut request, bearer)?;
    apply_idempotency_key(&mut request, request_id)?;
    attach_json_body_bytes(&mut request, body.as_bytes())?;
    Ok(request)
}

/// The one exact route digit for a closed replay cursor.
///
/// The match is exhaustive over [`ReplayCursor`], so no caller string or wider
/// range can enter the replay query.
const fn replay_cursor_digit(cursor: ReplayCursor) -> &'static str {
    match cursor {
        ReplayCursor::Zero => "0",
        ReplayCursor::One => "1",
        ReplayCursor::Two => "2",
        ReplayCursor::Three => "3",
    }
}

/// Build the sole committed replay request.
///
/// This is the one reviewed, closed parameterization of the profile's static
/// endpoint table: the origin is the pinned [`GATEWAY_ORIGIN`] constant, the
/// path is the one reviewed replay route, the UUID segment is an already
/// validated [`InferenceRequestId`], and the only query is `after=<0..3>` from
/// [`replay_cursor_digit`]. It is not a reusable caller-URL helper: nothing
/// accepts a caller URL, method, path segment, query name, or header, and all
/// other requests remain fixed [`FixedEndpoint`] constructions. The request is
/// an authenticated `GET` with no body, no `Content-Type`, no
/// `Content-Length`, and no idempotency key.
///
/// The request is built with [`reqwest::Request::new`] rather than the
/// profile's private client builder, so request assembly never touches the
/// pinned client. In the locked `reqwest` 0.12.28, `Client::request(..)
/// .build()` returns exactly `Request::new(method, url)` for a URL without
/// userinfo (the builder's only construction side effect is basic-auth
/// extraction from the URL), and `Client::execute` applies client defaults at
/// send time. This request is therefore identical in method, URL, headers, and
/// body to the fixed builder path.
fn build_replay_request(
    bearer: &str,
    request_id: &InferenceRequestId,
    cursor: ReplayCursor,
) -> Result<reqwest::Request, GatewayClientError> {
    let url = format!(
        "{GATEWAY_ORIGIN}/desktop/v1/inference/chat/{}/events?after={}",
        request_id.as_str(),
        replay_cursor_digit(cursor),
    );
    let url = reqwest::Url::parse(&url)
        .map_err(|_| GatewayClientError::Profile(ProfileError::InvalidEndpoint))?;
    let mut request = reqwest::Request::new(reqwest::Method::GET, url);
    apply_bearer(&mut request, bearer)?;
    Ok(request)
}

// ---------------------------------------------------------------------------
// Response framing and bounded body
// ---------------------------------------------------------------------------

/// Run the shared post-Hyper JSON framing check for one response head.
fn check_phase(
    version: reqwest::Version,
    status: StatusCode,
    headers: &HeaderMap,
) -> Result<CheckedGatewayResponse, GatewayClientError> {
    check_gateway_response(version, status, headers, GatewayResponseKind::Json)
        .map_err(GatewayClientError::Response)
}

/// One bounded JSON body accumulated against its declared length.
struct DeclaredJsonBody {
    declared: usize,
    bytes: Zeroizing<Vec<u8>>,
}

impl DeclaredJsonBody {
    fn new(declared: u64) -> Result<Self, GatewayClientError> {
        let declared = usize::try_from(declared)
            .map_err(|_| GatewayClientError::Response(GatewayResponseError::ResponseTooLarge))?;
        if declared == 0 {
            return Err(GatewayClientError::Response(
                GatewayResponseError::EmptyJsonBody,
            ));
        }
        if declared > MAX_WIRE_BYTES {
            return Err(GatewayClientError::Response(
                GatewayResponseError::ResponseTooLarge,
            ));
        }
        Ok(Self {
            declared,
            bytes: Zeroizing::new(Vec::with_capacity(declared)),
        })
    }

    fn push(&mut self, chunk: &[u8]) -> Result<(), GatewayClientError> {
        let total = self
            .bytes
            .len()
            .checked_add(chunk.len())
            .ok_or(GatewayClientError::BodyTooLarge)?;
        if total > self.declared {
            return Err(GatewayClientError::BodyTooLarge);
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }

    fn finish(self) -> Result<Zeroizing<Vec<u8>>, GatewayClientError> {
        if self.bytes.len() != self.declared {
            return Err(GatewayClientError::BodyLengthMismatch);
        }
        Ok(self.bytes)
    }
}

/// Read one response body to a clean end under its exact declared length.
async fn read_json_body(
    mut response: reqwest::Response,
    declared: u64,
) -> Result<Zeroizing<Vec<u8>>, GatewayClientError> {
    let mut body = DeclaredJsonBody::new(declared)?;
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|_| GatewayClientError::UnreadableBody)?;
        let Some(chunk) = chunk else {
            break;
        };
        body.push(chunk.as_ref())?;
    }
    body.finish()
}

/// One checked JSON exchange after the exact body has been read.
struct JsonExchange {
    status: StatusCode,
    body: Zeroizing<Vec<u8>>,
}

/// Send one already-shaped request exactly once and read its checked body.
async fn run_json(
    profile: &QualificationProfile,
    request: reqwest::Request,
) -> Result<JsonExchange, GatewayClientError> {
    let response = profile
        .client
        .execute(request)
        .await
        .map_err(|error| map_request_error(&error))?;
    let status = response.status();
    let phase = check_phase(response.version(), status, response.headers())?;
    let declared = match phase {
        CheckedGatewayResponse::JsonSuccess { length } => length,
        CheckedGatewayResponse::JsonRefusal { length, .. } => length,
        CheckedGatewayResponse::StreamChunked { .. } => {
            return Err(GatewayClientError::Response(
                GatewayResponseError::UnexpectedStatus,
            ));
        }
    };
    let body = read_json_body(response, declared).await?;
    Ok(JsonExchange { status, body })
}

/// Send one already-shaped inference request exactly once.
async fn execute_inference(
    profile: &QualificationProfile,
    request: reqwest::Request,
) -> Result<reqwest::Response, GatewayClientError> {
    profile
        .client
        .execute(request)
        .await
        .map_err(|error| map_request_error(&error))
}

/// Parse one inference refusal, never interpreting a `404`/`405` body.
fn parse_inference_refusal(
    status: StatusCode,
    body: &[u8],
) -> Result<GatewayRefusal, GatewayClientError> {
    if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED {
        return Err(GatewayClientError::SurfaceMismatch);
    }
    gateway_wire::parse_refusal(GatewayEndpoint::Inference, status.as_u16(), body)
        .map_err(GatewayClientError::Wire)
}

/// Parse one replay refusal, never interpreting a `404`/`405` body.
///
/// The pure codec scopes the accepted document to [`GatewayEndpoint::Replay`],
/// so a `409 request_conflict` is the bare conflict and an inference duplicate
/// `status` member is refused rather than converted into a duplicate state.
fn parse_replay_refusal(
    status: StatusCode,
    body: &[u8],
) -> Result<GatewayRefusal, GatewayClientError> {
    if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED {
        return Err(GatewayClientError::SurfaceMismatch);
    }
    gateway_wire::parse_refusal(GatewayEndpoint::Replay, status.as_u16(), body)
        .map_err(GatewayClientError::Wire)
}

// ---------------------------------------------------------------------------
// Route-specific outcomes
// ---------------------------------------------------------------------------

/// Parse one endpoint-scoped refusal, never interpreting a `404`/`405` body.
fn parse_refusal_for(
    operation: JsonOperation,
    status: StatusCode,
    body: &[u8],
) -> Result<GatewayRefusal, GatewayClientError> {
    if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED {
        return Err(GatewayClientError::SurfaceMismatch);
    }
    gateway_wire::parse_refusal(operation.gateway_endpoint(), status.as_u16(), body)
        .map_err(GatewayClientError::Wire)
}

/// The only revoke refusals that are definitive and not a revocation claim.
fn classify_revoke_refusal(refusal: GatewayRefusal) -> Result<GatewayRefusal, GatewayClientError> {
    match refusal {
        GatewayRefusal::InvalidRequest
        | GatewayRefusal::InvalidToken
        | GatewayRefusal::RevocationDenied => Ok(refusal),
        _ => Err(GatewayClientError::Unconfirmed),
    }
}

/// Parse a checked revoke exchange into an exact ACK or a fixed outcome.
fn parse_revoke_exchange(
    exchange: &JsonExchange,
    operation: &RevocationOperation,
    generation: &GatewayGeneration,
) -> Result<GatewayRevoke, GatewayClientError> {
    if exchange.status == StatusCode::OK {
        return gateway_wire::parse_revoke(&exchange.body, operation, generation)
            .map_err(|_| GatewayClientError::Unconfirmed);
    }
    if exchange.status == StatusCode::NOT_FOUND || exchange.status == StatusCode::METHOD_NOT_ALLOWED
    {
        return Err(GatewayClientError::Unconfirmed);
    }
    let refusal = gateway_wire::parse_refusal(
        GatewayEndpoint::Revoke,
        exchange.status.as_u16(),
        &exchange.body,
    )
    .map_err(|_| GatewayClientError::Unconfirmed)?;
    classify_revoke_refusal(refusal)?;
    Err(GatewayClientError::Refused(refusal))
}

// ---------------------------------------------------------------------------
// Route-specific exchanges
// ---------------------------------------------------------------------------
//
// Each helper below owns exactly one fixed route's mechanics: the reviewed
// request builder, one bounded send-and-read, route-specific framing and parse,
// and the post-parse outer-contract checks. A helper accepts only one
// already-validated bearer string for its own typed operation; no caller
// method, URL, header, query, or `Client` enters. The public `bootstrap` and
// `GatewaySession` wrappers remain the sole place for prechecks, signed
// expiry, and ownership, so a separately pinned inert fixture caller can reuse
// these mechanics without ever constructing `VerifiedIssuerSession` or
// `GatewaySession`.

/// Execute the fixed bootstrap exchange and return the exact typed binding.
async fn bootstrap_binding(
    profile: &QualificationProfile,
    bearer: &str,
    guard: &Guard<'_>,
) -> Result<GatewayBootstrap, GatewayClientError> {
    let request = build_bootstrap_request(profile, bearer)?;
    let exchange = guard.bounded(run_json(profile, request)).await??;
    guard.check()?;
    let binding = match exchange.status {
        StatusCode::OK => {
            gateway_wire::parse_bootstrap(&exchange.body).map_err(GatewayClientError::Wire)?
        }
        status => {
            let refusal = parse_refusal_for(JsonOperation::Bootstrap, status, &exchange.body)?;
            return Err(GatewayClientError::Refused(refusal));
        }
    };
    // The synchronous parse is followed by one more outer-contract check, so a
    // deadline/cancellation observed after parsing never publishes a binding.
    guard.check()?;
    Ok(binding)
}

/// Read the fixed typed access document for one bearer.
async fn read_access_status(
    profile: &QualificationProfile,
    bearer: &str,
    guard: &Guard<'_>,
) -> Result<GatewayAccess, GatewayClientError> {
    let request = build_access_request(profile, bearer)?;
    let exchange = guard.bounded(run_json(profile, request)).await??;
    guard.check()?;
    let access = match exchange.status {
        StatusCode::OK => {
            gateway_wire::parse_access(&exchange.body).map_err(GatewayClientError::Wire)?
        }
        status => {
            return Err(GatewayClientError::Refused(parse_refusal_for(
                JsonOperation::Access,
                status,
                &exchange.body,
            )?));
        }
    };
    // Recheck the outer contract after the synchronous parse so a result
    // observed past the deadline or after cancellation is never published.
    guard.check()?;
    Ok(access)
}

/// Record the caller's already-checked text consent for one bearer.
async fn record_text_consent(
    profile: &QualificationProfile,
    bearer: &str,
    policy_version: &PolicyVersion,
    guard: &Guard<'_>,
) -> Result<GatewayConsent, GatewayClientError> {
    let request = build_consent_request(profile, bearer, policy_version)?;
    let exchange = guard.bounded(run_json(profile, request)).await??;
    guard.check()?;
    let consent = match exchange.status {
        StatusCode::OK => gateway_wire::parse_consent(&exchange.body, policy_version)
            .map_err(GatewayClientError::Wire)?,
        status => {
            return Err(GatewayClientError::Refused(parse_refusal_for(
                JsonOperation::Consent,
                status,
                &exchange.body,
            )?));
        }
    };
    // The synchronous parse is followed by one more outer-contract check.
    guard.check()?;
    Ok(consent)
}

/// Start one fixed live inference stream for one bearer.
///
/// The returned stream borrows the caller's profile and cancellation flag for
/// its whole lifetime; the public [`GatewaySession::start_chat`] wrapper
/// supplies both from its own `&self` borrow, so the stream stays bounded by
/// the session borrow without this helper naming a session type.
async fn open_chat_stream<'a>(
    profile: &'a QualificationProfile,
    bearer: &str,
    request_id: &InferenceRequestId,
    body: GatewayChatBody,
    guard: &Guard<'a>,
) -> Result<GatewayChatStream<'a>, GatewayClientError> {
    let request = build_inference_request(profile, bearer, request_id, &body)?;
    let response = guard.bounded(execute_inference(profile, request)).await??;
    guard.check()?;

    let status = response.status();
    if status == StatusCode::OK {
        let phase = check_gateway_response(
            response.version(),
            status,
            response.headers(),
            GatewayResponseKind::Stream,
        )
        .map_err(GatewayClientError::Response)?;
        let limit = match phase {
            CheckedGatewayResponse::StreamChunked { limit } => limit,
            _ => {
                return Err(GatewayClientError::Response(
                    GatewayResponseError::UnexpectedStatus,
                ));
            }
        };
        guard.check()?;
        return Ok(GatewayChatStream {
            source: ChatSource::Http(response),
            decoder: SseDecoder::new(),
            deltas: VecDeque::new(),
            deadline: guard.deadline,
            cancelled: guard.cancelled,
            limit,
            received: 0,
            state: StreamState::Open,
            _session: PhantomData,
        });
    }

    // `404`/`405` are surface-invalid classifications. Their body is never
    // interpreted, so a well-formed refusal document cannot become success.
    if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED {
        return Err(GatewayClientError::SurfaceMismatch);
    }
    let phase = check_gateway_response(
        response.version(),
        status,
        response.headers(),
        GatewayResponseKind::Json,
    )
    .map_err(GatewayClientError::Response)?;
    let declared = match phase {
        CheckedGatewayResponse::JsonRefusal { length, .. } => length,
        _ => {
            return Err(GatewayClientError::Response(
                GatewayResponseError::UnexpectedStatus,
            ));
        }
    };
    let body = guard.bounded(read_json_body(response, declared)).await??;
    guard.check()?;
    Err(GatewayClientError::Refused(parse_inference_refusal(
        status, &body,
    )?))
}

/// Read one fixed committed replay suffix for one bearer.
async fn read_replay_suffix(
    profile: &QualificationProfile,
    bearer: &str,
    request_id: &InferenceRequestId,
    cursor: ReplayCursor,
    guard: &Guard<'_>,
) -> Result<ReplaySuffix, GatewayClientError> {
    let deadline = guard.deadline;
    let cancelled = guard.cancelled;
    let request = build_replay_request(bearer, request_id, cursor)?;
    let response =
        await_cancellable(execute_inference(profile, request), deadline, cancelled).await?;
    guard.check()?;

    let status = response.status();
    if status == StatusCode::OK {
        let phase = check_gateway_response(
            response.version(),
            status,
            response.headers(),
            GatewayResponseKind::Stream,
        )
        .map_err(GatewayClientError::Response)?;
        let limit = match phase {
            CheckedGatewayResponse::StreamChunked { limit } => limit,
            _ => {
                return Err(GatewayClientError::Response(
                    GatewayResponseError::UnexpectedStatus,
                ));
            }
        };
        guard.check()?;
        let suffix = read_replay_body(
            ChatSource::Http(response),
            cursor,
            limit,
            deadline,
            cancelled,
        )
        .await?;
        // Never publish a suffix observed after cancellation or the one
        // absolute deadline.
        guard.check()?;
        return Ok(suffix);
    }

    // `404`/`405` are surface-invalid classifications. Their body is never
    // interpreted, so a well-formed refusal document cannot become success.
    if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED {
        return Err(GatewayClientError::SurfaceMismatch);
    }
    let phase = check_gateway_response(
        response.version(),
        status,
        response.headers(),
        GatewayResponseKind::Json,
    )
    .map_err(GatewayClientError::Response)?;
    let declared = match phase {
        CheckedGatewayResponse::JsonRefusal { length, .. } => length,
        _ => {
            return Err(GatewayClientError::Response(
                GatewayResponseError::UnexpectedStatus,
            ));
        }
    };
    let body = await_cancellable(read_json_body(response, declared), deadline, cancelled).await?;
    guard.check()?;
    let refusal = parse_replay_refusal(status, &body)?;
    // The synchronous refusal parse is followed by one more outer-contract
    // check so a refusal observed past the deadline or after cancellation is
    // never published.
    guard.check()?;
    Err(GatewayClientError::Refused(refusal))
}

/// Send exactly one fixed self-revocation bound to the stored generation.
///
/// A pre-submit build failure keeps its fixed error; every post-submit
/// ambiguity is [`GatewayClientError::Unconfirmed`] and is never retried.
async fn submit_revocation(
    profile: &QualificationProfile,
    bearer: &str,
    operation: &RevocationOperation,
    generation: &GatewayGeneration,
    guard: &Guard<'_>,
) -> Result<GatewayRevoke, GatewayClientError> {
    let request = build_revoke_request(profile, bearer, operation, generation)?;
    let exchange = match guard.bounded(run_json(profile, request)).await {
        Ok(Ok(exchange)) => exchange,
        Ok(Err(_)) | Err(_) => return Err(GatewayClientError::Unconfirmed),
    };
    match parse_revoke_exchange(&exchange, operation, generation) {
        Ok(acknowledgement) => {
            if guard.check().is_err() {
                return Err(GatewayClientError::Unconfirmed);
            }
            Ok(acknowledgement)
        }
        Err(error) => Err(error),
    }
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// One authenticated, bootstrapped gateway session.
///
/// The verified issuer, the typed binding, and the immutable shared profile are
/// private. The value is not `Clone`, `Debug`, or `Serialize`, and there is no
/// bearer getter. Consuming [`GatewaySession::revoke`] drops the session and
/// its zeroizing bearer on every outcome.
pub(crate) struct GatewaySession {
    profile: Arc<QualificationProfile>,
    issuer: VerifiedIssuerSession,
    account_id: AccountId,
    generation: GatewayGeneration,
}

impl GatewaySession {
    /// The exact bootstrap account identifier.
    pub(crate) fn account_id(&self) -> &AccountId {
        &self.account_id
    }

    /// The exact bootstrap generation.
    pub(crate) fn generation(&self) -> &GatewayGeneration {
        &self.generation
    }

    /// Read the exact typed access status for the established session.
    pub(crate) async fn access(
        &self,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<GatewayAccess, GatewayClientError> {
        let guard = Guard::new(deadline, cancelled);
        guard.check()?;
        ensure_access_current(&self.issuer)?;
        read_access_status(self.profile.as_ref(), self.issuer.access_token(), &guard).await
    }

    /// Accept exactly the caller's already-checked text policy version.
    ///
    /// This never reads access, derives the current version, auto-consents, or
    /// grants eligibility; it only records the explicit acknowledgement.
    pub(crate) async fn accept_text_consent(
        &self,
        policy_version: &PolicyVersion,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<GatewayConsent, GatewayClientError> {
        let guard = Guard::new(deadline, cancelled);
        guard.check()?;
        ensure_access_current(&self.issuer)?;
        record_text_consent(
            self.profile.as_ref(),
            self.issuer.access_token(),
            policy_version,
            &guard,
        )
        .await
    }

    /// Start exactly one live inference stream over the same native bearer.
    ///
    /// The returned stream borrows this session for its whole lifetime, so a
    /// consuming [`GatewaySession::revoke`] cannot run while a response is
    /// still retained. The request is the fixed `GatewayInference` POST with
    /// one typed [`InferenceRequestId`] and a [`GatewayChatBody`] that can only
    /// come from [`sidecar_wire::project_chat_body`].
    ///
    /// A `200` must pass the stream framing check before any body byte is
    /// read. Every reviewed JSON refusal is framed and parsed exactly; `404`
    /// and `405` are surface classifications whose body is never interpreted.
    /// Any ambiguity is a fixed error and is never retried.
    pub(crate) async fn start_chat<'session>(
        &'session self,
        request_id: &InferenceRequestId,
        body: GatewayChatBody,
        deadline: tokio::time::Instant,
        cancelled: &'session AtomicBool,
    ) -> Result<GatewayChatStream<'session>, GatewayClientError> {
        let guard = Guard::new(deadline, cancelled);
        guard.check()?;
        ensure_access_current(&self.issuer)?;
        open_chat_stream(
            self.profile.as_ref(),
            self.issuer.access_token(),
            request_id,
            body,
            &guard,
        )
        .await
    }

    /// Read exactly one committed replay suffix for the same native bearer.
    ///
    /// The request is the fixed authenticated `GET
    /// /desktop/v1/inference/chat/{request_id}/events?after=<cursor>` built only
    /// from a typed [`InferenceRequestId`] and a closed [`ReplayCursor`]. A
    /// `200` must pass the chunked `text/event-stream` framing check; its
    /// bounded body is accumulated under one absolute deadline and the caller's
    /// cancellation flag, then parsed only after a clean decoded end of body
    /// into an opaque [`ReplaySuffix`]. This never mints a [`CompletedStream`],
    /// never re-dispatches, and never retries. `404`/`405` are surface
    /// classifications whose body is not interpreted; every other non-`200`
    /// status is an endpoint-scoped replay refusal parsed from its bounded JSON
    /// body.
    pub(crate) async fn replay(
        &self,
        request_id: &InferenceRequestId,
        cursor: ReplayCursor,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<ReplaySuffix, GatewayClientError> {
        let guard = Guard::new(deadline, cancelled);
        guard.check()?;
        ensure_access_current(&self.issuer)?;
        read_replay_suffix(
            self.profile.as_ref(),
            self.issuer.access_token(),
            request_id,
            cursor,
            &guard,
        )
        .await
    }

    /// Consume the session and attempt exactly one self-revocation.
    ///
    /// The body binds `operation` to the stored generation, never to a caller
    /// generation. Only the exact acknowledgement is `Ok`; a definitive
    /// `400`/`401`/`409` refusal is [`GatewayClientError::Refused`]; every
    /// other post-submit ambiguity is [`GatewayClientError::Unconfirmed`] and
    /// is never retried.
    pub(crate) async fn revoke(
        self,
        operation: RevocationOperation,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<GatewayRevoke, GatewayClientError> {
        let guard = Guard::new(deadline, cancelled);
        guard.check()?;
        ensure_access_current(&self.issuer)?;
        // Consuming `self` here drops the session and its zeroizing bearer on
        // every return path, including every `Unconfirmed` outcome.
        submit_revocation(
            self.profile.as_ref(),
            self.issuer.access_token(),
            &operation,
            &self.generation,
            &guard,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// Live inference stream
// ---------------------------------------------------------------------------

/// The owned response body source for one inference stream.
enum ChatSource {
    /// A live Hyper-decoded response body.
    Http(reqwest::Response),
    /// Scripted chunks for the offline state/transport seam.
    #[cfg(test)]
    Scripted(VecDeque<ScriptedStep>),
}

/// One scripted transport step for the offline stream seam.
#[cfg(test)]
enum ScriptedStep {
    /// Deliver this body fragment.
    Chunk(Vec<u8>),
    /// Deliver an empty fragment, which is not end of body.
    Empty,
    /// Deliver a clean decoded end of body.
    Eof,
    /// Deliver a body read error.
    Error,
    /// Never resolve, to model a stalled body read.
    Pending,
}

impl ChatSource {
    /// Read the next decoded body fragment, a clean end of body, or an error.
    ///
    /// `remaining` is the caller's live remaining aggregate room (`limit -
    /// received`), never a fresh per-read cap. A chunk whose length exceeds it
    /// is refused before the application copy, so an oversized `reqwest`
    /// `Bytes` buffer is never materialized as a `Vec`. Empty fragments are
    /// accepted even at zero remaining room and are not an end of body.
    async fn read_chunk(&mut self, remaining: u64) -> Result<Option<Vec<u8>>, GatewayClientError> {
        match self {
            Self::Http(response) => match response.chunk().await {
                Ok(Some(bytes)) => {
                    accept_chunk(bytes.len(), remaining, || bytes.to_vec()).map(Some)
                }
                Ok(None) => Ok(None),
                Err(_error) => Err(GatewayClientError::UnreadableBody),
            },
            #[cfg(test)]
            Self::Scripted(steps) => match steps.pop_front() {
                Some(ScriptedStep::Chunk(bytes)) => {
                    accept_chunk(bytes.len(), remaining, || bytes).map(Some)
                }
                Some(ScriptedStep::Empty) => accept_chunk(0, remaining, Vec::new).map(Some),
                Some(ScriptedStep::Eof) | None => Ok(None),
                Some(ScriptedStep::Error) => Err(GatewayClientError::UnreadableBody),
                Some(ScriptedStep::Pending) => {
                    std::future::pending::<Result<Option<Vec<u8>>, GatewayClientError>>().await
                }
            },
        }
    }
}

/// Admit one decoded chunk only within the caller's remaining room.
///
/// The length check runs before `copy`, so the sole application copy of a
/// live `reqwest` `Bytes` fragment is skipped entirely for a chunk that would
/// cross the aggregate ceiling. An exact fill and a zero-length fragment at
/// exhausted room are accepted; one byte over `remaining` is refused.
fn accept_chunk<T>(
    length: usize,
    remaining: u64,
    copy: impl FnOnce() -> T,
) -> Result<T, GatewayClientError> {
    match u64::try_from(length) {
        Ok(length) if length <= remaining => Ok(copy()),
        _ => Err(GatewayClientError::BodyTooLarge),
    }
}

/// Sticky end/error disposition for one stream.
enum StreamState {
    /// More provisional deltas or the one completion proof may still publish.
    Open,
    /// The exact completion proof was already published.
    Completed,
    /// A fixed refusal was published and can never be replaced.
    Failed(GatewayClientError),
}

/// One observable event from an inference stream.
///
/// No `Debug` implementation exists, so prompt text cannot be rendered through
/// it.
pub(crate) enum ChatStreamItem {
    /// One validated provisional text delta, in wire order.
    Delta(String),
    /// The exact terminal and `[DONE]` records plus a clean decoded end of
    /// body were proven.
    Completed(CompletedStream),
}

/// A borrowed progressive inference response stream.
///
/// The value owns the response and its decoder but borrows the session for its
/// whole lifetime, so the session cannot be consumed by [`GatewaySession::revoke`]
/// while a response is retained. Dropping it drops the owned response and
/// never retries. It deliberately implements neither `Debug`, `Clone`, nor
/// `Serialize`.
pub(crate) struct GatewayChatStream<'session> {
    source: ChatSource,
    decoder: SseDecoder,
    /// At most [`MAX_QUEUED_DELTAS`] validated provisional deltas.
    deltas: VecDeque<String>,
    deadline: tokio::time::Instant,
    cancelled: &'session AtomicBool,
    /// The exact stream byte ceiling reported by the framing check.
    limit: u64,
    received: u64,
    state: StreamState,
    _session: PhantomData<&'session GatewaySession>,
}

impl GatewayChatStream<'_> {
    /// Return the next validated provisional delta or the one-shot completion
    /// proof.
    ///
    /// An empty chunk and a chunk that completes no record are not end of body;
    /// only a clean decoded end of body can mint [`sse::CompletedStream`], and
    /// only after the exact terminal and `[DONE]` records. Completion is
    /// published exactly once. Every cancellation, deadline, or body/stream
    /// failure is sticky and no completion is ever published after it.
    pub(crate) async fn next(&mut self) -> Result<Option<ChatStreamItem>, GatewayClientError> {
        loop {
            match self.state {
                StreamState::Failed(error) => return Err(error),
                StreamState::Completed => return Ok(None),
                StreamState::Open => {}
            }
            if let Some(delta) = self.deltas.pop_front() {
                self.check_live()?;
                return Ok(Some(ChatStreamItem::Delta(delta)));
            }
            self.check_live()?;

            let deadline = self.deadline;
            let cancelled = self.cancelled;
            let remaining = self.limit - self.received;
            let outcome = {
                let read = self.source.read_chunk(remaining);
                tokio::pin!(read);
                tokio::select! {
                    biased;
                    error = poll_cancel(deadline, cancelled) => Err(error),
                    chunk = &mut read => Ok(chunk),
                }
            };

            match outcome {
                Err(error) => return Err(self.fail(error)),
                Ok(Err(error)) => return Err(self.fail(error)),
                Ok(Ok(Some(bytes))) => {
                    if bytes.is_empty() {
                        // An empty fragment is not a decoded end of body.
                        continue;
                    }
                    // `read_chunk` already refused any chunk over the remaining
                    // room before copying it; this keeps the aggregate
                    // accounting checked and exact.
                    let total = match self.received.checked_add(bytes.len() as u64) {
                        Some(total) if total <= self.limit => total,
                        _ => return Err(self.fail(GatewayClientError::BodyTooLarge)),
                    };
                    self.received = total;
                    match self.decoder.feed(&bytes) {
                        Ok(texts) => {
                            for text in texts {
                                self.deltas.push_back(text);
                            }
                        }
                        Err(_error) => {
                            return Err(self.fail(GatewayClientError::InvalidStream));
                        }
                    }
                    if self.deltas.len() > MAX_QUEUED_DELTAS {
                        return Err(self.fail(GatewayClientError::InvalidStream));
                    }
                    // A chunk that completed no record is not end of body; the
                    // loop re-checks the queue and reads again.
                }
                Ok(Ok(None)) => {
                    // A clean Hyper-decoded end of body is the only point where
                    // completion can be minted, and only if the exact sequence
                    // is complete with no trailing byte and no pending line.
                    self.check_live()?;
                    let decoder = std::mem::take(&mut self.decoder);
                    match decoder.finish_at_eof() {
                        Ok(proof) => {
                            self.check_live()?;
                            self.state = StreamState::Completed;
                            return Ok(Some(ChatStreamItem::Completed(proof)));
                        }
                        Err(_error) => {
                            return Err(self.fail(GatewayClientError::InvalidStream));
                        }
                    }
                }
            }
        }
    }

    /// Refuse before publication if the flag or deadline is already set.
    fn check_live(&mut self) -> Result<(), GatewayClientError> {
        match Guard::new(self.deadline, self.cancelled).check() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.state = StreamState::Failed(error);
                Err(error)
            }
        }
    }

    /// Move to the sticky failed state and report the fixed refusal.
    fn fail(&mut self, error: GatewayClientError) -> GatewayClientError {
        self.state = StreamState::Failed(error);
        error
    }
}

/// Wait until the caller's cancellation flag is set or the absolute deadline
/// elapses, re-observing both at a small fixed interval.
///
/// This is the bounded prompt-cancellation companion for one stalled async body
/// read. It owns no task and is dropped with the `select!` branch.
async fn poll_cancel(deadline: tokio::time::Instant, cancelled: &AtomicBool) -> GatewayClientError {
    let guard = Guard::new(deadline, cancelled);
    loop {
        if let Err(error) = guard.check() {
            return error;
        }
        tokio::time::sleep(CANCELLATION_POLL_INTERVAL).await;
    }
}

/// Poll cancellation and the absolute deadline around one send or JSON read.
///
/// This is the non-spawning companion for an awaited request or refusal-body
/// read that has no per-chunk loop. The caller supplies the same single
/// monotonic deadline used for every other replay phase.
async fn await_cancellable<F, T>(
    future: F,
    deadline: tokio::time::Instant,
    cancelled: &AtomicBool,
) -> Result<T, GatewayClientError>
where
    F: std::future::Future<Output = Result<T, GatewayClientError>>,
{
    tokio::select! {
        biased;
        error = poll_cancel(deadline, cancelled) => Err(error),
        result = future => result,
    }
}

// ---------------------------------------------------------------------------
// Committed replay body
// ---------------------------------------------------------------------------

/// Bounded accumulation of one committed replay body.
///
/// The accumulator grows only as chunks arrive; it never preallocates the
/// stream ceiling. A chunk that would cross the framing check's limit is
/// refused before any byte is retained, and an empty chunk contributes
/// nothing. The accumulated bytes are parsed only by [`Self::finish`], which a
/// caller reaches exclusively after a clean decoded end of body.
struct ReplayBody {
    limit: u64,
    received: u64,
    bytes: Vec<u8>,
}

impl ReplayBody {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            received: 0,
            bytes: Vec::new(),
        }
    }

    /// The exact aggregate room left before the framing ceiling.
    fn remaining(&self) -> u64 {
        self.limit - self.received
    }

    fn push(&mut self, mut chunk: Vec<u8>) -> Result<(), GatewayClientError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let length = u64::try_from(chunk.len()).map_err(|_| GatewayClientError::BodyTooLarge)?;
        let total = self
            .received
            .checked_add(length)
            .filter(|total| *total <= self.limit)
            .ok_or(GatewayClientError::BodyTooLarge)?;
        self.received = total;
        self.bytes.append(&mut chunk);
        Ok(())
    }

    fn finish(self, cursor: ReplayCursor) -> Result<ReplaySuffix, GatewayClientError> {
        parse_finalized_replay(cursor, &self.bytes).map_err(|_| GatewayClientError::InvalidStream)
    }
}

/// Read one replay body to a clean decoded end and parse the exact suffix.
///
/// Each read is raced against the existing non-spawning cancellation poll, so
/// the same absolute deadline and cancellation flag cover headers and body
/// without a second timeout or a spawned task. Only `None` from the source is a
/// clean end of body; an empty chunk is progress. The source owns the
/// `reqwest::Response`, which is dropped on every return path, including
/// cancellation and a fixed stream refusal. No retry or re-dispatch exists.
async fn read_replay_body(
    mut source: ChatSource,
    cursor: ReplayCursor,
    limit: u64,
    deadline: tokio::time::Instant,
    cancelled: &AtomicBool,
) -> Result<ReplaySuffix, GatewayClientError> {
    let mut body = ReplayBody::new(limit);
    loop {
        let remaining = body.remaining();
        let chunk = tokio::select! {
            biased;
            error = poll_cancel(deadline, cancelled) => return Err(error),
            chunk = source.read_chunk(remaining) => chunk?,
        };
        match chunk {
            Some(bytes) => body.push(bytes)?,
            None => return body.finish(cursor),
        }
    }
}

// ---------------------------------------------------------------------------
// Same-origin bootstrap typestate
// ---------------------------------------------------------------------------

/// One issuer preflight that is bound to the exact profile it was run under.
///
/// This value holds the prepared issuer typestate together with the same
/// `Arc<QualificationProfile>` borrow. It deliberately implements neither
/// `Clone`, `Copy`, `Debug`, nor `Serialize` and has no getter, so the pinned
/// profile cannot be separated from the proof that was produced for it.
pub(crate) struct PreparedGatewayIssuer<'profile> {
    profile: &'profile Arc<QualificationProfile>,
    prepared: PreparedIssuer<'profile>,
}

/// Preflight the pinned issuer for one exact profile.
///
/// This is the only constructor for [`PreparedGatewayIssuer`]. It calls
/// [`prepare_issuer`] once with the borrowed profile and retains that same
/// borrow, so a later exchange cannot be paired with a different trust profile
/// even when both profiles name the same pinned loopback host.
pub(crate) async fn prepare_gateway_issuer<'profile>(
    profile: &'profile Arc<QualificationProfile>,
    deadline: tokio::time::Instant,
    cancelled: &AtomicBool,
) -> Result<PreparedGatewayIssuer<'profile>, GatewayClientError> {
    let prepared = prepare_issuer(profile.as_ref(), deadline, cancelled)
        .await
        .map_err(GatewayClientError::Issuer)?;
    Ok(PreparedGatewayIssuer { profile, prepared })
}

impl<'profile> PreparedGatewayIssuer<'profile> {
    /// Exchange one callback code under the same borrowed profile.
    ///
    /// Consumes the prepared typestate and returns the only value accepted by
    /// [`bootstrap`]: the exact cloned profile plus the moved verified issuer.
    /// There is no path that combines a raw profile and a raw issuer.
    pub(crate) async fn exchange_for_gateway(
        self,
        exchange: CodeExchange,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<GatewayBootstrapInput, GatewayClientError> {
        let Self { profile, prepared } = self;
        let issuer = prepared
            .exchange_code(exchange, deadline, cancelled)
            .await
            .map_err(GatewayClientError::Issuer)?;
        Ok(GatewayBootstrapInput {
            profile: Arc::clone(profile),
            issuer,
        })
    }
}

/// The only input accepted by [`bootstrap`].
///
/// Fields are private and there is no public constructor, `From` conversion,
/// or alternate pair constructor. Only [`PreparedGatewayIssuer::exchange_for_gateway`]
/// can produce one, so the profile and issuer always originate from the same
/// same-origin preflight.
pub(crate) struct GatewayBootstrapInput {
    profile: Arc<QualificationProfile>,
    issuer: VerifiedIssuerSession,
}

// ---------------------------------------------------------------------------
// Bootstrap
// ---------------------------------------------------------------------------

/// Consume one same-origin bootstrap input into a bound gateway session.
///
/// Sends exactly one fixed `POST /desktop/v1/session` and publishes the typed
/// binding only after the exact success document, a post-await deadline and
/// cancellation recheck, and a second recheck after the synchronous parse. On
/// any failure the issuer session and bearer are dropped.
pub(crate) async fn bootstrap(
    input: GatewayBootstrapInput,
    deadline: tokio::time::Instant,
    cancelled: &AtomicBool,
) -> Result<GatewaySession, GatewayClientError> {
    let GatewayBootstrapInput { profile, issuer } = input;
    let guard = Guard::new(deadline, cancelled);
    guard.check()?;
    ensure_access_current(&issuer)?;
    let binding = bootstrap_binding(profile.as_ref(), issuer.access_token(), &guard).await?;
    Ok(GatewaySession {
        profile,
        issuer,
        account_id: binding.account_id().clone(),
        generation: binding.generation().clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_qualification::gateway_wire::DuplicateStatus;
    use crate::local_qualification::sse;
    use reqwest::header::{HeaderName, AUTHORIZATION};
    use reqwest::{Method, Url};
    use std::time::Duration;

    const TOKEN: &str = "synthetic.inert.bearer.value";
    const ORIGIN: &str = "https://kelp-gateway.test:19443";
    const OPERATION: &str = "11111111-2222-4333-8444-555555555555";
    const OPERATION_OTHER: &str = "aaaaaaaa-bbbb-4ccc-9ddd-eeeeeeeeeeee";
    const GENERATION: &str = "01234567-89ab-4cde-8f01-23456789abcd";
    const GENERATION_OTHER: &str = "fedcba98-7654-4321-8fed-cba987654321";
    const VERSION: &str = "kelp-text-2026-11-30";

    fn inert_request(method: Method, path: &str) -> reqwest::Request {
        reqwest::Request::new(
            method,
            Url::parse(&format!("{ORIGIN}{path}")).expect("fixed test URL"),
        )
    }

    fn headers(entries: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in entries {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).expect("test header name"),
                HeaderValue::from_str(value).expect("test header value"),
            );
        }
        map
    }

    fn json_headers(length: &str) -> HeaderMap {
        headers(&[
            ("content-type", "application/json"),
            ("content-length", length),
        ])
    }

    fn body_of(request: &reqwest::Request) -> Option<&[u8]> {
        request.body().and_then(reqwest::Body::as_bytes)
    }

    // -----------------------------------------------------------------------
    // Bearer construction
    // -----------------------------------------------------------------------

    #[test]
    fn bearer_header_is_exact_and_sensitive() {
        let value = bearer_header(TOKEN).expect("inert token");
        assert_eq!(value, format!("Bearer {TOKEN}"));
        assert!(value.is_sensitive());
    }

    #[test]
    fn bearer_header_accepts_the_exact_16384_character_bound() {
        let token = "a".repeat(MAX_BEARER_TOKEN_CHARS);
        let value = bearer_header(&token).expect("exact bound");
        assert_eq!(
            value.to_str().expect("ASCII").len(),
            7 + MAX_BEARER_TOKEN_CHARS
        );
    }

    #[test]
    fn bearer_header_refuses_empty_oversized_and_non_graphic_values() {
        let oversized = "a".repeat(MAX_BEARER_TOKEN_CHARS + 1);
        for token in [
            "",
            oversized.as_str(),
            "tökén",
            "two words",
            "line\nbreak",
            "carriage\rreturn",
            "nul\u{0000}byte",
            "tab\there",
        ] {
            assert_eq!(
                bearer_header(token),
                Err(GatewayClientError::InvalidBearer),
                "{token:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Request shaping
    // -----------------------------------------------------------------------

    #[test]
    fn each_operation_maps_to_one_fixed_profile_and_codec_endpoint() {
        assert_eq!(
            JsonOperation::Bootstrap.endpoint(),
            FixedEndpoint::GatewayBootstrap
        );
        assert_eq!(
            JsonOperation::Access.endpoint(),
            FixedEndpoint::GatewayAccess
        );
        assert_eq!(
            JsonOperation::Consent.endpoint(),
            FixedEndpoint::GatewayConsent
        );
        assert_eq!(
            JsonOperation::Revoke.endpoint(),
            FixedEndpoint::GatewayRevoke
        );

        assert_eq!(
            JsonOperation::Bootstrap.gateway_endpoint(),
            GatewayEndpoint::Bootstrap
        );
        assert_eq!(
            JsonOperation::Access.gateway_endpoint(),
            GatewayEndpoint::Access
        );
        assert_eq!(
            JsonOperation::Consent.gateway_endpoint(),
            GatewayEndpoint::Consent
        );
        assert_eq!(
            JsonOperation::Revoke.gateway_endpoint(),
            GatewayEndpoint::Revoke
        );
    }

    #[test]
    fn bootstrap_shape_is_explicit_zero_length_without_content_type() {
        let mut request = inert_request(Method::POST, "/desktop/v1/session");
        apply_bearer(&mut request, TOKEN).expect("bearer");
        request
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static(EMPTY_LENGTH));
        *request.body_mut() = Some(reqwest::Body::from(Vec::new()));

        assert_eq!(request.method(), Method::POST);
        assert_eq!(request.headers().get(CONTENT_LENGTH).expect("length"), "0");
        assert!(request.headers().get(CONTENT_TYPE).is_none());
        assert_eq!(body_of(&request), Some(&b""[..]));
        let authorization = request.headers().get(AUTHORIZATION).expect("authorization");
        let expected = format!("Bearer {TOKEN}");
        assert_eq!(authorization.to_str().expect("ASCII"), expected.as_str());
        assert!(authorization.is_sensitive());
    }

    #[test]
    fn access_shape_carries_only_the_sensitive_bearer() {
        let mut request = inert_request(Method::GET, "/desktop/v1/access");
        apply_bearer(&mut request, TOKEN).expect("bearer");

        assert_eq!(request.method(), Method::GET);
        assert!(request.body().is_none());
        assert!(request.headers().get(CONTENT_TYPE).is_none());
        assert!(request.headers().get(CONTENT_LENGTH).is_none());
        let authorization = request.headers().get(AUTHORIZATION).expect("authorization");
        let expected = format!("Bearer {TOKEN}");
        assert_eq!(authorization.to_str().expect("ASCII"), expected.as_str());
        assert!(authorization.is_sensitive());
    }

    #[test]
    fn consent_body_is_exact_bounded_json_with_explicit_length() {
        let version = PolicyVersion::parse(VERSION).expect("synthetic version");
        let body = encode_consent_body(&version).expect("consent body");
        assert_eq!(
            body.as_slice(),
            br#"{"policy_version":"kelp-text-2026-11-30"}"#
        );

        let mut request = inert_request(Method::POST, "/desktop/v1/consent/text");
        apply_bearer(&mut request, TOKEN).expect("bearer");
        attach_json_body(&mut request, body.clone()).expect("json body");

        assert_eq!(
            request.headers().get(CONTENT_TYPE).expect("content type"),
            "application/json"
        );
        let expected_length = body.len().to_string();
        assert_eq!(
            request.headers().get(CONTENT_LENGTH).expect("length"),
            expected_length.as_str()
        );
        assert_eq!(body_of(&request), Some(body.as_slice()));
    }

    #[test]
    fn consent_body_uses_json_escaping_without_extra_members() {
        let version = PolicyVersion::parse("a\"b\\c").expect("printable version");
        let body = encode_consent_body(&version).expect("consent body");
        assert_eq!(
            std::str::from_utf8(&body).expect("utf8"),
            "{\"policy_version\":\"a\\\"b\\\\c\"}"
        );
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(parsed, serde_json::json!({"policy_version": "a\"b\\c"}));
    }

    #[test]
    fn revoke_body_binds_operation_and_generation_exactly() {
        let operation = RevocationOperation::parse(OPERATION).expect("operation");
        let generation = GatewayGeneration::parse(GENERATION).expect("generation");
        let body =
            gateway_wire::encode_revoke_request(&operation, &generation).expect("revoke body");
        assert_eq!(
            body.as_slice(),
            br#"{"operation_id":"11111111-2222-4333-8444-555555555555","expected_generation":"01234567-89ab-4cde-8f01-23456789abcd"}"#
        );

        let mut request = inert_request(Method::POST, "/desktop/v1/session/revoke");
        apply_bearer(&mut request, TOKEN).expect("bearer");
        attach_json_body(&mut request, body.clone()).expect("json body");
        assert_eq!(
            request.headers().get(CONTENT_TYPE).expect("content type"),
            "application/json"
        );
        let expected_length = body.len().to_string();
        assert_eq!(
            request.headers().get(CONTENT_LENGTH).expect("length"),
            expected_length.as_str()
        );
        assert_eq!(body_of(&request), Some(body.as_slice()));
    }

    // -----------------------------------------------------------------------
    // Post-Hyper framing
    // -----------------------------------------------------------------------

    #[test]
    fn phase_separates_json_success_from_reviewed_refusals() {
        assert_eq!(
            check_phase(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &json_headers("2")
            ),
            Ok(CheckedGatewayResponse::JsonSuccess { length: 2 })
        );
        assert_eq!(
            check_phase(
                reqwest::Version::HTTP_11,
                StatusCode::NOT_FOUND,
                &json_headers("2")
            ),
            Ok(CheckedGatewayResponse::JsonRefusal {
                status: StatusCode::NOT_FOUND,
                length: 2
            })
        );
    }

    #[test]
    fn phase_refuses_ambiguous_or_unreviewed_framing() {
        assert_eq!(
            check_phase(reqwest::Version::HTTP_2, StatusCode::OK, &json_headers("2")),
            Err(GatewayClientError::Response(
                GatewayResponseError::UnsupportedVersion
            ))
        );
        assert_eq!(
            check_phase(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &json_headers("0")
            ),
            Err(GatewayClientError::Response(
                GatewayResponseError::EmptyJsonBody
            ))
        );
        assert_eq!(
            check_phase(
                reqwest::Version::HTTP_11,
                StatusCode::IM_A_TEAPOT,
                &json_headers("2")
            ),
            Err(GatewayClientError::Response(
                GatewayResponseError::UnexpectedStatus
            ))
        );

        let mut chunked = json_headers("2");
        chunked.insert(
            reqwest::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        assert_eq!(
            check_phase(reqwest::Version::HTTP_11, StatusCode::OK, &chunked),
            Err(GatewayClientError::Response(
                GatewayResponseError::UnexpectedTransferEncoding
            ))
        );

        let missing_type = headers(&[("content-length", "2")]);
        assert_eq!(
            check_phase(reqwest::Version::HTTP_11, StatusCode::OK, &missing_type),
            Err(GatewayClientError::Response(
                GatewayResponseError::UnexpectedContentType
            ))
        );
    }

    // -----------------------------------------------------------------------
    // Exact body length
    // -----------------------------------------------------------------------

    #[test]
    fn declared_body_requires_clean_end_and_exact_length() {
        let mut body = DeclaredJsonBody::new(4).expect("bounded");
        body.push(b"12").expect("first");
        body.push(b"34").expect("second");
        assert_eq!(body.finish().expect("exact").as_slice(), b"1234");

        let mut short = DeclaredJsonBody::new(4).expect("bounded");
        short.push(b"123").expect("short chunk");
        assert_eq!(short.finish(), Err(GatewayClientError::BodyLengthMismatch));

        let mut long = DeclaredJsonBody::new(4).expect("bounded");
        assert_eq!(long.push(b"12345"), Err(GatewayClientError::BodyTooLarge));
    }

    #[test]
    fn declared_body_rejects_unreviewed_bounds() {
        assert_eq!(
            DeclaredJsonBody::new(0).err(),
            Some(GatewayClientError::Response(
                GatewayResponseError::EmptyJsonBody
            ))
        );
        assert_eq!(
            DeclaredJsonBody::new(MAX_WIRE_BYTES as u64 + 1).err(),
            Some(GatewayClientError::Response(
                GatewayResponseError::ResponseTooLarge
            ))
        );
    }

    // -----------------------------------------------------------------------
    // Refusal and revoke outcome classification
    // -----------------------------------------------------------------------

    #[test]
    fn surface_statuses_never_interpret_the_body() {
        for status in [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED] {
            assert_eq!(
                parse_refusal_for(JsonOperation::Bootstrap, status, b"not-json"),
                Err(GatewayClientError::SurfaceMismatch)
            );
        }
    }

    #[test]
    fn endpoint_refusals_are_parsed_by_the_pure_codec() {
        assert_eq!(
            parse_refusal_for(
                JsonOperation::Bootstrap,
                StatusCode::BAD_REQUEST,
                br#"{"code":"invalid_request"}"#
            ),
            Ok(GatewayRefusal::InvalidRequest)
        );
        assert_eq!(
            parse_refusal_for(
                JsonOperation::Access,
                StatusCode::UNAUTHORIZED,
                br#"{"code":"session_expired"}"#
            ),
            Ok(GatewayRefusal::SessionExpired)
        );
        assert_eq!(
            parse_refusal_for(
                JsonOperation::Consent,
                StatusCode::CONFLICT,
                br#"{"code":"request_conflict"}"#
            ),
            Ok(GatewayRefusal::Conflict)
        );
        assert_eq!(
            parse_refusal_for(
                JsonOperation::Bootstrap,
                StatusCode::BAD_REQUEST,
                b"{\"code\":\"invalid_request\",\"code\":\"invalid_request\"}"
            ),
            Err(GatewayClientError::Wire(GatewayWireError::DuplicateMember))
        );
    }

    #[test]
    fn only_exact_400_401_409_revoke_refusals_are_definitive() {
        for definitive in [
            GatewayRefusal::InvalidRequest,
            GatewayRefusal::InvalidToken,
            GatewayRefusal::RevocationDenied,
        ] {
            assert_eq!(classify_revoke_refusal(definitive), Ok(definitive));
        }
        for ambiguous in [
            GatewayRefusal::SessionExpired,
            GatewayRefusal::PreviewNotEnabled,
            GatewayRefusal::PreviewExpired,
            GatewayRefusal::ConsentRequired,
            GatewayRefusal::Conflict,
            GatewayRefusal::Duplicate(DuplicateStatus::Reserved),
            GatewayRefusal::TemporarilyLimited,
            GatewayRefusal::ServicePaused,
            GatewayRefusal::ServiceUnavailable,
        ] {
            assert_eq!(
                classify_revoke_refusal(ambiguous),
                Err(GatewayClientError::Unconfirmed),
                "{ambiguous:?}"
            );
        }
    }

    fn exchange(status: u16, body: &[u8]) -> JsonExchange {
        JsonExchange {
            status: StatusCode::from_u16(status).expect("test status"),
            body: Zeroizing::new(body.to_vec()),
        }
    }

    #[test]
    fn revoke_exchange_publishes_only_the_exact_bound_acknowledgement() {
        let operation = RevocationOperation::parse(OPERATION).expect("operation");
        let generation = GatewayGeneration::parse(GENERATION).expect("generation");
        let exact = format!(
            "{{\"status\":\"revoked\",\"operation_id\":\"{OPERATION}\",\
             \"generation\":\"{GENERATION}\"}}"
        );

        let ack = parse_revoke_exchange(&exchange(200, exact.as_bytes()), &operation, &generation)
            .expect("exact acknowledgement");
        assert_eq!(ack.operation_id(), &operation);
        assert_eq!(ack.generation(), &generation);

        let mismatched = format!(
            "{{\"status\":\"revoked\",\"operation_id\":\"{OPERATION_OTHER}\",\
             \"generation\":\"{GENERATION}\"}}"
        );
        assert_eq!(
            parse_revoke_exchange(
                &exchange(200, mismatched.as_bytes()),
                &operation,
                &generation
            ),
            Err(GatewayClientError::Unconfirmed)
        );
        let mismatched_generation = format!(
            "{{\"status\":\"revoked\",\"operation_id\":\"{OPERATION}\",\
             \"generation\":\"{GENERATION_OTHER}\"}}"
        );
        assert_eq!(
            parse_revoke_exchange(
                &exchange(200, mismatched_generation.as_bytes()),
                &operation,
                &generation
            ),
            Err(GatewayClientError::Unconfirmed)
        );
        for body in [
            b"not-json".as_slice(),
            br#"{"status":"revoked"}"#.as_slice(),
            br#"{"status":"revoked","operation_id":"11111111-2222-4333-8444-555555555555","generation":"01234567-89ab-4cde-8f01-23456789abcd","extra":"x"}"#.as_slice(),
        ] {
            assert_eq!(
                parse_revoke_exchange(&exchange(200, body), &operation, &generation),
                Err(GatewayClientError::Unconfirmed)
            );
        }
    }

    #[test]
    fn revoke_exchange_separates_definitive_refusals_from_ambiguity() {
        let operation = RevocationOperation::parse(OPERATION).expect("operation");
        let generation = GatewayGeneration::parse(GENERATION).expect("generation");
        for (status, body, expected) in [
            (
                400u16,
                br#"{"code":"invalid_request"}"#.as_slice(),
                GatewayRefusal::InvalidRequest,
            ),
            (
                401,
                br#"{"code":"invalid_token"}"#.as_slice(),
                GatewayRefusal::InvalidToken,
            ),
            (
                409,
                br#"{"code":"revocation_denied"}"#.as_slice(),
                GatewayRefusal::RevocationDenied,
            ),
        ] {
            assert_eq!(
                parse_revoke_exchange(&exchange(status, body), &operation, &generation),
                Err(GatewayClientError::Refused(expected)),
                "{status}"
            );
        }

        for (status, body) in [
            (401u16, br#"{"code":"session_expired"}"#.as_slice()),
            (409, br#"{"code":"request_conflict"}"#.as_slice()),
            (503, br#"{"code":"service_unavailable"}"#.as_slice()),
            (404, b"not-json".as_slice()),
            (405, b"not-json".as_slice()),
            (
                400,
                br#"{"code":"invalid_request","code":"invalid_request"}"#.as_slice(),
            ),
        ] {
            assert_eq!(
                parse_revoke_exchange(&exchange(status, body), &operation, &generation),
                Err(GatewayClientError::Unconfirmed),
                "{status}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Deadline, cancellation, and signed expiry
    // -----------------------------------------------------------------------

    #[test]
    fn guard_refuses_cancelled_and_expired_before_send() {
        let cancelled = AtomicBool::new(true);
        let guard = Guard::new(
            tokio::time::Instant::now() + Duration::from_secs(30),
            &cancelled,
        );
        assert_eq!(guard.check(), Err(GatewayClientError::Cancelled));

        let live = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        let guard = Guard::new(expired, &live);
        assert_eq!(guard.check(), Err(GatewayClientError::DeadlineExpired));

        let guard = Guard::new(tokio::time::Instant::now() + Duration::from_secs(30), &live);
        assert_eq!(guard.check(), Ok(()));
    }

    #[test]
    fn signed_expiry_requires_strictly_before_exp() {
        assert_eq!(ensure_expiry(100, 101), Ok(()));
        assert_eq!(
            ensure_expiry(101, 101),
            Err(GatewayClientError::AccessExpired)
        );
        assert_eq!(
            ensure_expiry(102, 101),
            Err(GatewayClientError::AccessExpired)
        );
        assert!(epoch_seconds().expect("system clock after epoch") > 0);
    }

    // -----------------------------------------------------------------------
    // Fixed error surface
    // -----------------------------------------------------------------------

    #[test]
    fn error_text_is_fixed_unique_and_payload_free() {
        const MARKER: &str = "synthetic-secret-marker";
        let errors = [
            GatewayClientError::Profile(ProfileError::InvalidMagic),
            GatewayClientError::Issuer(IssuerTransportError::Cancelled),
            GatewayClientError::DeadlineExpired,
            GatewayClientError::Cancelled,
            GatewayClientError::AccessExpired,
            GatewayClientError::ClockUnavailable,
            GatewayClientError::InvalidBearer,
            GatewayClientError::TransportFailed,
            GatewayClientError::ConnectFailed,
            GatewayClientError::RequestTimedOut,
            GatewayClientError::UnreadableBody,
            GatewayClientError::Response(GatewayResponseError::UnexpectedStatus),
            GatewayClientError::BodyTooLarge,
            GatewayClientError::BodyLengthMismatch,
            GatewayClientError::InvalidRequestBody,
            GatewayClientError::ChatBody,
            GatewayClientError::InvalidStream,
            GatewayClientError::Wire(GatewayWireError::MalformedJson),
            GatewayClientError::SurfaceMismatch,
            GatewayClientError::Refused(GatewayRefusal::InvalidToken),
            GatewayClientError::Unconfirmed,
        ];
        let mut codes = Vec::new();
        for error in errors {
            let code = error.code();
            assert!(!codes.contains(&code), "duplicate code {code}");
            codes.push(code);
            assert_eq!(format!("{error}"), code);
            assert_eq!(format!("{error:?}"), format!("GatewayClientError({code})"));
            assert!(!format!("{error:?}").contains(MARKER));
        }

        assert_eq!(
            GatewayClientError::Refused(GatewayRefusal::InvalidToken).nested_code(),
            Some("invalid_token")
        );
        assert_eq!(
            GatewayClientError::Wire(GatewayWireError::MalformedJson).nested_code(),
            Some("malformed_json")
        );
        assert_eq!(
            GatewayClientError::Profile(ProfileError::InvalidMagic).nested_code(),
            Some("invalid_profile_magic")
        );
        assert_eq!(
            GatewayClientError::Issuer(IssuerTransportError::Cancelled).nested_code(),
            Some("issuer_cancelled")
        );
        assert_eq!(
            GatewayClientError::Response(GatewayResponseError::UnexpectedStatus).nested_code(),
            Some("gateway_response_unexpected_status")
        );
        assert_eq!(GatewayClientError::Unconfirmed.nested_code(), None);
    }
    // -----------------------------------------------------------------------
    // Same-origin bootstrap typestate
    // -----------------------------------------------------------------------

    /// One inert CA DER accepted by the pinned profile parser. Generated once
    /// for this test module; it is never used on a real connection.
    const SYNTHETIC_CA_DER: &[u8] = &[
        0x30, 0x82, 0x03, 0x1c, 0x30, 0x82, 0x02, 0x04, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x35, 0xe9, 0x12, 0xd2, 0x13, 0x78, 0x35, 0x39, 0x66, 0x1d, 0x3f, 0x00, 0x27, 0x7d, 0x79,
        0xe2, 0x86, 0x2a, 0x84, 0x12, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d,
        0x01, 0x01, 0x0b, 0x05, 0x00, 0x30, 0x26, 0x31, 0x24, 0x30, 0x22, 0x06, 0x03, 0x55, 0x04,
        0x03, 0x0c, 0x1b, 0x6b, 0x65, 0x6c, 0x70, 0x2d, 0x67, 0x61, 0x74, 0x65, 0x77, 0x61, 0x79,
        0x2d, 0x63, 0x6c, 0x69, 0x65, 0x6e, 0x74, 0x2d, 0x74, 0x65, 0x73, 0x74, 0x2d, 0x63, 0x61,
        0x30, 0x1e, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x31, 0x33, 0x30, 0x30, 0x33, 0x32, 0x38, 0x33,
        0x36, 0x5a, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x31, 0x30, 0x33, 0x32, 0x38, 0x33,
        0x36, 0x5a, 0x30, 0x26, 0x31, 0x24, 0x30, 0x22, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x1b,
        0x6b, 0x65, 0x6c, 0x70, 0x2d, 0x67, 0x61, 0x74, 0x65, 0x77, 0x61, 0x79, 0x2d, 0x63, 0x6c,
        0x69, 0x65, 0x6e, 0x74, 0x2d, 0x74, 0x65, 0x73, 0x74, 0x2d, 0x63, 0x61, 0x30, 0x82, 0x01,
        0x22, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
        0x00, 0x03, 0x82, 0x01, 0x0f, 0x00, 0x30, 0x82, 0x01, 0x0a, 0x02, 0x82, 0x01, 0x01, 0x00,
        0xc8, 0x2a, 0xf6, 0xd3, 0x98, 0x1d, 0x57, 0x5c, 0xa2, 0x6f, 0x4b, 0x94, 0xe3, 0x3b, 0x16,
        0x1e, 0x27, 0xc4, 0x21, 0x1f, 0x18, 0x5a, 0x1d, 0x17, 0x5f, 0x99, 0x9b, 0xbf, 0xb5, 0x55,
        0x3f, 0x0a, 0x9c, 0x6a, 0x5e, 0xfb, 0xfd, 0x79, 0x3a, 0xa4, 0x8b, 0xef, 0x67, 0xdc, 0xbe,
        0x55, 0x92, 0xee, 0x23, 0x08, 0xd6, 0x64, 0x35, 0x89, 0x45, 0x2e, 0x0a, 0x13, 0xf3, 0x28,
        0xf3, 0xff, 0x30, 0x01, 0x71, 0x9d, 0xee, 0x2b, 0x0e, 0x7e, 0xa5, 0x6e, 0xd3, 0x03, 0xdf,
        0xeb, 0x25, 0xe7, 0x9f, 0x50, 0x0a, 0x7a, 0x6d, 0xf5, 0x31, 0x81, 0xb9, 0x65, 0x12, 0xbb,
        0xf7, 0x63, 0x88, 0xc3, 0xc7, 0x40, 0x67, 0x14, 0x2f, 0xbd, 0x6b, 0x54, 0x83, 0xd6, 0x80,
        0xd7, 0xa0, 0xc4, 0x6f, 0xb7, 0x74, 0xd4, 0xb9, 0x9e, 0x9f, 0x05, 0x8b, 0x30, 0xc3, 0x64,
        0x64, 0x9d, 0x44, 0x9d, 0xb9, 0xa1, 0x39, 0x42, 0x29, 0x48, 0x3e, 0x11, 0xa3, 0x70, 0x48,
        0x09, 0x6a, 0xab, 0xe3, 0x03, 0x5f, 0x91, 0x40, 0xf7, 0x5c, 0x48, 0x98, 0x10, 0x59, 0xd8,
        0xb4, 0xc9, 0x6e, 0xf4, 0x0c, 0xcf, 0xd7, 0x0d, 0x69, 0x42, 0xfc, 0x87, 0xbb, 0x57, 0x29,
        0x61, 0xb5, 0x21, 0x16, 0xbc, 0xaf, 0xab, 0x39, 0x60, 0x95, 0x00, 0x96, 0xd7, 0xe6, 0xb6,
        0xc2, 0x47, 0x21, 0xe7, 0x12, 0x17, 0x38, 0xfe, 0x8e, 0x27, 0x8b, 0x75, 0x88, 0x37, 0x83,
        0x99, 0xd8, 0xe1, 0x52, 0x71, 0x3a, 0x26, 0x2b, 0x1a, 0x6b, 0x6a, 0xef, 0xf9, 0x76, 0x9c,
        0xba, 0xc5, 0xe6, 0x74, 0xa7, 0x40, 0x32, 0xac, 0xd5, 0xb2, 0x42, 0x70, 0xdd, 0x71, 0xb3,
        0x91, 0xd7, 0x24, 0xe9, 0x86, 0x4d, 0x84, 0x46, 0x80, 0x65, 0x4c, 0x40, 0xeb, 0xf0, 0xb5,
        0x3f, 0xc7, 0x93, 0x21, 0x71, 0x05, 0x43, 0x67, 0xa2, 0xd2, 0x90, 0xe9, 0x82, 0x11, 0xa8,
        0x97, 0x02, 0x03, 0x01, 0x00, 0x01, 0xa3, 0x42, 0x30, 0x40, 0x30, 0x1d, 0x06, 0x03, 0x55,
        0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0x92, 0xc1, 0xbe, 0xdc, 0x4f, 0xe4, 0xce, 0xbe, 0x5f,
        0xc3, 0xdc, 0x02, 0x14, 0x93, 0xe3, 0xe7, 0x22, 0x02, 0x08, 0x33, 0x30, 0x0f, 0x06, 0x03,
        0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff, 0x30, 0x0e,
        0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02, 0x01, 0x06, 0x30,
        0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b, 0x05, 0x00, 0x03,
        0x82, 0x01, 0x01, 0x00, 0x28, 0xd8, 0x61, 0xf6, 0xf5, 0xa7, 0xdc, 0xd2, 0x24, 0xbc, 0x62,
        0x1a, 0x00, 0xad, 0xc6, 0xaa, 0xe7, 0x09, 0x1d, 0x29, 0xd3, 0x7e, 0xc6, 0xff, 0x4f, 0x4d,
        0xc9, 0xc8, 0x3e, 0x5d, 0x2c, 0xb1, 0x57, 0xe5, 0xb0, 0xef, 0x98, 0xd8, 0x5a, 0x2b, 0x99,
        0x7c, 0xb5, 0x4a, 0xfb, 0xc5, 0x49, 0x2b, 0xc9, 0xb9, 0x69, 0xe5, 0xbc, 0xab, 0xc5, 0x65,
        0x69, 0xf0, 0x35, 0xab, 0x0d, 0xa1, 0xa0, 0x84, 0x9f, 0x52, 0xd2, 0x8d, 0xa2, 0xd0, 0x98,
        0x98, 0x16, 0x24, 0xd5, 0xd6, 0x77, 0x58, 0xa6, 0x35, 0x6e, 0x15, 0x95, 0x7c, 0x1b, 0x9c,
        0xc7, 0x24, 0xd3, 0x86, 0x5b, 0x32, 0xe2, 0x54, 0xa5, 0xc7, 0x3f, 0xe8, 0x75, 0xb1, 0xb3,
        0xcc, 0x18, 0xe2, 0x1f, 0x7c, 0xe6, 0xe5, 0xba, 0x58, 0xef, 0x19, 0x4c, 0xe1, 0x2b, 0xbb,
        0xca, 0x9d, 0xd2, 0xa2, 0x29, 0x5e, 0x23, 0x06, 0xe3, 0x96, 0xdd, 0xbb, 0x60, 0xc6, 0x63,
        0xbe, 0xe7, 0x3d, 0x53, 0xda, 0xf2, 0x13, 0x81, 0xc3, 0xfa, 0xca, 0x32, 0x3e, 0xf6, 0x27,
        0xc3, 0x0e, 0x04, 0x70, 0x7b, 0x46, 0xe3, 0x2f, 0x66, 0x70, 0x55, 0xac, 0x00, 0x0a, 0x30,
        0xbc, 0x3d, 0x0b, 0x29, 0xcf, 0x59, 0x29, 0xd2, 0xfe, 0x97, 0xb9, 0xb9, 0xdd, 0xa2, 0xb3,
        0x11, 0xce, 0x10, 0x5f, 0x37, 0x8d, 0xdd, 0x67, 0xba, 0xa2, 0x24, 0x93, 0xd1, 0xcc, 0x17,
        0x2c, 0x87, 0x31, 0x2e, 0x37, 0xfb, 0x9e, 0x09, 0xbd, 0x4b, 0xc0, 0xb4, 0xcc, 0xca, 0x8d,
        0xb1, 0x2f, 0x03, 0x14, 0x6f, 0x44, 0x8c, 0x83, 0x57, 0x0b, 0xa1, 0xc5, 0xe7, 0xa8, 0x73,
        0xaa, 0x10, 0xb1, 0x16, 0xdc, 0xf5, 0xb1, 0x3e, 0x86, 0xc1, 0x71, 0x29, 0x81, 0xc5, 0x5c,
        0x29, 0xab, 0xde, 0x61, 0xad, 0x9e, 0xd7, 0x7d, 0x4f, 0xda, 0x28, 0x51, 0x2c, 0xe4, 0x44,
        0xdc, 0xb6, 0x51, 0x8a, 0x9f,
    ];

    /// Build one inert `Arc<QualificationProfile>` around the fixed CA bytes.
    fn synthetic_profile() -> Arc<QualificationProfile> {
        const KID: &[u8] = b"kelp-gateway-client-test-key";
        let mut modulus = vec![0xA5u8; 256];
        modulus[0] = 0xC1;
        modulus[255] = 0x01;
        let exponent = [0x01u8, 0x00, 0x01];
        let mut blob = Vec::new();
        blob.extend_from_slice(b"KELPQP1\0");
        for length in [
            SYNTHETIC_CA_DER.len(),
            KID.len(),
            modulus.len(),
            exponent.len(),
        ] {
            blob.extend_from_slice(
                &u16::try_from(length)
                    .expect("bounded fixture")
                    .to_be_bytes(),
            );
        }
        blob.extend_from_slice(SYNTHETIC_CA_DER);
        blob.extend_from_slice(KID);
        blob.extend_from_slice(&modulus);
        blob.extend_from_slice(&exponent);
        Arc::new(QualificationProfile::from_bytes(&blob).expect("synthetic profile parses"))
    }

    #[test]
    fn native_profile_base_prefix_is_unchanged() {
        assert_eq!(super::super::MAGIC, *b"KELPQP1\0");
    }

    #[tokio::test]
    async fn prepare_gateway_issuer_refuses_cancelled_without_network() {
        let profile = synthetic_profile();
        let cancelled = AtomicBool::new(true);
        match prepare_gateway_issuer(
            &profile,
            tokio::time::Instant::now() + Duration::from_secs(30),
            &cancelled,
        )
        .await
        {
            Err(GatewayClientError::Issuer(IssuerTransportError::Cancelled)) => {}
            Err(other) => panic!("unexpected {other:?}"),
            Ok(_) => panic!("cancelled preflight must not publish a typestate"),
        }
    }

    #[tokio::test]
    async fn prepare_gateway_issuer_refuses_expired_deadline_without_network() {
        let profile = synthetic_profile();
        let cancelled = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        match prepare_gateway_issuer(&profile, expired, &cancelled).await {
            Err(GatewayClientError::Issuer(IssuerTransportError::DeadlineExpired)) => {}
            Err(other) => panic!("unexpected {other:?}"),
            Ok(_) => panic!("expired preflight must not publish a typestate"),
        }
    }

    // These functions are never called. They exist so the exact public route
    // signatures fail to compile if the independent profile/issuer pair, or a
    // two-step raw pair, is reintroduced.
    #[allow(dead_code)]
    fn bootstrap_signature_probe(
        input: GatewayBootstrapInput,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) {
        drop(bootstrap(input, deadline, cancelled));
    }

    #[allow(dead_code)]
    async fn prepare_gateway_issuer_signature_probe<'profile>(
        profile: &'profile Arc<QualificationProfile>,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<PreparedGatewayIssuer<'profile>, GatewayClientError> {
        prepare_gateway_issuer(profile, deadline, cancelled).await
    }

    #[allow(dead_code)]
    async fn exchange_for_gateway_signature_probe(
        prepared: PreparedGatewayIssuer<'_>,
        exchange: CodeExchange,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<GatewayBootstrapInput, GatewayClientError> {
        prepared
            .exchange_for_gateway(exchange, deadline, cancelled)
            .await
    }

    /// Autoref specialization: the inherent method exists only when `T`, not
    /// the probe wrapper, implements the tested trait.
    struct CloneProbe<T>(std::marker::PhantomData<T>);

    trait CloneFallback {
        fn is_clone(&self) -> bool {
            false
        }
    }

    impl<T> CloneFallback for &CloneProbe<T> {}

    impl<T: Clone> CloneProbe<T> {
        fn is_clone(&self) -> bool {
            true
        }
    }

    /// The same probe shape for an independence-violating pair conversion.
    struct PairProbe<T>(std::marker::PhantomData<T>);

    trait PairFallback {
        fn is_from_pair(&self) -> bool {
            false
        }
    }

    impl<T> PairFallback for &PairProbe<T> {}

    impl<T: From<(Arc<QualificationProfile>, VerifiedIssuerSession)>> PairProbe<T> {
        fn is_from_pair(&self) -> bool {
            true
        }
    }

    #[test]
    fn bootstrap_input_is_not_clone_copy_or_built_from_an_independent_pair() {
        assert!(!(&CloneProbe::<GatewayBootstrapInput>(std::marker::PhantomData)).is_clone());
        assert!(
            !(&CloneProbe::<PreparedGatewayIssuer<'static>>(std::marker::PhantomData)).is_clone()
        );
        assert!(!(&PairProbe::<GatewayBootstrapInput>(std::marker::PhantomData)).is_from_pair());
    }

    // -----------------------------------------------------------------------
    // Live inference stream
    // -----------------------------------------------------------------------

    const REQUEST_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
    const PROVIDER_BODY: &str = concat!(
        r#"{"model":"kelp-preview-local","messages":[{"role":"user","content":"hello"}],"#,
        r#""stream":true,"stream_options":{"include_usage":true},"temperature":0.2,"max_tokens":1024}"#,
    );
    const STREAM_TERMINAL_AND_DONE: &str = concat!(
        "id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n",
        "data: [DONE]\n\n",
    );

    /// Render one accepted delta record around an already-quoted JSON string.
    fn stream_delta(sequence: u8, json_string: &str) -> Vec<u8> {
        format!("id: {sequence}\nevent: delta\ndata: {{\"text\":{json_string}}}\n\n").into_bytes()
    }

    /// The exact four-record stream for `alpha`, `beta`, terminal and `[DONE]`.
    fn stream_wire() -> Vec<u8> {
        let mut bytes = stream_delta(1, "\"alpha\"");
        bytes.extend_from_slice(&stream_delta(2, "\"beta\""));
        bytes.extend_from_slice(STREAM_TERMINAL_AND_DONE.as_bytes());
        bytes
    }

    /// Build a stream over scripted transport steps, without any socket.
    fn scripted<'a>(
        steps: Vec<ScriptedStep>,
        limit: u64,
        deadline: tokio::time::Instant,
        cancelled: &'a AtomicBool,
    ) -> GatewayChatStream<'a> {
        GatewayChatStream {
            source: ChatSource::Scripted(steps.into()),
            decoder: SseDecoder::new(),
            deltas: VecDeque::new(),
            deadline,
            cancelled,
            limit,
            received: 0,
            state: StreamState::Open,
            _session: std::marker::PhantomData,
        }
    }

    async fn drain(stream: &mut GatewayChatStream<'_>) -> (Vec<String>, usize) {
        let mut deltas = Vec::new();
        let mut completions = 0;
        while let Some(item) = stream.next().await.expect("stream item") {
            match item {
                ChatStreamItem::Delta(text) => deltas.push(text),
                ChatStreamItem::Completed(_proof) => {
                    completions += 1;
                }
            }
        }
        (deltas, completions)
    }

    async fn stream_error(stream: &mut GatewayChatStream<'_>) -> GatewayClientError {
        loop {
            match stream.next().await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("stream completed before the expected refusal"),
                Err(error) => return error,
            }
        }
    }

    #[test]
    fn inference_request_id_accepts_only_canonical_lowercase_v4() {
        let id = InferenceRequestId::parse(REQUEST_ID).expect("canonical lower-case v4");
        assert_eq!(id.as_str(), REQUEST_ID);
        assert_eq!(format!("{id:?}"), "InferenceRequestId(..)");

        for raw in [
            "",
            "0F8FAD5B-D9CB-469F-A165-70867728950E",
            "urn:uuid:0f8fad5b-d9cb-469f-a165-70867728950e",
            "{0f8fad5b-d9cb-469f-a165-70867728950e}",
            "0f8fad5b-d9cb-169f-a165-70867728950e",
            "0f8fad5b-d9cb-469f-c165-70867728950e",
            "0f8fad5b-d9cb-469f-a165-70867728950",
            "0f8fad5b-d9cb-469f-a165-70867728950e0",
        ] {
            assert_eq!(
                InferenceRequestId::parse(raw),
                Err(GatewayClientError::Wire(GatewayWireError::InvalidUuid)),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn chat_body_is_projected_only_from_the_sidecar_projection() {
        let body =
            GatewayChatBody::from_provider_request(PROVIDER_BODY.as_bytes()).expect("projected");
        assert_eq!(
            body.as_bytes(),
            br#"{"messages":[{"role":"user","content":"hello"}]}"#
        );
        assert!(!body.as_bytes().windows(5).any(|window| window == b"model"));

        for raw in [
            b"".as_slice(),
            b"not-json".as_slice(),
            br#"{"model":"other","messages":[{"role":"user","content":"a"}],"stream":true}"#
                .as_slice(),
            br#"{"model":"kelp-preview-local","messages":[],"stream":true}"#.as_slice(),
            br#"{"model":"kelp-preview-local","messages":[{"role":"user","content":"a"}],"stream":true,"tools":[]}"#.as_slice(),
        ] {
            assert_eq!(
                GatewayChatBody::from_provider_request(raw).err(),
                Some(GatewayClientError::ChatBody)
            );
        }
    }

    #[test]
    fn inference_request_shape_is_fixed_and_carries_typed_headers() {
        let profile = synthetic_profile();
        let id = InferenceRequestId::parse(REQUEST_ID).expect("request id");
        let body =
            GatewayChatBody::from_provider_request(PROVIDER_BODY.as_bytes()).expect("projected");
        let request = build_inference_request(profile.as_ref(), TOKEN, &id, &body)
            .expect("inference request");

        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.url().as_str(),
            "https://kelp-gateway.test:19443/desktop/v1/inference/chat"
        );
        assert!(request.url().query().is_none());
        assert!(request.url().fragment().is_none());

        let authorization = request.headers().get(AUTHORIZATION).expect("authorization");
        let expected_bearer = format!("Bearer {TOKEN}");
        assert_eq!(authorization.to_str().expect("ASCII"), expected_bearer);
        assert!(authorization.is_sensitive());

        let key = request
            .headers()
            .get(HeaderName::from_static("idempotency-key"))
            .expect("idempotency key");
        assert_eq!(key.to_str().expect("ASCII"), REQUEST_ID);
        assert!(!key.is_sensitive());

        assert_eq!(
            request.headers().get(CONTENT_TYPE).expect("content type"),
            "application/json"
        );
        let expected_length = body.as_bytes().len().to_string();
        assert_eq!(
            request.headers().get(CONTENT_LENGTH).expect("length"),
            expected_length.as_str()
        );
        assert_eq!(body_of(&request), Some(body.as_bytes()));

        // No generic header or caller-supplied header can enter this request.
        let mut names: Vec<&str> = request.headers().keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "authorization",
                "content-length",
                "content-type",
                "idempotency-key",
            ]
        );
    }

    #[test]
    fn inference_refusals_are_endpoint_scoped_and_surface_statuses_are_not_bodies() {
        for status in [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED] {
            assert_eq!(
                parse_inference_refusal(status, b"not-json"),
                Err(GatewayClientError::SurfaceMismatch)
            );
        }
        for (status, body, expected) in [
            (
                StatusCode::BAD_REQUEST,
                br#"{"code":"invalid_request"}"#.as_slice(),
                GatewayRefusal::InvalidRequest,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                br#"{"code":"temporarily_limited"}"#.as_slice(),
                GatewayRefusal::TemporarilyLimited,
            ),
            (
                StatusCode::CONFLICT,
                br#"{"code":"request_conflict","status":"reserved"}"#.as_slice(),
                GatewayRefusal::Duplicate(DuplicateStatus::Reserved),
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                br#"{"code":"service_paused"}"#.as_slice(),
                GatewayRefusal::ServicePaused,
            ),
        ] {
            assert_eq!(parse_inference_refusal(status, body), Ok(expected));
        }
        assert!(matches!(
            parse_inference_refusal(StatusCode::OK, br#"{"code":"invalid_request"}"#),
            Err(GatewayClientError::Wire(_))
        ));
    }

    #[test]
    fn inference_phase_requires_chunked_sse_and_never_treats_json_as_stream() {
        let stream_headers = headers(&[
            ("content-type", "text/event-stream"),
            ("transfer-encoding", "chunked"),
        ]);
        assert_eq!(
            check_gateway_response(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &stream_headers,
                GatewayResponseKind::Stream,
            ),
            Ok(CheckedGatewayResponse::StreamChunked {
                limit: sse::MAX_STREAM_BYTES as u64
            })
        );

        assert_eq!(
            check_gateway_response(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &json_headers("2"),
                GatewayResponseKind::Stream,
            ),
            Err(GatewayResponseError::UnexpectedContentType)
        );

        let fixed_stream = headers(&[
            ("content-type", "text/event-stream"),
            ("content-length", "10"),
        ]);
        assert_eq!(
            check_gateway_response(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &fixed_stream,
                GatewayResponseKind::Stream,
            ),
            Err(GatewayResponseError::StreamContentLength)
        );

        assert_eq!(
            check_gateway_response(
                reqwest::Version::HTTP_11,
                StatusCode::CONFLICT,
                &json_headers("2"),
                GatewayResponseKind::Json,
            ),
            Ok(CheckedGatewayResponse::JsonRefusal {
                status: StatusCode::CONFLICT,
                length: 2
            })
        );
    }

    #[tokio::test]
    async fn stream_yields_deltas_progressively_and_completes_once() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut stream = scripted(
            vec![ScriptedStep::Chunk(stream_wire()), ScriptedStep::Eof],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        let (deltas, completions) = drain(&mut stream).await;
        assert_eq!(deltas, ["alpha", "beta"]);
        assert_eq!(completions, 1);
        assert!(stream.next().await.expect("ended").is_none());
        assert!(stream.next().await.expect("ended").is_none());
    }

    #[tokio::test]
    async fn stream_distinguishes_empty_fragments_from_clean_eof() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut second = stream_delta(2, "\"beta\"");
        second.extend_from_slice(STREAM_TERMINAL_AND_DONE.as_bytes());
        let mut stream = scripted(
            vec![
                ScriptedStep::Chunk(stream_delta(1, "\"alpha\"")),
                ScriptedStep::Empty,
                ScriptedStep::Chunk(second),
                ScriptedStep::Empty,
                ScriptedStep::Eof,
            ],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        let (deltas, completions) = drain(&mut stream).await;
        assert_eq!(deltas, ["alpha", "beta"]);
        assert_eq!(completions, 1);
    }

    #[tokio::test]
    async fn stream_does_not_complete_on_clean_eof_before_terminal() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut stream = scripted(
            vec![
                ScriptedStep::Chunk(stream_delta(1, "\"alpha\"")),
                ScriptedStep::Eof,
            ],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        match stream.next().await.expect("first delta") {
            Some(ChatStreamItem::Delta(text)) => assert_eq!(text, "alpha"),
            _ => panic!("expected the first delta"),
        }
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );
    }

    #[tokio::test]
    async fn stream_rejects_wrong_order_and_late_trailing_bytes() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);

        let mut wrong = scripted(
            vec![
                ScriptedStep::Chunk(stream_delta(2, "\"beta\"")),
                ScriptedStep::Eof,
            ],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        assert_eq!(
            wrong.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );

        let mut same_chunk = stream_wire();
        same_chunk.push(b'x');
        let mut trailing = scripted(
            vec![ScriptedStep::Chunk(same_chunk)],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        assert_eq!(
            trailing.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );

        let mut later = scripted(
            vec![
                ScriptedStep::Chunk(stream_wire()),
                ScriptedStep::Chunk(b"x".to_vec()),
            ],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        match later.next().await.expect("first delta") {
            Some(ChatStreamItem::Delta(text)) => assert_eq!(text, "alpha"),
            _ => panic!("expected the first delta"),
        }
        match later.next().await.expect("second delta") {
            Some(ChatStreamItem::Delta(text)) => assert_eq!(text, "beta"),
            _ => panic!("expected the second delta"),
        }
        assert_eq!(
            later.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );
    }

    #[tokio::test]
    async fn stream_error_state_is_sticky() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);

        let mut malformed = scripted(
            vec![ScriptedStep::Chunk(b"garbage".to_vec()), ScriptedStep::Eof],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        assert_eq!(
            malformed.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );
        assert_eq!(
            malformed.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );

        let mut body_error = scripted(
            vec![ScriptedStep::Error, ScriptedStep::Eof],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        assert_eq!(
            body_error.next().await.err(),
            Some(GatewayClientError::UnreadableBody)
        );
        assert_eq!(
            body_error.next().await.err(),
            Some(GatewayClientError::UnreadableBody)
        );
    }

    #[tokio::test]
    async fn stream_cancellation_never_publishes_after_the_flag() {
        let cancelled = AtomicBool::new(true);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut stream = scripted(
            vec![ScriptedStep::Chunk(stream_wire()), ScriptedStep::Eof],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::Cancelled)
        );
        cancelled.store(false, Ordering::Release);
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::Cancelled)
        );

        let cancelled = AtomicBool::new(false);
        let mut mid = scripted(
            vec![
                ScriptedStep::Chunk(stream_delta(1, "\"alpha\"")),
                ScriptedStep::Eof,
            ],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        match mid.next().await.expect("first delta") {
            Some(ChatStreamItem::Delta(text)) => assert_eq!(text, "alpha"),
            _ => panic!("expected the first delta"),
        }
        cancelled.store(true, Ordering::Release);
        assert_eq!(mid.next().await.err(), Some(GatewayClientError::Cancelled));
        cancelled.store(false, Ordering::Release);
        assert_eq!(mid.next().await.err(), Some(GatewayClientError::Cancelled));
    }

    #[tokio::test]
    async fn stream_expired_deadline_never_publishes_after_the_boundary() {
        let cancelled = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        let mut stream = scripted(
            vec![ScriptedStep::Chunk(stream_wire()), ScriptedStep::Eof],
            sse::MAX_STREAM_BYTES as u64,
            expired,
            &cancelled,
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::DeadlineExpired)
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::DeadlineExpired)
        );
    }

    #[tokio::test]
    async fn stalled_body_cancellation_and_deadline_are_prompt() {
        let cancelled = AtomicBool::new(true);
        let mut stalled = scripted(
            vec![ScriptedStep::Pending],
            sse::MAX_STREAM_BYTES as u64,
            tokio::time::Instant::now() + Duration::from_secs(30),
            &cancelled,
        );
        let outcome = tokio::time::timeout(Duration::from_secs(1), stalled.next())
            .await
            .expect("prompt cancellation");
        assert_eq!(outcome.err(), Some(GatewayClientError::Cancelled));

        let live = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        let mut stalled = scripted(
            vec![ScriptedStep::Pending],
            sse::MAX_STREAM_BYTES as u64,
            expired,
            &live,
        );
        let outcome = tokio::time::timeout(Duration::from_secs(1), stalled.next())
            .await
            .expect("prompt deadline");
        assert_eq!(outcome.err(), Some(GatewayClientError::DeadlineExpired));
    }

    #[tokio::test]
    async fn stream_enforces_the_gateway_byte_cap() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut stream = scripted(
            vec![ScriptedStep::Chunk(stream_wire())],
            8,
            deadline,
            &cancelled,
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::BodyTooLarge)
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::BodyTooLarge)
        );
    }

    #[test]
    fn chunk_copy_is_lazy_and_only_runs_within_remaining_room() {
        let mut copies = 0usize;
        let accepted = accept_chunk(4, 4, || {
            copies += 1;
            b"data".to_vec()
        })
        .expect("exact remaining room");
        assert_eq!(accepted, b"data");
        assert_eq!(copies, 1);

        let accepted: Vec<u8> =
            accept_chunk(0, 0, Vec::new).expect("zero length at exhausted room");
        assert!(accepted.is_empty());

        let mut copies = 0usize;
        let refused = accept_chunk(1, 0, || {
            copies += 1;
            Vec::<u8>::new()
        });
        assert_eq!(refused, Err(GatewayClientError::BodyTooLarge));
        assert_eq!(copies, 0, "no application copy may run over the cap");
    }

    #[tokio::test]
    async fn scripted_read_chunk_checks_the_remaining_budget_exactly() {
        let mut source = ChatSource::Scripted(
            vec![
                ScriptedStep::Chunk(b"12345".to_vec()),
                ScriptedStep::Empty,
                ScriptedStep::Eof,
            ]
            .into(),
        );
        assert_eq!(
            source.read_chunk(4).await,
            Err(GatewayClientError::BodyTooLarge)
        );
        assert_eq!(source.read_chunk(0).await, Ok(Some(Vec::new())));
        assert_eq!(source.read_chunk(0).await, Ok(None));
    }

    #[tokio::test]
    async fn stream_checks_aggregate_remaining_room_not_a_fresh_cap() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let wire = stream_wire();
        let split = wire.len() / 2;
        let first = wire[..split].to_vec();
        let second = wire[split..].to_vec();
        let exact = u64::try_from(wire.len()).expect("bounded fixture");

        let mut accepted = scripted(
            vec![
                ScriptedStep::Chunk(first.clone()),
                ScriptedStep::Chunk(second.clone()),
                // A zero-length fragment at exactly exhausted room is still
                // progress, not an over-cap read or EOF.
                ScriptedStep::Empty,
                ScriptedStep::Eof,
            ],
            exact,
            deadline,
            &cancelled,
        );
        let (deltas, completions) = drain(&mut accepted).await;
        assert_eq!(deltas, ["alpha", "beta"]);
        assert_eq!(completions, 1);

        // The second chunk alone is below a fresh per-read cap; only the
        // aggregate remaining room can refuse it.
        assert!(u64::try_from(second.len()).expect("bounded fixture") < exact);
        let mut over = scripted(
            vec![
                ScriptedStep::Chunk(first),
                ScriptedStep::Chunk(second),
                ScriptedStep::Eof,
            ],
            exact - 1,
            deadline,
            &cancelled,
        );
        assert_eq!(
            stream_error(&mut over).await,
            GatewayClientError::BodyTooLarge
        );
    }

    #[tokio::test]
    async fn empty_eof_without_records_is_invalid_not_success() {
        let cancelled = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut stream = scripted(
            vec![ScriptedStep::Empty, ScriptedStep::Eof],
            sse::MAX_STREAM_BYTES as u64,
            deadline,
            &cancelled,
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );
        assert_eq!(
            stream.next().await.err(),
            Some(GatewayClientError::InvalidStream)
        );
    }

    #[tokio::test]
    async fn cancellation_poll_reports_without_body_work() {
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            poll_cancel(
                tokio::time::Instant::now() + Duration::from_secs(30),
                &cancelled
            )
            .await,
            GatewayClientError::Cancelled
        );

        let live = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        assert_eq!(
            poll_cancel(expired, &live).await,
            GatewayClientError::DeadlineExpired
        );
    }

    /// Autoref specialization: the inherent method exists only when `T`, not
    /// the probe wrapper, implements `Debug`.
    struct DebugProbe<T>(std::marker::PhantomData<T>);

    trait DebugFallback {
        fn implements_debug(&self) -> bool {
            false
        }
    }

    impl<T> DebugFallback for &DebugProbe<T> {}

    impl<T: std::fmt::Debug> DebugProbe<T> {
        fn implements_debug(&self) -> bool {
            true
        }
    }

    #[test]
    fn chat_body_and_stream_never_render_prompt_text_through_debug() {
        assert!(!(&DebugProbe::<GatewayChatBody>(std::marker::PhantomData)).implements_debug());
        assert!(
            !(&DebugProbe::<GatewayChatStream<'static>>(std::marker::PhantomData))
                .implements_debug()
        );
    }

    // -----------------------------------------------------------------------
    // Committed replay read
    // -----------------------------------------------------------------------

    /// Exact committed suffix served for `after=0`.
    fn replay_zero_wire() -> Vec<u8> {
        stream_wire()
    }

    /// Exact committed suffix served for `after=1`: delta 2, terminal, `[DONE]`.
    fn replay_one_wire() -> Vec<u8> {
        let mut bytes = stream_delta(2, "\"beta\"");
        bytes.extend_from_slice(STREAM_TERMINAL_AND_DONE.as_bytes());
        bytes
    }

    /// Exact committed suffix served for `after=2`: terminal, `[DONE]`.
    fn replay_two_wire() -> Vec<u8> {
        STREAM_TERMINAL_AND_DONE.as_bytes().to_vec()
    }

    fn replay_cursor_digit_probe() -> [(&'static str, sse::ReplayCursor); 4] {
        [
            ("0", sse::ReplayCursor::Zero),
            ("1", sse::ReplayCursor::One),
            ("2", sse::ReplayCursor::Two),
            ("3", sse::ReplayCursor::Three),
        ]
    }

    fn replay_source(steps: Vec<ScriptedStep>) -> ChatSource {
        ChatSource::Scripted(steps.into())
    }

    async fn collect_replay(
        cursor: sse::ReplayCursor,
        limit: u64,
        steps: Vec<ScriptedStep>,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<sse::ReplaySuffix, GatewayClientError> {
        read_replay_body(replay_source(steps), cursor, limit, deadline, cancelled).await
    }

    #[test]
    fn replay_cursor_digits_are_closed_and_exact() {
        for (digit, cursor) in replay_cursor_digit_probe() {
            assert_eq!(replay_cursor_digit(cursor), digit);
            assert_eq!(
                sse::ReplayCursor::from_route_digit(digit.as_bytes()[0]),
                Some(cursor)
            );
        }
    }

    #[test]
    fn replay_request_shape_is_exact_for_every_cursor() {
        let id = InferenceRequestId::parse(REQUEST_ID).expect("canonical request id");
        let base = format!(
            "https://kelp-gateway.test:19443/desktop/v1/inference/chat/{REQUEST_ID}/events"
        );
        for (digit, cursor) in replay_cursor_digit_probe() {
            let request = build_replay_request(TOKEN, &id, cursor).expect("replay request");
            assert_eq!(request.method(), Method::GET);
            assert_eq!(request.url().as_str(), format!("{base}?after={digit}"));
            assert!(request.url().fragment().is_none());
            let pairs: Vec<(String, String)> = request
                .url()
                .query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
            assert_eq!(pairs, [(String::from("after"), String::from(digit))]);
            assert!(request.body().is_none());

            let authorization = request.headers().get(AUTHORIZATION).expect("authorization");
            assert_eq!(
                authorization.to_str().expect("ASCII"),
                format!("Bearer {TOKEN}")
            );
            assert!(authorization.is_sensitive());
            assert!(request.headers().get(CONTENT_TYPE).is_none());
            assert!(request.headers().get(CONTENT_LENGTH).is_none());
            assert!(request
                .headers()
                .get(HeaderName::from_static("idempotency-key"))
                .is_none());

            let mut names: Vec<&str> = request.headers().keys().map(HeaderName::as_str).collect();
            names.sort_unstable();
            assert_eq!(names, ["authorization"]);
        }
    }

    #[test]
    fn replay_request_rejects_noncanonical_ids_before_any_url() {
        for raw in [
            "",
            "0F8FAD5B-D9CB-469F-A165-70867728950E",
            "../events",
            "0f8fad5b-d9cb-169f-a165-70867728950e",
            "0f8fad5b-d9cb-469f-a165-70867728950e/events",
        ] {
            assert!(InferenceRequestId::parse(raw).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn replay_refusals_are_endpoint_scoped_and_never_duplicate() {
        for status in [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED] {
            assert_eq!(
                parse_replay_refusal(status, b"not-json"),
                Err(GatewayClientError::SurfaceMismatch)
            );
            assert_eq!(
                parse_replay_refusal(status, br#"{"code":"invalid_request"}"#),
                Err(GatewayClientError::SurfaceMismatch)
            );
        }

        for (status, body, expected) in [
            (
                StatusCode::BAD_REQUEST,
                br#"{"code":"invalid_request"}"#.as_slice(),
                GatewayRefusal::InvalidRequest,
            ),
            (
                StatusCode::UNAUTHORIZED,
                br#"{"code":"invalid_token"}"#.as_slice(),
                GatewayRefusal::InvalidToken,
            ),
            (
                StatusCode::UNAUTHORIZED,
                br#"{"code":"session_expired"}"#.as_slice(),
                GatewayRefusal::SessionExpired,
            ),
            (
                StatusCode::CONFLICT,
                br#"{"code":"request_conflict"}"#.as_slice(),
                GatewayRefusal::Conflict,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                br#"{"code":"service_unavailable"}"#.as_slice(),
                GatewayRefusal::ServiceUnavailable,
            ),
        ] {
            assert_eq!(parse_replay_refusal(status, body), Ok(expected));
        }

        // A duplicate status document is inference-only and is never a replay
        // refusal.
        assert_eq!(
            parse_replay_refusal(
                StatusCode::CONFLICT,
                br#"{"code":"request_conflict","status":"reserved"}"#,
            ),
            Err(GatewayClientError::Wire(
                GatewayWireError::UnsupportedRefusal
            ))
        );

        for (status, body) in [
            (
                StatusCode::FORBIDDEN,
                br#"{"code":"preview_not_enabled"}"#.as_slice(),
            ),
            (
                StatusCode::FORBIDDEN,
                br#"{"code":"preview_expired"}"#.as_slice(),
            ),
            (
                StatusCode::FORBIDDEN,
                br#"{"code":"consent_required"}"#.as_slice(),
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                br#"{"code":"temporarily_limited"}"#.as_slice(),
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                br#"{"code":"service_paused"}"#.as_slice(),
            ),
            (
                StatusCode::CONFLICT,
                br#"{"code":"revocation_denied"}"#.as_slice(),
            ),
        ] {
            assert!(
                matches!(
                    parse_replay_refusal(status, body),
                    Err(GatewayClientError::Wire(_))
                ),
                "{status} accepted a non-replay refusal"
            );
        }
    }

    #[test]
    fn replay_framing_is_chunked_event_stream_only() {
        let stream_headers = headers(&[
            ("content-type", "text/event-stream"),
            ("transfer-encoding", "chunked"),
        ]);
        assert_eq!(
            check_gateway_response(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &stream_headers,
                GatewayResponseKind::Stream,
            ),
            Ok(CheckedGatewayResponse::StreamChunked {
                limit: sse::MAX_STREAM_BYTES as u64
            })
        );
        assert_eq!(
            check_gateway_response(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &json_headers("2"),
                GatewayResponseKind::Stream,
            ),
            Err(GatewayResponseError::UnexpectedContentType)
        );
        let fixed = headers(&[
            ("content-type", "text/event-stream"),
            ("content-length", "10"),
        ]);
        assert_eq!(
            check_gateway_response(
                reqwest::Version::HTTP_11,
                StatusCode::OK,
                &fixed,
                GatewayResponseKind::Stream,
            ),
            Err(GatewayResponseError::StreamContentLength)
        );
    }

    #[tokio::test]
    async fn replay_returns_the_exact_suffix_only_after_clean_eof() {
        let live = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        for (cursor, body, expected) in [
            (
                sse::ReplayCursor::Zero,
                replay_zero_wire(),
                vec![(1u8, String::from("alpha")), (2u8, String::from("beta"))],
            ),
            (
                sse::ReplayCursor::One,
                replay_one_wire(),
                vec![(2u8, String::from("beta"))],
            ),
            (sse::ReplayCursor::Two, replay_two_wire(), vec![]),
        ] {
            let suffix = collect_replay(
                cursor,
                sse::MAX_STREAM_BYTES as u64,
                vec![ScriptedStep::Chunk(body), ScriptedStep::Eof],
                deadline,
                &live,
            )
            .await
            .expect("clean replay");
            assert_eq!(suffix.cursor(), cursor);
            assert_eq!(suffix.deltas(), expected.as_slice());
            assert!(!suffix.is_empty());
        }

        // `after=3` accepts only the exact empty body after a clean end of body.
        let suffix = collect_replay(
            sse::ReplayCursor::Three,
            sse::MAX_STREAM_BYTES as u64,
            vec![ScriptedStep::Empty, ScriptedStep::Eof],
            deadline,
            &live,
        )
        .await
        .expect("empty replay");
        assert_eq!(suffix.cursor(), sse::ReplayCursor::Three);
        assert!(suffix.deltas().is_empty());
        assert!(suffix.is_empty());

        for body in [b" ".as_slice(), b"\n", b"data: [DONE]\n\n"] {
            let outcome = collect_replay(
                sse::ReplayCursor::Three,
                sse::MAX_STREAM_BYTES as u64,
                vec![ScriptedStep::Chunk(body.to_vec()), ScriptedStep::Eof],
                deadline,
                &live,
            )
            .await;
            assert_eq!(outcome.err(), Some(GatewayClientError::InvalidStream));
        }
    }

    #[tokio::test]
    async fn replay_rejects_truncation_trailing_and_invalid_records() {
        let live = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let wire = replay_zero_wire();

        for end in [0usize, 1, wire.len() / 2, wire.len() - 1] {
            let outcome = collect_replay(
                sse::ReplayCursor::Zero,
                sse::MAX_STREAM_BYTES as u64,
                vec![ScriptedStep::Chunk(wire[..end].to_vec()), ScriptedStep::Eof],
                deadline,
                &live,
            )
            .await;
            assert_eq!(
                outcome.err(),
                Some(GatewayClientError::InvalidStream),
                "prefix {end}"
            );
        }

        let mut trailing = wire.clone();
        trailing.extend_from_slice(b"x");
        for steps in [
            vec![ScriptedStep::Chunk(trailing), ScriptedStep::Eof],
            vec![
                ScriptedStep::Chunk(wire.clone()),
                ScriptedStep::Chunk(b"x".to_vec()),
            ],
        ] {
            let outcome = collect_replay(
                sse::ReplayCursor::Zero,
                sse::MAX_STREAM_BYTES as u64,
                steps,
                deadline,
                &live,
            )
            .await;
            assert_eq!(outcome.err(), Some(GatewayClientError::InvalidStream));
        }

        let malformed = String::from_utf8(wire.clone())
            .expect("ASCII")
            .replace('\n', "\r\n");
        let outcome = collect_replay(
            sse::ReplayCursor::Zero,
            sse::MAX_STREAM_BYTES as u64,
            vec![
                ScriptedStep::Chunk(malformed.into_bytes()),
                ScriptedStep::Eof,
            ],
            deadline,
            &live,
        )
        .await;
        assert_eq!(outcome.err(), Some(GatewayClientError::InvalidStream));
    }

    #[tokio::test]
    async fn replay_treats_empty_chunks_as_progress_not_eof() {
        let live = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);

        let suffix = collect_replay(
            sse::ReplayCursor::Zero,
            sse::MAX_STREAM_BYTES as u64,
            vec![
                ScriptedStep::Empty,
                ScriptedStep::Chunk(replay_zero_wire()),
                ScriptedStep::Empty,
                ScriptedStep::Eof,
            ],
            deadline,
            &live,
        )
        .await
        .expect("empty chunks are progress");
        assert_eq!(
            suffix.deltas(),
            [(1u8, String::from("alpha")), (2u8, String::from("beta"))]
        );

        // An empty chunk alone is not a successful `after=0` suffix; exhaustion
        // is the clean end of body and the empty accumulated body is refused.
        let outcome = collect_replay(
            sse::ReplayCursor::Zero,
            sse::MAX_STREAM_BYTES as u64,
            vec![ScriptedStep::Empty],
            deadline,
            &live,
        )
        .await;
        assert_eq!(outcome.err(), Some(GatewayClientError::InvalidStream));
    }

    #[tokio::test]
    async fn replay_enforces_the_chunked_cap_exactly() {
        let live = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let outcome = collect_replay(
            sse::ReplayCursor::Zero,
            8,
            vec![ScriptedStep::Chunk(replay_zero_wire()), ScriptedStep::Eof],
            deadline,
            &live,
        )
        .await;
        assert_eq!(outcome.err(), Some(GatewayClientError::BodyTooLarge));

        let wire = replay_zero_wire();
        let exact = u64::try_from(wire.len()).expect("bounded fixture");
        let suffix = collect_replay(
            sse::ReplayCursor::Zero,
            exact,
            vec![ScriptedStep::Chunk(wire), ScriptedStep::Eof],
            deadline,
            &live,
        )
        .await
        .expect("exact cap accepted");
        assert_eq!(suffix.deltas().len(), 2);
    }

    #[tokio::test]
    async fn replay_checks_aggregate_remaining_room_not_a_fresh_cap() {
        let live = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let wire = replay_zero_wire();
        let split = wire.len() / 2;
        let first = wire[..split].to_vec();
        let second = wire[split..].to_vec();
        let exact = u64::try_from(wire.len()).expect("bounded fixture");

        let suffix = collect_replay(
            sse::ReplayCursor::Zero,
            exact,
            vec![
                ScriptedStep::Chunk(first.clone()),
                ScriptedStep::Chunk(second.clone()),
                ScriptedStep::Empty,
                ScriptedStep::Eof,
            ],
            deadline,
            &live,
        )
        .await
        .expect("exact aggregate room");
        assert_eq!(suffix.deltas().len(), 2);

        // The second chunk alone is below a fresh per-read cap; only the
        // aggregate remaining room can refuse it.
        assert!(u64::try_from(second.len()).expect("bounded fixture") < exact);
        let outcome = collect_replay(
            sse::ReplayCursor::Zero,
            exact - 1,
            vec![ScriptedStep::Chunk(first), ScriptedStep::Chunk(second)],
            deadline,
            &live,
        )
        .await;
        assert_eq!(outcome.err(), Some(GatewayClientError::BodyTooLarge));

        // A zero ceiling still admits an empty body and its clean end.
        let suffix = collect_replay(
            sse::ReplayCursor::Three,
            0,
            vec![ScriptedStep::Empty, ScriptedStep::Eof],
            deadline,
            &live,
        )
        .await
        .expect("zero ceiling admits the empty body");
        assert!(suffix.is_empty());
    }

    #[tokio::test]
    async fn replay_cancellation_and_deadline_are_prompt_without_sockets() {
        let cancelled = AtomicBool::new(true);
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            collect_replay(
                sse::ReplayCursor::Zero,
                sse::MAX_STREAM_BYTES as u64,
                vec![ScriptedStep::Pending],
                tokio::time::Instant::now() + Duration::from_secs(30),
                &cancelled,
            ),
        )
        .await
        .expect("prompt cancellation");
        assert_eq!(outcome.err(), Some(GatewayClientError::Cancelled));

        let live = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            collect_replay(
                sse::ReplayCursor::Zero,
                sse::MAX_STREAM_BYTES as u64,
                vec![ScriptedStep::Pending],
                expired,
                &live,
            ),
        )
        .await
        .expect("prompt deadline");
        assert_eq!(outcome.err(), Some(GatewayClientError::DeadlineExpired));
    }

    #[tokio::test]
    async fn replay_open_cancellation_and_deadline_are_prompt_without_sockets() {
        let cancelled = AtomicBool::new(true);
        let pending = std::future::pending::<Result<(), GatewayClientError>>();
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            await_cancellable(
                pending,
                tokio::time::Instant::now() + Duration::from_secs(30),
                &cancelled,
            ),
        )
        .await
        .expect("prompt open cancellation");
        assert_eq!(outcome.err(), Some(GatewayClientError::Cancelled));

        let live = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        let pending = std::future::pending::<Result<(), GatewayClientError>>();
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            await_cancellable(pending, expired, &live),
        )
        .await
        .expect("prompt open deadline");
        assert_eq!(outcome.err(), Some(GatewayClientError::DeadlineExpired));
    }

    #[tokio::test]
    async fn replay_body_read_error_is_unreadable_body() {
        let live = AtomicBool::new(false);
        let outcome = collect_replay(
            sse::ReplayCursor::Zero,
            sse::MAX_STREAM_BYTES as u64,
            vec![ScriptedStep::Error],
            tokio::time::Instant::now() + Duration::from_secs(30),
            &live,
        )
        .await;
        assert_eq!(outcome.err(), Some(GatewayClientError::UnreadableBody));
    }

    #[allow(dead_code)]
    async fn replay_signature_probe(
        session: &GatewaySession,
        request_id: &InferenceRequestId,
        cursor: sse::ReplayCursor,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<sse::ReplaySuffix, GatewayClientError> {
        session
            .replay(request_id, cursor, deadline, cancelled)
            .await
    }

    #[test]
    fn replay_outcome_is_a_suffix_not_a_live_completion_proof() {
        assert_ne!(
            std::any::type_name::<sse::ReplaySuffix>(),
            std::any::type_name::<CompletedStream>()
        );
    }

    // -----------------------------------------------------------------------
    // Private route helpers for a pinned inert fixture caller
    // -----------------------------------------------------------------------

    /// Compile-time never-valid inert fixture bearer.
    ///
    /// It is graphic ASCII of the reviewed bound, so the bearer builder accepts
    /// it, but it is not a signed access token for the issuer or gateway and it
    /// is never transmitted here.
    const INERT_FIXTURE_BEARER: &str = "inert.fixture.never-valid.bearer";

    fn fixture_components() -> (
        Arc<QualificationProfile>,
        PolicyVersion,
        RevocationOperation,
        GatewayGeneration,
        InferenceRequestId,
    ) {
        (
            synthetic_profile(),
            PolicyVersion::parse(VERSION).expect("synthetic version"),
            RevocationOperation::parse(OPERATION).expect("synthetic operation"),
            GatewayGeneration::parse(GENERATION).expect("synthetic generation"),
            InferenceRequestId::parse(REQUEST_ID).expect("synthetic request id"),
        )
    }

    fn assert_fixture_authorization(request: &reqwest::Request) {
        let authorization = request.headers().get(AUTHORIZATION).expect("authorization");
        let expected = format!("Bearer {INERT_FIXTURE_BEARER}");
        assert_eq!(authorization.to_str().expect("ASCII"), expected.as_str());
        assert!(authorization.is_sensitive());
    }

    fn sorted_header_names(request: &reqwest::Request) -> Vec<&str> {
        let mut names: Vec<&str> = request.headers().keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn inert_fixture_bearer_is_graphic_ascii_but_never_a_signed_token() {
        let value = bearer_header(INERT_FIXTURE_BEARER).expect("graphic ASCII fixture");
        assert_eq!(
            value.to_str().expect("ASCII"),
            format!("Bearer {INERT_FIXTURE_BEARER}").as_str()
        );
        assert!(value.is_sensitive());
    }

    #[test]
    fn bootstrap_route_request_is_fixed_for_an_inert_bearer() {
        let (profile, ..) = fixture_components();
        let request =
            build_bootstrap_request(profile.as_ref(), INERT_FIXTURE_BEARER).expect("bootstrap");
        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.url().as_str(),
            "https://kelp-gateway.test:19443/desktop/v1/session"
        );
        assert!(request.url().query().is_none());
        assert!(request.url().fragment().is_none());
        assert_fixture_authorization(&request);
        assert_eq!(
            request
                .headers()
                .get(CONTENT_LENGTH)
                .expect("length")
                .to_str()
                .expect("ASCII"),
            EMPTY_LENGTH
        );
        assert!(request.headers().get(CONTENT_TYPE).is_none());
        assert_eq!(body_of(&request), Some(&b""[..]));
        assert_eq!(
            sorted_header_names(&request),
            ["authorization", "content-length"]
        );
    }

    #[test]
    fn access_route_request_is_fixed_for_an_inert_bearer() {
        let (profile, ..) = fixture_components();
        let request =
            build_access_request(profile.as_ref(), INERT_FIXTURE_BEARER).expect("access request");
        assert_eq!(request.method(), Method::GET);
        assert_eq!(
            request.url().as_str(),
            "https://kelp-gateway.test:19443/desktop/v1/access"
        );
        assert!(request.url().query().is_none());
        assert!(request.url().fragment().is_none());
        assert_fixture_authorization(&request);
        assert!(request.body().is_none());
        assert!(request.headers().get(CONTENT_TYPE).is_none());
        assert!(request.headers().get(CONTENT_LENGTH).is_none());
        assert_eq!(sorted_header_names(&request), ["authorization"]);
    }

    #[test]
    fn consent_route_request_is_fixed_for_an_inert_bearer() {
        let (profile, version, ..) = fixture_components();
        let request = build_consent_request(profile.as_ref(), INERT_FIXTURE_BEARER, &version)
            .expect("consent request");
        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.url().as_str(),
            "https://kelp-gateway.test:19443/desktop/v1/consent/text"
        );
        assert!(request.url().query().is_none());
        assert!(request.url().fragment().is_none());
        assert_fixture_authorization(&request);
        assert_eq!(
            request.headers().get(CONTENT_TYPE).expect("content type"),
            JSON_MEDIA_TYPE
        );
        let body = body_of(&request).expect("body");
        assert_eq!(body, br#"{"policy_version":"kelp-text-2026-11-30"}"#);
        assert_eq!(
            request
                .headers()
                .get(CONTENT_LENGTH)
                .expect("length")
                .to_str()
                .expect("ASCII"),
            body.len().to_string().as_str()
        );
        assert_eq!(
            sorted_header_names(&request),
            ["authorization", "content-length", "content-type"]
        );
    }

    #[test]
    fn revoke_route_request_is_fixed_for_an_inert_bearer() {
        let (profile, _, operation, generation, _) = fixture_components();
        let request = build_revoke_request(
            profile.as_ref(),
            INERT_FIXTURE_BEARER,
            &operation,
            &generation,
        )
        .expect("revoke request");
        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.url().as_str(),
            "https://kelp-gateway.test:19443/desktop/v1/session/revoke"
        );
        assert!(request.url().query().is_none());
        assert!(request.url().fragment().is_none());
        assert_fixture_authorization(&request);
        let body = body_of(&request).expect("body");
        assert_eq!(
            body,
            br#"{"operation_id":"11111111-2222-4333-8444-555555555555","expected_generation":"01234567-89ab-4cde-8f01-23456789abcd"}"#
        );
        assert_eq!(
            request
                .headers()
                .get(CONTENT_LENGTH)
                .expect("length")
                .to_str()
                .expect("ASCII"),
            body.len().to_string().as_str()
        );
        assert_eq!(
            sorted_header_names(&request),
            ["authorization", "content-length", "content-type"]
        );
    }

    #[test]
    fn route_request_builders_refuse_an_invalid_bearer_before_any_exchange() {
        let (profile, version, operation, generation, request_id) = fixture_components();
        let body =
            GatewayChatBody::from_provider_request(PROVIDER_BODY.as_bytes()).expect("projected");
        for bearer in ["", "tökén", "two words", "line\nbreak", "tab\there"] {
            assert_eq!(
                build_bootstrap_request(profile.as_ref(), bearer).err(),
                Some(GatewayClientError::InvalidBearer),
                "{bearer:?}"
            );
            assert_eq!(
                build_access_request(profile.as_ref(), bearer).err(),
                Some(GatewayClientError::InvalidBearer),
                "{bearer:?}"
            );
            assert_eq!(
                build_consent_request(profile.as_ref(), bearer, &version).err(),
                Some(GatewayClientError::InvalidBearer),
                "{bearer:?}"
            );
            assert_eq!(
                build_revoke_request(profile.as_ref(), bearer, &operation, &generation).err(),
                Some(GatewayClientError::InvalidBearer),
                "{bearer:?}"
            );
            assert_eq!(
                build_inference_request(profile.as_ref(), bearer, &request_id, &body).err(),
                Some(GatewayClientError::InvalidBearer),
                "{bearer:?}"
            );
            assert_eq!(
                build_replay_request(bearer, &request_id, ReplayCursor::Zero).err(),
                Some(GatewayClientError::InvalidBearer),
                "{bearer:?}"
            );
        }
    }

    /// Exercise every route helper up to its pre-send bearer check with the
    /// inert fixture profile and bearer, so no socket or resolver is touched.
    #[tokio::test]
    async fn route_helpers_refuse_an_invalid_bearer_before_any_send() {
        let (profile, version, operation, generation, request_id) = fixture_components();
        let live = AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let guard = Guard::new(deadline, &live);
        let expected = Some(GatewayClientError::InvalidBearer);

        assert_eq!(
            bootstrap_binding(profile.as_ref(), "", &guard).await.err(),
            expected
        );
        assert_eq!(
            read_access_status(profile.as_ref(), "tökén", &guard)
                .await
                .err(),
            expected
        );
        assert_eq!(
            record_text_consent(profile.as_ref(), "two words", &version, &guard)
                .await
                .err(),
            expected
        );
        assert_eq!(
            submit_revocation(profile.as_ref(), "", &operation, &generation, &guard)
                .await
                .err(),
            expected
        );
        let body =
            GatewayChatBody::from_provider_request(PROVIDER_BODY.as_bytes()).expect("projected");
        assert_eq!(
            open_chat_stream(profile.as_ref(), "", &request_id, body, &guard)
                .await
                .err(),
            expected
        );
        assert_eq!(
            read_replay_suffix(
                profile.as_ref(),
                "",
                &request_id,
                ReplayCursor::Zero,
                &guard
            )
            .await
            .err(),
            expected
        );
    }

    /// Exercise every route helper up to its pre-send deadline check with the
    /// inert fixture, so the request is built but never executed.
    #[tokio::test]
    async fn route_helpers_stop_at_the_expired_deadline_without_a_socket() {
        let (profile, version, operation, generation, request_id) = fixture_components();
        let live = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        let guard = Guard::new(expired, &live);

        assert_eq!(
            bootstrap_binding(profile.as_ref(), INERT_FIXTURE_BEARER, &guard)
                .await
                .err(),
            Some(GatewayClientError::DeadlineExpired)
        );
        assert_eq!(
            read_access_status(profile.as_ref(), INERT_FIXTURE_BEARER, &guard)
                .await
                .err(),
            Some(GatewayClientError::DeadlineExpired)
        );
        assert_eq!(
            record_text_consent(profile.as_ref(), INERT_FIXTURE_BEARER, &version, &guard)
                .await
                .err(),
            Some(GatewayClientError::DeadlineExpired)
        );
        // Revoke maps every post-build ambiguity to `Unconfirmed`, including a
        // deadline observed before the send.
        assert_eq!(
            submit_revocation(
                profile.as_ref(),
                INERT_FIXTURE_BEARER,
                &operation,
                &generation,
                &guard
            )
            .await
            .err(),
            Some(GatewayClientError::Unconfirmed)
        );
        let body =
            GatewayChatBody::from_provider_request(PROVIDER_BODY.as_bytes()).expect("projected");
        assert_eq!(
            open_chat_stream(
                profile.as_ref(),
                INERT_FIXTURE_BEARER,
                &request_id,
                body,
                &guard
            )
            .await
            .err(),
            Some(GatewayClientError::DeadlineExpired)
        );
        assert_eq!(
            read_replay_suffix(
                profile.as_ref(),
                INERT_FIXTURE_BEARER,
                &request_id,
                ReplayCursor::Zero,
                &guard
            )
            .await
            .err(),
            Some(GatewayClientError::DeadlineExpired)
        );
    }

    // These probes are never called. They fail to compile if a private route
    // helper changes its fixed input shape or stops returning the exact public
    // API type the product wrapper publishes.
    #[allow(dead_code)]
    async fn bootstrap_binding_helper_probe<'a>(
        profile: &QualificationProfile,
        bearer: &str,
        guard: &Guard<'a>,
    ) -> Result<GatewayBootstrap, GatewayClientError> {
        bootstrap_binding(profile, bearer, guard).await
    }

    #[allow(dead_code)]
    async fn access_helper_probe<'a>(
        profile: &QualificationProfile,
        bearer: &str,
        guard: &Guard<'a>,
    ) -> Result<GatewayAccess, GatewayClientError> {
        read_access_status(profile, bearer, guard).await
    }

    #[allow(dead_code)]
    async fn consent_helper_probe<'a>(
        profile: &QualificationProfile,
        bearer: &str,
        version: &PolicyVersion,
        guard: &Guard<'a>,
    ) -> Result<GatewayConsent, GatewayClientError> {
        record_text_consent(profile, bearer, version, guard).await
    }

    #[allow(dead_code)]
    async fn revoke_helper_probe<'a>(
        profile: &QualificationProfile,
        bearer: &str,
        operation: &RevocationOperation,
        generation: &GatewayGeneration,
        guard: &Guard<'a>,
    ) -> Result<GatewayRevoke, GatewayClientError> {
        submit_revocation(profile, bearer, operation, generation, guard).await
    }

    #[allow(dead_code)]
    async fn chat_helper_probe<'a>(
        profile: &'a QualificationProfile,
        bearer: &str,
        request_id: &InferenceRequestId,
        body: GatewayChatBody,
        guard: &Guard<'a>,
    ) -> Result<GatewayChatStream<'a>, GatewayClientError> {
        open_chat_stream(profile, bearer, request_id, body, guard).await
    }

    #[allow(dead_code)]
    async fn replay_helper_probe(
        profile: &QualificationProfile,
        bearer: &str,
        request_id: &InferenceRequestId,
        cursor: ReplayCursor,
        guard: &Guard<'_>,
    ) -> Result<ReplaySuffix, GatewayClientError> {
        read_replay_suffix(profile, bearer, request_id, cursor, guard).await
    }
}
