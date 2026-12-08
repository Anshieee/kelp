//! Typed, fixed-shape issuer transport for the local qualification slice.
//!
//! This module is the only place that sends an issuer request. It is a private
//! child of the `profile` module, so it can use that module's private fixed
//! `build_request` helper and private pinned `reqwest::Client`, but it exposes
//! neither: callers of this module cannot supply a `Method`, URL, `Host`,
//! header, or `Request`, and there is no generic send helper.
//!
//! # Flow
//!
//! 1. [`prepare_issuer`] performs exactly two `GET` requests, to the profile's
//!    `FixedEndpoint::IssuerDiscovery` and `FixedEndpoint::IssuerJwks`, under
//!    the profile's CA-only client. Each response must be HTTP `200`,
//!    non-redirected, single `Content-Type: application/json` (optionally
//!    `charset=utf-8`), decoded (no `Content-Encoding`), unambiguously framed,
//!    and at most 64 KiB. The bodies are validated by the pure
//!    [`crate::local_qualification::issuer_wire`] validators; the one eligible
//!    JWKS public key must then equal the profile's `kid`, modulus, and
//!    exponent exactly. A key is never selected by a token `kid`, and an
//!    unknown or mismatched key is refused without a refetch.
//! 2. The successful result is an opaque [`PreparedIssuer`] typestate. Only
//!    that value can exchange, and only by consuming itself together with the
//!    reviewed [`qualification_attempt::CodeExchange`]. It sends exactly one
//!    fixed form `POST` to the profile's `FixedEndpoint::IssuerToken` with
//!    `grant_type=authorization_code`, the pinned public `client_id`, the
//!    callback code, the retained PKCE verifier, and the exact listened
//!    redirect URI. There is no client secret, no scope, no refresh grant, no
//!    override, and no retry.
//! 3. The response envelope is parsed by the pure wire parser and the coupled
//!    token pair is verified with the frozen
//!    [`qualification_token_profile::verify_pair`] using the exchange nonce and
//!    the real UTC epoch. Only an accepted pair yields
//!    [`VerifiedIssuerSession`], which retains the verified identity and the
//!    access bearer in a [`Zeroizing`] buffer. The ID token is dropped
//!    immediately after verification.
//!
//! No gateway call, account installation, durable write, or refresh flow
//! exists here.
//!
//! # Deadline and cancellation
//!
//! Every send takes a trusted absolute monotonic deadline
//! (`tokio::time::Instant`) and a one-way cancellation flag. The flag is read
//! before a request is sent and again after the response body is read, before
//! any verified value is published. The whole send-and-read future is bounded
//! by the deadline with `tokio::time::timeout_at`. A request already on the
//! wire cannot be unsent: cancellation observed after completion discards the
//! response and never installs a session. The caller must pass its outer
//! deadline for each phase; this module never invents or extends one.
//!
//! # Custody
//!
//! The form is built in a [`Zeroizing`] buffer and then moved into the HTTP
//! stack; received bodies are accumulated in preallocated zeroizing buffers.
//! [`VerifiedIssuerSession`] and [`PreparedIssuer`] implement neither `Debug`,
//! `Clone`, nor `Serialize`; no error variant carries a URL, status line, body,
//! token, claim, nonce, verifier, or code. The form handed to `reqwest`
//! and any buffers owned by the HTTP stack cannot be wiped from here; that
//! limitation is inherent to using an external HTTP client.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use qualification_attempt::CodeExchange;
use qualification_token_profile::{verify_pair, TokenError, VerifiedPair};
use reqwest::header::{
    HeaderMap, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, TRANSFER_ENCODING,
};
use reqwest::StatusCode;
use zeroize::Zeroizing;

use super::{FixedEndpoint, ProfileError, QualificationProfile};
use crate::local_qualification::issuer_wire::{self, EligibleKey, IssuerWireError, MAX_WIRE_BYTES};

/// Fixed JSON media type accepted for an issuer document.
const JSON_MEDIA_TYPE: &str = "application/json";
/// Fixed form media type sent on the one token POST.
const FORM_MEDIA_TYPE: &str = "application/x-www-form-urlencoded";
/// Exact form field order and grant. The `client_id` value is the frozen
/// public constant, never a caller value.
const FORM_PREFIX: &str = "grant_type=authorization_code&client_id=";
/// Exact continue prefix for the code field.
const FORM_CODE_PREFIX: &str = "&code=";
/// Exact continue prefix for the PKCE verifier field.
const FORM_VERIFIER_PREFIX: &str = "&code_verifier=";
/// Exact continue prefix for the listened redirect URI field.
const FORM_REDIRECT_PREFIX: &str = "&redirect_uri=";

/// Uppercase hexadecimal digits for form-component percent encoding.
const HEX: &[u8; 16] = b"0123456789ABCDEF";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free refusal for the typed issuer transport.
///
/// Wrapped wire and token errors are themselves fixed and payload-free; none of
/// them, nor any variant here, carries a URL, status line, body byte, token,
/// claim, nonce, verifier, code, or identifier. Neither `Display` nor `Debug`
/// renders input content.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IssuerTransportError {
    /// The private fixed request could not be built from a reviewed constant.
    Profile(ProfileError),
    /// The absolute monotonic deadline had already elapsed.
    DeadlineExpired,
    /// The caller's one-way cancellation flag was observed set.
    Cancelled,
    /// The request could not be sent for a reason other than timeout/connect.
    TransportFailed,
    /// Establishing the TCP/TLS connection failed.
    ConnectFailed,
    /// The client's own request deadline elapsed.
    RequestTimedOut,
    /// A response body chunk could not be read.
    UnreadableBody,
    /// The response redirected, or carried a `Location` header.
    Redirected,
    /// The response status was not exactly `200`.
    UnexpectedStatus,
    /// A framing or metadata header was duplicated or malformed.
    AmbiguousHeaders,
    /// The response carried a `Content-Encoding`.
    UnsupportedEncoding,
    /// The response did not declare exactly JSON with only optional UTF-8.
    UnexpectedContentType,
    /// The declared or observed body exceeded [`MAX_WIRE_BYTES`].
    ResponseTooLarge,
    /// The observed body length disagreed with `Content-Length`.
    LengthMismatch,
    /// The discovery document was refused by the pure validator.
    Discovery(IssuerWireError),
    /// The JWKS document was refused by the pure validator.
    Jwks(IssuerWireError),
    /// The token response envelope was refused by the pure validator.
    TokenResponse(IssuerWireError),
    /// The eligible JWKS key did not equal the independent build pin.
    KeyMismatch,
    /// Coupled token verification refused the pair.
    TokenPair(TokenError),
    /// The system clock could not supply a non-negative UTC epoch.
    ClockUnavailable,
}

impl IssuerTransportError {
    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Profile(_) => "issuer_profile",
            Self::DeadlineExpired => "issuer_deadline_expired",
            Self::Cancelled => "issuer_cancelled",
            Self::TransportFailed => "issuer_transport_failed",
            Self::ConnectFailed => "issuer_connect_failed",
            Self::RequestTimedOut => "issuer_request_timed_out",
            Self::UnreadableBody => "issuer_unreadable_body",
            Self::Redirected => "issuer_redirected",
            Self::UnexpectedStatus => "issuer_unexpected_status",
            Self::AmbiguousHeaders => "issuer_ambiguous_headers",
            Self::UnsupportedEncoding => "issuer_unsupported_encoding",
            Self::UnexpectedContentType => "issuer_unexpected_content_type",
            Self::ResponseTooLarge => "issuer_response_too_large",
            Self::LengthMismatch => "issuer_length_mismatch",
            Self::Discovery(_) => "issuer_discovery_invalid",
            Self::Jwks(_) => "issuer_jwks_invalid",
            Self::TokenResponse(_) => "issuer_token_response_invalid",
            Self::KeyMismatch => "issuer_key_mismatch",
            Self::TokenPair(_) => "issuer_token_pair_invalid",
            Self::ClockUnavailable => "issuer_clock_unavailable",
        }
    }

    /// The wrapped validator's fixed code, when this variant wraps one.
    pub(crate) const fn nested_code(self) -> Option<&'static str> {
        match self {
            Self::Profile(error) => Some(error.code()),
            Self::Discovery(error) | Self::Jwks(error) | Self::TokenResponse(error) => {
                Some(error.code())
            }
            Self::TokenPair(error) => Some(error.code()),
            _ => None,
        }
    }
}

impl fmt::Display for IssuerTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for IssuerTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "IssuerTransportError({})", self.code())
    }
}

impl std::error::Error for IssuerTransportError {}

/// Map one opaque `reqwest` failure onto a fixed class.
fn map_request_error(error: &reqwest::Error) -> IssuerTransportError {
    if error.is_timeout() {
        IssuerTransportError::RequestTimedOut
    } else if error.is_connect() {
        IssuerTransportError::ConnectFailed
    } else if error.is_redirect() {
        IssuerTransportError::Redirected
    } else if error.is_body() || error.is_decode() {
        IssuerTransportError::UnreadableBody
    } else {
        IssuerTransportError::TransportFailed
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
    fn check(&self) -> Result<(), IssuerTransportError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(IssuerTransportError::Cancelled);
        }
        if tokio::time::Instant::now() >= self.deadline {
            return Err(IssuerTransportError::DeadlineExpired);
        }
        Ok(())
    }

    /// Bound one send-and-read future by the absolute deadline.
    ///
    /// The future is checked before it is polled and then raced against the
    /// deadline. Dropping it on expiry closes the in-flight connection as far
    /// as this client is concerned; a request already serialized on the wire
    /// cannot be unsent by the caller.
    async fn bounded<F>(&self, future: F) -> Result<F::Output, IssuerTransportError>
    where
        F: std::future::Future,
    {
        self.check()?;
        tokio::time::timeout_at(self.deadline, future)
            .await
            .map_err(|_| IssuerTransportError::DeadlineExpired)
    }
}

// ---------------------------------------------------------------------------
// Response policy
// ---------------------------------------------------------------------------

/// Validate one issuer document response head and return its declared length.
///
/// This is a pure function over status and headers so its refusals can be
/// tested without a socket. It accepts exactly `200`, no `Location`, no
/// `Content-Encoding`, exactly one JSON `Content-Type` with only an optional
/// UTF-8 charset, at most one well-formed `Content-Length` no larger than
/// [`MAX_WIRE_BYTES`], and at most one `chunked` transfer coding that never
/// accompanies a `Content-Length`.
fn check_json_response(
    status: StatusCode,
    headers: &HeaderMap,
) -> Result<Option<u64>, IssuerTransportError> {
    if status.is_redirection() || headers.contains_key(LOCATION) {
        return Err(IssuerTransportError::Redirected);
    }
    if status != StatusCode::OK {
        return Err(IssuerTransportError::UnexpectedStatus);
    }
    if headers.contains_key(CONTENT_ENCODING) {
        return Err(IssuerTransportError::UnsupportedEncoding);
    }

    let content_type =
        single_header(headers, CONTENT_TYPE)?.ok_or(IssuerTransportError::UnexpectedContentType)?;
    if !json_content_type(content_type) {
        return Err(IssuerTransportError::UnexpectedContentType);
    }

    let declared = match single_header(headers, CONTENT_LENGTH)? {
        Some(value) => Some(parse_content_length(value)?),
        None => None,
    };
    if let Some(length) = declared {
        if length > MAX_WIRE_BYTES as u64 {
            return Err(IssuerTransportError::ResponseTooLarge);
        }
    }

    // A chunked body is unambiguous only on its own; any other transfer coding,
    // a duplicate field, or a simultaneous `Content-Length` is refused.
    if let Some(value) = single_header(headers, TRANSFER_ENCODING)? {
        if declared.is_some() || !value.trim().eq_ignore_ascii_case("chunked") {
            return Err(IssuerTransportError::AmbiguousHeaders);
        }
    }
    Ok(declared)
}

/// Require at most one value and return it as UTF-8 text.
fn single_header(
    headers: &HeaderMap,
    name: reqwest::header::HeaderName,
) -> Result<Option<&str>, IssuerTransportError> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(IssuerTransportError::AmbiguousHeaders);
    }
    match first {
        Some(value) => value
            .to_str()
            .map(Some)
            .map_err(|_| IssuerTransportError::AmbiguousHeaders),
        None => Ok(None),
    }
}

/// Accept `application/json` with no parameters or exactly one `charset=utf-8`.
fn json_content_type(value: &str) -> bool {
    let mut parts = value.split(';');
    let media = match parts.next() {
        Some(media) => media.trim(),
        None => return false,
    };
    if !media.eq_ignore_ascii_case(JSON_MEDIA_TYPE) {
        return false;
    }

    let mut charset_seen = false;
    for parameter in parts {
        let parameter = parameter.trim();
        let (name, value) = match parameter.split_once('=') {
            Some(pair) => pair,
            None => return false,
        };
        if charset_seen || !name.trim().eq_ignore_ascii_case("charset") {
            return false;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(value);
        if !value.eq_ignore_ascii_case("utf-8") {
            return false;
        }
        charset_seen = true;
    }
    true
}

/// Parse a bounded decimal `Content-Length`.
fn parse_content_length(value: &str) -> Result<u64, IssuerTransportError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(IssuerTransportError::AmbiguousHeaders);
    }
    value
        .parse::<u64>()
        .map_err(|_| IssuerTransportError::AmbiguousHeaders)
}

/// Append one chunk under the wire bound, refusing growth past the bound.
fn extend_bounded(body: &mut Vec<u8>, chunk: &[u8]) -> Result<(), IssuerTransportError> {
    let total = body
        .len()
        .checked_add(chunk.len())
        .ok_or(IssuerTransportError::ResponseTooLarge)?;
    if total > MAX_WIRE_BYTES {
        return Err(IssuerTransportError::ResponseTooLarge);
    }
    body.extend_from_slice(chunk);
    Ok(())
}

/// Require the observed body to equal any declared length.
fn check_declared_length(declared: Option<u64>, actual: usize) -> Result<(), IssuerTransportError> {
    match declared {
        Some(declared) if declared != actual as u64 => Err(IssuerTransportError::LengthMismatch),
        _ => Ok(()),
    }
}

/// Read one response body into an explicit 64 KiB bound.
async fn read_bounded_body(
    mut response: reqwest::Response,
    declared: Option<u64>,
) -> Result<Zeroizing<Vec<u8>>, IssuerTransportError> {
    let mut body = response_buffer();
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|_| IssuerTransportError::UnreadableBody)?;
        let Some(chunk) = chunk else {
            break;
        };
        extend_bounded(&mut body, &chunk)?;
    }
    check_declared_length(declared, body.len())?;
    Ok(body)
}

fn response_buffer() -> Zeroizing<Vec<u8>> {
    Zeroizing::new(Vec::with_capacity(MAX_WIRE_BYTES))
}

/// Send one fixed `GET` and return its bounded, validated document bytes.
async fn fetch_document(
    profile: &QualificationProfile,
    endpoint: FixedEndpoint,
    guard: &Guard<'_>,
) -> Result<Zeroizing<Vec<u8>>, IssuerTransportError> {
    let request = profile
        .build_request(endpoint)
        .map_err(IssuerTransportError::Profile)?;
    let body = guard
        .bounded(async {
            let response = profile
                .client
                .execute(request)
                .await
                .map_err(|error| map_request_error(&error))?;
            let declared = check_json_response(response.status(), response.headers())?;
            read_bounded_body(response, declared).await
        })
        .await??;
    // A cancellation or expiry observed after the await discards the response
    // before the caller can use its bytes.
    guard.check()?;
    Ok(body)
}

// ---------------------------------------------------------------------------
// Prepared typestate
// ---------------------------------------------------------------------------

/// Proof that discovery, JWKS, and the exact build pin were all accepted.
///
/// Deliberately no `Debug`, `Clone`, or `Serialize`. Only this value can build
/// and send the one token exchange, and it borrows the profile that supplied
/// the pinned client and key.
pub(crate) struct PreparedIssuer<'profile> {
    profile: &'profile QualificationProfile,
}

/// One verified qualification identity plus its access bearer.
///
/// Deliberately no `Debug`, `Clone`, or `Serialize`; identity identifiers are
/// wiped by [`VerifiedPair`] and the bearer by [`Zeroizing`] on drop. Nothing
/// here is persisted.
pub(crate) struct VerifiedIssuerSession {
    identity: VerifiedPair,
    access_token: Zeroizing<String>,
}

impl VerifiedIssuerSession {
    /// The verified coupled identity, key, session, token id, and access `exp`.
    pub(crate) fn identity(&self) -> &VerifiedPair {
        &self.identity
    }

    /// The verified access bearer. Do not log or store this value.
    pub(crate) fn access_token(&self) -> &str {
        self.access_token.as_str()
    }

    /// The checked signed access-token expiry in UTC epoch seconds.
    pub(crate) fn access_expires_at(&self) -> i64 {
        self.identity.access_expires_at()
    }
}

/// Preflight the pinned issuer before any browser launch or exchange.
///
/// Performs exactly the two fixed `GET` requests, validates both documents with
/// the pure wire validators, and requires the single eligible public key to
/// equal the profile's exact `kid`, modulus, and exponent. A mismatch is a
/// terminal refusal with no refetch and no token-selected key.
pub(crate) async fn prepare_issuer<'profile>(
    profile: &'profile QualificationProfile,
    deadline: tokio::time::Instant,
    cancelled: &AtomicBool,
) -> Result<PreparedIssuer<'profile>, IssuerTransportError> {
    let guard = Guard::new(deadline, cancelled);

    let discovery = fetch_document(profile, FixedEndpoint::IssuerDiscovery, &guard).await?;
    issuer_wire::check_discovery(&discovery).map_err(IssuerTransportError::Discovery)?;

    let jwks = fetch_document(profile, FixedEndpoint::IssuerJwks, &guard).await?;
    let candidate = issuer_wire::parse_eligible_jwks(&jwks).map_err(IssuerTransportError::Jwks)?;
    if !key_matches(profile, &candidate) {
        return Err(IssuerTransportError::KeyMismatch);
    }

    // Do not publish the typestate if cancellation or expiry was observed
    // after the last await.
    guard.check()?;
    Ok(PreparedIssuer { profile })
}

impl<'profile> PreparedIssuer<'profile> {
    /// Exchange one reviewed callback code exactly once.
    ///
    /// Consumes both this typestate value and the [`CodeExchange`], builds one
    /// fixed form `POST`, verifies the coupled pair with the exchange nonce and
    /// the current UTC epoch, and returns only a verified session. There is no
    /// retry, no reuse, no client secret, and no caller-selectable field.
    pub(crate) async fn exchange_code(
        self,
        exchange: CodeExchange,
        deadline: tokio::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<VerifiedIssuerSession, IssuerTransportError> {
        let profile = self.profile;
        let guard = Guard::new(deadline, cancelled);
        guard.check()?;

        let request = build_token_request(profile, &exchange)?;
        let body = guard
            .bounded(async {
                let response = profile
                    .client
                    .execute(request)
                    .await
                    .map_err(|error| map_request_error(&error))?;
                let declared = check_json_response(response.status(), response.headers())?;
                read_bounded_body(response, declared).await
            })
            .await??;
        guard.check()?;

        let pair = issuer_wire::parse_token_response(&body)
            .map_err(IssuerTransportError::TokenResponse)?;
        let (id_token, access_token) = pair.into_tokens();

        let now = epoch_seconds().ok_or(IssuerTransportError::ClockUnavailable)?;
        let identity = verify_pair(
            profile.signing_key(),
            id_token.as_str(),
            access_token.as_str(),
            exchange.nonce(),
            now,
        )
        .map_err(IssuerTransportError::TokenPair)?;
        // The ID token is not part of the returned custody: drop (and wipe) it
        // immediately after the coupled verification.
        drop(id_token);

        // Recheck the outer contract before handing out a verified result.
        guard.check()?;
        Ok(VerifiedIssuerSession {
            identity,
            access_token,
        })
    }
}

// ---------------------------------------------------------------------------
// Pin comparison and the single token request
// ---------------------------------------------------------------------------

/// Compare the eligible JWKS key with the profile's independent build pin.
fn key_matches(profile: &QualificationProfile, candidate: &EligibleKey) -> bool {
    exactly_matches(
        (
            profile.signing_key().kid(),
            profile.pinned_modulus(),
            profile.pinned_exponent(),
        ),
        candidate.kid(),
        candidate.modulus(),
        candidate.exponent(),
    )
}

/// Exact, component-wise `(kid, n, e)` comparison with no token input.
fn exactly_matches(pin: (&str, &[u8], &[u8]), kid: &str, modulus: &[u8], exponent: &[u8]) -> bool {
    kid == pin.0 && modulus == pin.1 && exponent == pin.2
}

/// Push one `application/x-www-form-urlencoded` component.
fn push_form_component(output: &mut String, value: &str) {
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                output.push(char::from(byte));
            }
            _ => {
                output.push('%');
                output.push(char::from(HEX[usize::from(byte >> 4)]));
                output.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
}

/// Build the exact fixed token form from one consumed-exchange borrow.
fn token_form(exchange: &CodeExchange) -> Zeroizing<String> {
    let fields = [
        (FORM_PREFIX, qualification_attempt::CLIENT_ID),
        (FORM_CODE_PREFIX, exchange.code()),
        (FORM_VERIFIER_PREFIX, exchange.verifier()),
        (FORM_REDIRECT_PREFIX, exchange.redirect_uri()),
    ];
    // Each input byte emits at most one three-byte percent escape. Reserve up
    // front so extending a form that contains a code never reallocates it.
    let capacity = fields
        .iter()
        .map(|(prefix, value)| prefix.len() + 3 * value.len())
        .sum();
    let mut form = Zeroizing::new(String::with_capacity(capacity));
    for (prefix, value) in fields {
        form.push_str(prefix);
        push_form_component(&mut form, value);
    }
    form
}

/// Attach the exact form body and media type to the fixed token request.
fn attach_token_form(request: &mut reqwest::Request, mut body: Zeroizing<String>) {
    request.headers_mut().insert(
        CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static(FORM_MEDIA_TYPE),
    );
    *request.body_mut() = Some(reqwest::Body::from(std::mem::take(&mut *body)));
}

/// Build the one fixed token request for `exchange`.
///
/// The method, origin, and path come only from
/// [`FixedEndpoint::IssuerToken`]; no caller `Method`, URL, `Host`, or header
/// can enter this request.
fn build_token_request(
    profile: &QualificationProfile,
    exchange: &CodeExchange,
) -> Result<reqwest::Request, IssuerTransportError> {
    let mut request = profile
        .build_request(FixedEndpoint::IssuerToken)
        .map_err(IssuerTransportError::Profile)?;
    attach_token_form(&mut request, token_form(exchange));
    Ok(request)
}

/// The real UTC epoch read once, immediately before coupled verification.
fn epoch_seconds() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use qualification_attempt::Attempt;
    use reqwest::header::HeaderValue;
    use reqwest::Url;

    const TEST_KID: &str = "synthetic-transport-kid";
    const ORIGIN: &str = "https://kelp-issuer.test:18443";

    fn modulus() -> Vec<u8> {
        let mut bytes = vec![0xA5u8; 256];
        bytes[0] = 0xC1;
        bytes[255] = 0x01;
        bytes
    }

    fn exponent() -> Vec<u8> {
        vec![0x01, 0x00, 0x01]
    }

    /// A real reviewed exchange built from one real attempt and a synthetic
    /// callback header block. No socket, browser, or issuer is involved.
    fn exchange() -> CodeExchange {
        let port = 49_152u16;
        let attempt = Attempt::begin(port).expect("synthetic attempt");
        let url = attempt.authorization_url();
        let state = url
            .as_str()
            .split('&')
            .find_map(|pair| pair.strip_prefix("state="))
            .expect("authorization URL carries the one-time state");
        let raw = format!(
            "GET /oauth/callback?code=synthetic-code&state={state}&iss={} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\r\n",
            qualification_attempt::ISSUER
        );
        attempt.consume(raw.as_bytes()).expect("synthetic callback")
    }

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers
    }

    // -----------------------------------------------------------------------
    // Fixed form and endpoint
    // -----------------------------------------------------------------------

    #[test]
    fn token_form_is_exactly_the_fixed_fields_in_order() {
        let exchange = exchange();
        let form = token_form(&exchange);
        assert_eq!(
            form.as_str(),
            format!(
                "grant_type=authorization_code&client_id={}&\
                 code={}&code_verifier={}&\
                 redirect_uri=http%3A%2F%2F127.0.0.1%3A49152%2Foauth%2Fcallback",
                qualification_attempt::CLIENT_ID,
                exchange.code(),
                exchange.verifier(),
            )
        );
        assert_eq!(form.matches('&').count(), 4);
        for forbidden in [
            "client_secret",
            "scope=",
            "refresh_token",
            "grant_type=refresh",
            "password",
            "username",
            "&host=",
            "&url=",
        ] {
            assert!(!form.contains(forbidden), "form contains {forbidden}");
        }
    }

    #[test]
    fn token_form_encodes_every_reserved_component_byte() {
        let mut encoded = String::new();
        push_form_component(&mut encoded, "a b:/?#[]@!$&'()*+,;=~-._");
        assert_eq!(
            encoded,
            "a%20b%3A%2F%3F%23%5B%5D%40%21%24%26%27%28%29%2A%2B%2C%3B%3D~-._"
        );
    }

    #[test]
    fn token_request_attachment_keeps_exact_media_type_and_body() {
        let exchange = exchange();
        let form = token_form(&exchange);
        let expected = form.as_str().to_owned();
        let owned_form_start = form.as_ptr();
        let mut request = reqwest::Request::new(
            reqwest::Method::POST,
            Url::parse(&format!("{ORIGIN}/protocol/openid-connect/token")).expect("fixed url"),
        );
        request.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=us-ascii"),
        );
        attach_token_form(&mut request, form);

        assert_eq!(
            request.headers().get(CONTENT_TYPE).expect("content type"),
            "application/x-www-form-urlencoded"
        );
        assert_eq!(
            request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .expect("body"),
            expected.as_bytes()
        );
        assert_eq!(
            request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .expect("body")
                .as_ptr(),
            owned_form_start,
            "HTTP body takes ownership of the form allocation without cloning"
        );
    }

    #[test]
    fn token_request_builder_accepts_only_profile_and_exchange() {
        // Typed probe: no `Method`, URL, `Host`, header, or arbitrary `Request`
        // parameter can enter request construction.
        let _: fn(
            &QualificationProfile,
            &CodeExchange,
        ) -> Result<reqwest::Request, IssuerTransportError> = build_token_request;
    }

    // -----------------------------------------------------------------------
    // Exact pin comparison
    // -----------------------------------------------------------------------

    #[test]
    fn key_pin_requires_exact_kid_modulus_and_exponent() {
        let n = modulus();
        let e = exponent();
        assert!(exactly_matches((TEST_KID, &n, &e), TEST_KID, &n, &e));

        assert!(!exactly_matches(
            (TEST_KID, &n, &e),
            "synthetic-other-kid",
            &n,
            &e
        ));
        assert!(!exactly_matches(
            ("synthetic-other-kid", &n, &e),
            TEST_KID,
            &n,
            &e
        ));

        for index in [0usize, 1, 128, 255] {
            let mut changed = n.clone();
            changed[index] ^= 0x01;
            assert!(
                !exactly_matches((TEST_KID, &n, &e), TEST_KID, &changed, &e),
                "modulus byte {index}"
            );
        }
        assert!(!exactly_matches(
            (TEST_KID, &n, &e),
            TEST_KID,
            &n[..n.len() - 1],
            &e
        ));
        let mut longer = n.clone();
        longer.push(0x01);
        assert!(!exactly_matches((TEST_KID, &n, &e), TEST_KID, &longer, &e));

        for changed in [vec![0x01, 0x00, 0x03], vec![0x01, 0x00, 0x01, 0x00]] {
            assert!(!exactly_matches((TEST_KID, &n, &e), TEST_KID, &n, &changed));
        }
    }

    #[test]
    #[allow(clippy::type_complexity)] // exact signature probe for the pin comparator
    fn pin_comparison_has_no_token_selected_key_input() {
        // The only inputs are the independent pin and the eligible JWKS key
        // components; there is no token, kid selector, or refetch hook.
        let _: fn((&str, &[u8], &[u8]), &str, &[u8], &[u8]) -> bool = exactly_matches;
    }

    // -----------------------------------------------------------------------
    // Content-free response policy
    // -----------------------------------------------------------------------

    #[test]
    fn accepts_plain_and_utf8_json_responses() {
        for value in [
            "application/json",
            "APPLICATION/JSON",
            "application/json; charset=utf-8",
            "application/json;charset=UTF-8",
            " application/json ; charset = \"utf-8\" ",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_str(value).expect("header"));
            assert_eq!(
                check_json_response(StatusCode::OK, &headers),
                Ok(None),
                "{value}"
            );
        }
    }

    #[test]
    fn refuses_non_json_or_parameterized_content_types() {
        for value in [
            "text/html",
            "application/octet-stream",
            "application/json-patch+json",
            "application/json; charset=iso-8859-1",
            "application/json; charset=utf-16",
            "application/json; boundary=x",
            "application/json; charset=utf-8; charset=utf-8",
            "application/json;",
            "",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_str(value).expect("header"));
            assert_eq!(
                check_json_response(StatusCode::OK, &headers),
                Err(IssuerTransportError::UnexpectedContentType),
                "{value}"
            );
        }
        assert_eq!(
            check_json_response(StatusCode::OK, &HeaderMap::new()),
            Err(IssuerTransportError::UnexpectedContentType)
        );
    }

    #[test]
    fn refuses_non_200_statuses_and_redirects() {
        for status in [201u16, 202, 204, 206, 400, 401, 403, 500, 503] {
            assert_eq!(
                check_json_response(
                    StatusCode::from_u16(status).expect("status"),
                    &json_headers()
                ),
                Err(IssuerTransportError::UnexpectedStatus),
                "{status}"
            );
        }
        for status in [301u16, 302, 303, 307, 308] {
            assert_eq!(
                check_json_response(
                    StatusCode::from_u16(status).expect("status"),
                    &json_headers()
                ),
                Err(IssuerTransportError::Redirected),
                "{status}"
            );
        }

        let mut headers = json_headers();
        headers.insert(LOCATION, HeaderValue::from_static("/elsewhere"));
        assert_eq!(
            check_json_response(StatusCode::OK, &headers),
            Err(IssuerTransportError::Redirected)
        );
    }

    #[test]
    fn refuses_encoding_and_ambiguous_framing() {
        for value in ["gzip", "br", "zstd", "deflate", "identity"] {
            let mut headers = json_headers();
            headers.insert(
                CONTENT_ENCODING,
                HeaderValue::from_str(value).expect("header"),
            );
            assert_eq!(
                check_json_response(StatusCode::OK, &headers),
                Err(IssuerTransportError::UnsupportedEncoding),
                "{value}"
            );
        }

        // Chunked transfer coding alone is unambiguous and accepted; the reader
        // still bounds the decoded body.
        let mut headers = json_headers();
        headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        assert_eq!(check_json_response(StatusCode::OK, &headers), Ok(None));

        let mut headers = json_headers();
        headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
        assert_eq!(
            check_json_response(StatusCode::OK, &headers),
            Err(IssuerTransportError::AmbiguousHeaders)
        );

        for value in ["gzip", "gzip, chunked", "", "identity"] {
            let mut headers = json_headers();
            if value.is_empty() {
                headers.insert(TRANSFER_ENCODING, HeaderValue::from_static(""));
            } else {
                headers.insert(
                    TRANSFER_ENCODING,
                    HeaderValue::from_str(value).expect("header"),
                );
            }
            assert_eq!(
                check_json_response(StatusCode::OK, &headers),
                Err(IssuerTransportError::AmbiguousHeaders),
                "{value:?}"
            );
        }

        let mut headers = json_headers();
        headers.append(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        headers.append(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        assert_eq!(
            check_json_response(StatusCode::OK, &headers),
            Err(IssuerTransportError::AmbiguousHeaders)
        );

        let mut headers = json_headers();
        headers.append(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert_eq!(
            check_json_response(StatusCode::OK, &headers),
            Err(IssuerTransportError::AmbiguousHeaders)
        );

        let mut headers = json_headers();
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("1"));
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("1"));
        assert_eq!(
            check_json_response(StatusCode::OK, &headers),
            Err(IssuerTransportError::AmbiguousHeaders)
        );

        for value in ["", "+1", "-1", "1 2", "abc", "1.0", "\u{00e9}"] {
            let mut headers = json_headers();
            headers.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(value).expect("header"),
            );
            assert_eq!(
                check_json_response(StatusCode::OK, &headers),
                Err(IssuerTransportError::AmbiguousHeaders),
                "{value:?}"
            );
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_bytes(b"application/json\xff").expect("opaque header"),
        );
        assert_eq!(
            check_json_response(StatusCode::OK, &headers),
            Err(IssuerTransportError::AmbiguousHeaders)
        );
    }

    #[test]
    fn enforces_the_response_bound_exactly() {
        for length in [0u64, 1, (MAX_WIRE_BYTES - 1) as u64, MAX_WIRE_BYTES as u64] {
            let mut headers = json_headers();
            headers.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&length.to_string()).expect("header"),
            );
            assert_eq!(
                check_json_response(StatusCode::OK, &headers),
                Ok(Some(length)),
                "{length}"
            );
        }
        let mut headers = json_headers();
        headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&(MAX_WIRE_BYTES as u64 + 1).to_string()).expect("header"),
        );
        assert_eq!(
            check_json_response(StatusCode::OK, &headers),
            Err(IssuerTransportError::ResponseTooLarge)
        );
    }

    #[test]
    fn observed_body_growth_is_bounded_exactly() {
        let mut body = response_buffer();
        let allocation = body.as_ptr();
        let chunk = vec![0u8; MAX_WIRE_BYTES / 2];
        extend_bounded(&mut body, &chunk).expect("first chunk");
        extend_bounded(&mut body, &chunk).expect("exact bound");
        assert_eq!(body.len(), MAX_WIRE_BYTES);
        assert_eq!(body.as_ptr(), allocation, "response never reallocates");
        assert_eq!(
            extend_bounded(&mut body, &[0u8]),
            Err(IssuerTransportError::ResponseTooLarge)
        );

        let mut body = Vec::new();
        extend_bounded(&mut body, b"1234").expect("small body");
        assert_eq!(check_declared_length(Some(4), body.len()), Ok(()));
        assert_eq!(
            check_declared_length(Some(3), body.len()),
            Err(IssuerTransportError::LengthMismatch)
        );
        assert_eq!(check_declared_length(None, body.len()), Ok(()));
    }

    // -----------------------------------------------------------------------
    // Deadline and cancellation
    // -----------------------------------------------------------------------

    #[test]
    fn refused_before_send_when_cancelled_or_expired() {
        let cancelled = AtomicBool::new(true);
        let guard = Guard::new(
            tokio::time::Instant::now() + Duration::from_secs(30),
            &cancelled,
        );
        assert_eq!(guard.check(), Err(IssuerTransportError::Cancelled));

        let live = AtomicBool::new(false);
        let expired = tokio::time::Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock");
        let guard = Guard::new(expired, &live);
        assert_eq!(guard.check(), Err(IssuerTransportError::DeadlineExpired));

        let guard = Guard::new(tokio::time::Instant::now() + Duration::from_secs(30), &live);
        assert_eq!(guard.check(), Ok(()));
    }

    #[tokio::test]
    async fn bounded_returns_values_before_the_deadline() {
        let live = AtomicBool::new(false);
        let guard = Guard::new(tokio::time::Instant::now() + Duration::from_secs(30), &live);
        assert_eq!(guard.bounded(async { 7u8 }).await, Ok(7));
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_wait_is_cut_by_the_absolute_deadline() {
        let live = AtomicBool::new(false);
        let guard = Guard::new(tokio::time::Instant::now() + Duration::from_secs(1), &live);
        let result = guard.bounded(std::future::pending::<()>()).await;
        assert_eq!(result, Err(IssuerTransportError::DeadlineExpired));
    }

    #[tokio::test]
    async fn cancellation_after_await_is_seen_before_publishing() {
        let cancelled = AtomicBool::new(false);
        let guard = Guard::new(
            tokio::time::Instant::now() + Duration::from_secs(30),
            &cancelled,
        );
        let value = guard.bounded(async { 5u8 }).await.expect("within deadline");
        assert_eq!(value, 5);
        cancelled.store(true, Ordering::Release);
        assert_eq!(guard.check(), Err(IssuerTransportError::Cancelled));
    }

    #[test]
    fn epoch_seconds_is_a_real_positive_epoch() {
        assert!(epoch_seconds().expect("system clock after the Unix epoch") > 0);
    }

    // -----------------------------------------------------------------------
    // Fixed error surface
    // -----------------------------------------------------------------------

    #[test]
    fn error_text_is_fixed_unique_and_payload_free() {
        const MARKER: &str = "synthetic-secret-marker";
        let errors = [
            IssuerTransportError::Profile(ProfileError::InvalidMagic),
            IssuerTransportError::DeadlineExpired,
            IssuerTransportError::Cancelled,
            IssuerTransportError::TransportFailed,
            IssuerTransportError::ConnectFailed,
            IssuerTransportError::RequestTimedOut,
            IssuerTransportError::UnreadableBody,
            IssuerTransportError::Redirected,
            IssuerTransportError::UnexpectedStatus,
            IssuerTransportError::AmbiguousHeaders,
            IssuerTransportError::UnsupportedEncoding,
            IssuerTransportError::UnexpectedContentType,
            IssuerTransportError::ResponseTooLarge,
            IssuerTransportError::LengthMismatch,
            IssuerTransportError::Discovery(IssuerWireError::InvalidDiscoveryIssuer),
            IssuerTransportError::Jwks(IssuerWireError::InvalidKeyComponent),
            IssuerTransportError::TokenResponse(IssuerWireError::RefreshTokenPresent),
            IssuerTransportError::KeyMismatch,
            IssuerTransportError::TokenPair(TokenError::BadSignature),
            IssuerTransportError::ClockUnavailable,
        ];
        let mut codes = Vec::new();
        for error in errors {
            let code = error.code();
            assert!(!codes.contains(&code), "duplicate code {code}");
            codes.push(code);
            assert_eq!(format!("{error}"), code);
            assert_eq!(
                format!("{error:?}"),
                format!("IssuerTransportError({code})")
            );
            assert!(!format!("{error:?}").contains(MARKER));
        }

        assert_eq!(
            IssuerTransportError::Discovery(IssuerWireError::InvalidDiscoveryIssuer).nested_code(),
            Some("invalid_discovery_issuer")
        );
        assert_eq!(
            IssuerTransportError::TokenPair(TokenError::InvalidNonce).nested_code(),
            Some("invalid_nonce")
        );
        assert_eq!(IssuerTransportError::Cancelled.nested_code(), None);
    }

    // The parent profile module re-exports exactly this typed surface; naming
    // it here keeps the re-export exercised in the disposable harness.
    fn _reexport_probe<'a>(
        profile: &'a QualificationProfile,
        deadline: tokio::time::Instant,
        cancelled: &'a AtomicBool,
    ) -> impl std::future::Future<
        Output = Result<
            crate::local_qualification::profile::PreparedIssuer<'a>,
            crate::local_qualification::profile::IssuerTransportError,
        >,
    > + 'a {
        crate::local_qualification::profile::prepare_issuer(profile, deadline, cancelled)
    }

    fn _session_probe(session: crate::local_qualification::profile::VerifiedIssuerSession) -> i64 {
        session.access_expires_at()
    }
}
