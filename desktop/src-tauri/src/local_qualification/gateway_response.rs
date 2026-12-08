//! Pure post-Hyper framing validation for one local qualification gateway response.
//!
//! This module inspects metadata that an HTTP client has already parsed —
//! protocol version, final status, and response headers — and either refuses it
//! with a fixed, payload-free error or returns the exact framing phase a future
//! asynchronous body reader must enforce. It is not a transport: it builds no
//! `reqwest::Client`, `Request`, or `RequestBuilder`, opens no socket, performs
//! no TLS or DNS work, reads no environment or credential, and never touches a
//! response body byte. It exists so the body path can be reasoned about without
//! constructing a live or malicious exchange.
//!
//! # Frozen gateway alignment
//!
//! * The pinned aiohttp 3.14.3 `web.Response._start` supplies an exact
//!   `Content-Length` for every JSON document. That covers the session
//!   revocation documents, the fixed `{"code": ...}` refusals, and the success
//!   documents.
//! * The pinned aiohttp 3.14.3 `StreamResponse._prepare_headers` selects
//!   `Transfer-Encoding: chunked` without `Content-Length` on HTTP/1.1. The
//!   replay route may answer `after=3` with an empty success, which is still a
//!   chunked response with zero visible chunks.
//! * `profile_issuer::check_json_response` is the reviewed precedent for the
//!   status, redirect, encoding, media-type, and duplicate-header rules.
//!
//! # Exact accepted phases
//!
//! [`CheckedGatewayResponse`] encodes the three reviewed outcomes:
//!
//! * [`CheckedGatewayResponse::JsonSuccess`] is exactly `200` with one decimal
//!   `Content-Length` in `1..=MAX_JSON_BYTES`.
//! * [`CheckedGatewayResponse::JsonRefusal`] is one of the fixed statuses
//!   `400`, `401`, `403`, `404`, `405`, `409`, `429`, or `503`, with the same
//!   exact-length framing. `404` and `405` are surface-invalid classifications;
//!   they never authorize a semantic body interpretation.
//! * [`CheckedGatewayResponse::StreamChunked`] is exactly `200` with
//!   `Content-Type: text/event-stream`, one `Transfer-Encoding: chunked`, and no
//!   explicit length (including a declared zero).
//!
//! Every other status is refused before framing is considered. JSON refuses any
//! `Transfer-Encoding`, any missing `Content-Length`, and every length outside
//! `1..=MAX_JSON_BYTES`. Streams refuse any `Content-Length` and any transfer
//! coding other than exactly one `chunked`. Neither kind accepts a
//! close-delimited body, a redirect, a `Location` field, a `Content-Encoding`,
//! or a `Content-Range`. Duplicate or non-UTF-8 framing and media-type fields
//! are refused as ambiguous.
//!
//! # Limits of this check
//!
//! * Hyper has already parsed the response head. This function sees only what
//!   survived that parser; it cannot re-inspect raw bytes, cannot prove the wire
//!   framing that Hyper accepted, and cannot decide whether duplicate header
//!   lines were combined or discarded. The Hyper parser and decoder remain the
//!   authority for raw framing.
//! * HTTP/2 is refused as an unsupported version because the product client is
//!   HTTP/1.1-only. That is a transport caveat, not evidence about raw framing;
//!   no attacker-controlled raw request is modeled here.
//! * This is a pre-body check and grants no EOF authority. A future reader must
//!   prove a JSON payload counts exactly to the declared length and must accept
//!   an SSE stream only after its bounded chunks decode to a successful
//!   end-of-stream proof such as `SseDecoder::finish_at_eof`. A bare connection
//!   close is never completion.
//! * Replay cursor, `after=3` handling, and empty-stream semantics belong to
//!   that future body reader. This module only records that the stream framing
//!   is chunked; it makes no claim that a zero-chunk body is semantically valid.
//! * `Cache-Control: no-store` and `X-Content-Type-Options: nosniff` are emitted
//!   by the frozen server but are not validity gates here. `Connection`/
//!   keep-alive persistence is deliberately not enforced.
//! * No endpoint-to-body pairing lives here. `gateway_wire` owns the mapping
//!   from a route and status to the accepted document shape.

#![forbid(unsafe_code)]

use std::fmt;

use reqwest::header::{
    HeaderMap, HeaderName, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, LOCATION,
    TRANSFER_ENCODING,
};
use reqwest::{StatusCode, Version};

/// Largest JSON response document accepted at this layer.
///
/// This matches `gateway_wire::MAX_WIRE_BYTES` and the gateway's own 1 KiB
/// consent/revoke request ceiling. Every frozen response document is smaller.
pub(crate) const MAX_JSON_BYTES: u64 = 1_024;

/// The only non-success JSON statuses the frozen gateway can answer with.
///
/// These are fixed, payload-free classifications. `404` and `405` describe a
/// surface-invalid route or method; they do not grant semantic authority over
/// the refusal document, which remains `gateway_wire`'s concern.
const JSON_REFUSAL_STATUSES: [u16; 8] = [400, 401, 403, 404, 405, 409, 429, 503];

/// The caller's fixed route expectation for one response.
///
/// The media type is selected from this value, never from the response's own
/// `Content-Type`, so an attacker-controlled header cannot change what the
/// caller expects to decode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GatewayResponseKind {
    /// One complete JSON document.
    Json,
    /// Server-sent events.
    Stream,
}

/// Exact framing phase accepted for one already-parsed gateway response head.
///
/// The variants separate a JSON success from a reviewed JSON refusal even when
/// both carry the same byte length, so no caller can mistake a refusal document
/// for a success document. A stream is always chunked because the frozen server
/// never supplies an explicit length for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CheckedGatewayResponse {
    /// A `200` JSON document with exactly this many payload bytes.
    JsonSuccess { length: u64 },
    /// A reviewed JSON refusal status with exactly this many payload bytes.
    JsonRefusal { status: StatusCode, length: u64 },
    /// A `200` `text/event-stream` using one `chunked` coding up to this
    /// payload ceiling.
    StreamChunked { limit: u64 },
}

impl CheckedGatewayResponse {
    /// The caller-facing kind this phase belongs to.
    pub(crate) const fn kind(self) -> GatewayResponseKind {
        match self {
            Self::JsonSuccess { .. } | Self::JsonRefusal { .. } => GatewayResponseKind::Json,
            Self::StreamChunked { .. } => GatewayResponseKind::Stream,
        }
    }
}

/// Fixed, payload-free refusal for one gateway response head.
///
/// No variant or formatted representation carries a header value, status text,
/// URL, body byte, credential, identifier, or peer address.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatewayResponseError {
    /// The response was not HTTP/1.1, which is the product client's only
    /// protocol.
    UnsupportedVersion,
    /// The status was a redirect or any `Location` field was present.
    Redirected,
    /// The status was not a reviewed success or refusal status for the kind.
    UnexpectedStatus,
    /// Any `Content-Encoding` field was present.
    UnsupportedEncoding,
    /// Any `Content-Range` field was present, although this contract never
    /// consumes a range response.
    UnexpectedContentRange,
    /// A framing or media-type field was repeated, unreadable, or ambiguous.
    AmbiguousHeaders,
    /// `Content-Length` was not a plain decimal `u64`.
    MalformedLength,
    /// The declared length exceeded the kind's bound.
    ResponseTooLarge,
    /// JSON declared no `Content-Length`, or a stream declared no `chunked`
    /// coding; either would leave the body close-delimited.
    CloseDelimitedBody,
    /// The media type did not match the caller's kind.
    UnexpectedContentType,
    /// JSON declared a `Transfer-Encoding`; only an exact `Content-Length` is
    /// accepted for a JSON document.
    UnexpectedTransferEncoding,
    /// A stream declared an explicit `Content-Length`; only chunked framing is
    /// accepted.
    StreamContentLength,
    /// A JSON response declared a zero-length payload.
    EmptyJsonBody,
}

impl GatewayResponseError {
    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::UnsupportedVersion => "gateway_response_unsupported_version",
            Self::Redirected => "gateway_response_redirected",
            Self::UnexpectedStatus => "gateway_response_unexpected_status",
            Self::UnsupportedEncoding => "gateway_response_unsupported_encoding",
            Self::UnexpectedContentRange => "gateway_response_unexpected_content_range",
            Self::AmbiguousHeaders => "gateway_response_ambiguous_headers",
            Self::MalformedLength => "gateway_response_malformed_length",
            Self::ResponseTooLarge => "gateway_response_too_large",
            Self::CloseDelimitedBody => "gateway_response_close_delimited",
            Self::UnexpectedContentType => "gateway_response_unexpected_content_type",
            Self::UnexpectedTransferEncoding => "gateway_response_unexpected_transfer_encoding",
            Self::StreamContentLength => "gateway_response_stream_content_length",
            Self::EmptyJsonBody => "gateway_response_empty_json_body",
        }
    }
}

impl fmt::Display for GatewayResponseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for GatewayResponseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "GatewayResponseError({})", self.code())
    }
}

impl std::error::Error for GatewayResponseError {}

/// Validate one already-parsed gateway response head.
///
/// `kind` is the caller's route expectation; it selects the accepted statuses,
/// media type, and framing. The returned phase is immutable metadata only: the
/// future reader remains responsible for counting an exact JSON payload or
/// decoding bounded chunks and for treating a bare connection close as a
/// failure.
///
/// # Errors
///
/// Every violation maps to a fixed [`GatewayResponseError`]. Validation is
/// deterministic and ordered: version, redirect, status, encoding, content
/// range, media type, then framing.
pub(crate) fn check_gateway_response(
    version: Version,
    status: StatusCode,
    headers: &HeaderMap,
    kind: GatewayResponseKind,
) -> Result<CheckedGatewayResponse, GatewayResponseError> {
    if version != Version::HTTP_11 {
        return Err(GatewayResponseError::UnsupportedVersion);
    }
    // Any redirect, and any `Location` field even on a non-redirect status, is
    // refused before the body reader could follow or ignore it.
    if status.is_redirection() || headers.contains_key(LOCATION) {
        return Err(GatewayResponseError::Redirected);
    }

    // Classify the status before any framing header is interpreted. A 201, an
    // unreviewed 4xx/5xx, or any other status can never be reported as a JSON
    // success merely because it carries a well-formed length.
    let json_refusal = match kind {
        GatewayResponseKind::Json => {
            if status == StatusCode::OK {
                false
            } else if JSON_REFUSAL_STATUSES.contains(&status.as_u16()) {
                true
            } else {
                return Err(GatewayResponseError::UnexpectedStatus);
            }
        }
        GatewayResponseKind::Stream => {
            if status != StatusCode::OK {
                return Err(GatewayResponseError::UnexpectedStatus);
            }
            false
        }
    };

    // `Content-Encoding` presence is refused outright, including `identity`:
    // no decoding layer is authorized in this slice.
    if headers.contains_key(CONTENT_ENCODING) {
        return Err(GatewayResponseError::UnsupportedEncoding);
    }
    // No frozen route consumes a partial or ranged document.
    if headers.contains_key(CONTENT_RANGE) {
        return Err(GatewayResponseError::UnexpectedContentRange);
    }

    let content_type =
        single_header(headers, CONTENT_TYPE)?.ok_or(GatewayResponseError::UnexpectedContentType)?;
    let media_type_allowed = match kind {
        GatewayResponseKind::Json => json_content_type(content_type),
        GatewayResponseKind::Stream => event_stream_content_type(content_type),
    };
    if !media_type_allowed {
        return Err(GatewayResponseError::UnexpectedContentType);
    }

    let transfer = single_header(headers, TRANSFER_ENCODING)?;
    let declared = single_header(headers, CONTENT_LENGTH)?;

    match kind {
        GatewayResponseKind::Json => {
            if transfer.is_some() {
                return Err(GatewayResponseError::UnexpectedTransferEncoding);
            }
            let value = declared.ok_or(GatewayResponseError::CloseDelimitedBody)?;
            let length = parse_content_length(value)?;
            if length == 0 {
                return Err(GatewayResponseError::EmptyJsonBody);
            }
            if length > MAX_JSON_BYTES {
                return Err(GatewayResponseError::ResponseTooLarge);
            }
            if json_refusal {
                Ok(CheckedGatewayResponse::JsonRefusal { status, length })
            } else {
                Ok(CheckedGatewayResponse::JsonSuccess { length })
            }
        }
        GatewayResponseKind::Stream => {
            if declared.is_some() {
                return Err(GatewayResponseError::StreamContentLength);
            }
            let value = transfer.ok_or(GatewayResponseError::CloseDelimitedBody)?;
            if !value.trim().eq_ignore_ascii_case("chunked") {
                return Err(GatewayResponseError::AmbiguousHeaders);
            }
            Ok(CheckedGatewayResponse::StreamChunked {
                limit: super::sse::MAX_STREAM_BYTES as u64,
            })
        }
    }
}

/// Require at most one value and return it as UTF-8 text.
fn single_header(
    headers: &HeaderMap,
    name: HeaderName,
) -> Result<Option<&str>, GatewayResponseError> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(GatewayResponseError::AmbiguousHeaders);
    }
    match first {
        Some(value) => value
            .to_str()
            .map(Some)
            .map_err(|_| GatewayResponseError::AmbiguousHeaders),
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
    if !media.eq_ignore_ascii_case("application/json") {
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

/// Accept exactly `text/event-stream` and no media-type parameters.
///
/// The frozen server fixes this value; a charset or any other parameter is a
/// different declaration and is refused rather than normalized.
fn event_stream_content_type(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("text/event-stream")
}

/// Parse a decimal `Content-Length` that fits in `u64`.
///
/// Only ASCII digits are accepted, so a sign, a comma list, whitespace, a
/// fraction, or an exponent is refused. A decimal value too large for `u64`
/// fails the parse and is refused as malformed rather than saturated.
fn parse_content_length(value: &str) -> Result<u64, GatewayResponseError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(GatewayResponseError::MalformedLength);
    }
    value
        .parse::<u64>()
        .map_err(|_| GatewayResponseError::MalformedLength)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    const JSON: GatewayResponseKind = GatewayResponseKind::Json;
    const STREAM: GatewayResponseKind = GatewayResponseKind::Stream;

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

    fn chunked_stream_headers() -> HeaderMap {
        headers(&[
            ("content-type", "text/event-stream"),
            ("transfer-encoding", "chunked"),
        ])
    }

    fn stream_headers(length: &str) -> HeaderMap {
        headers(&[
            ("content-type", "text/event-stream"),
            ("content-length", length),
        ])
    }

    #[test]
    fn json_success_requires_exact_200_and_content_length() {
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &json_headers("17"), JSON),
            Ok(CheckedGatewayResponse::JsonSuccess { length: 17 })
        );
    }

    #[test]
    fn json_exact_length_bounds_are_one_through_one_kib() {
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &json_headers("1"), JSON),
            Ok(CheckedGatewayResponse::JsonSuccess { length: 1 })
        );
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::OK,
                &json_headers(&MAX_JSON_BYTES.to_string()),
                JSON
            ),
            Ok(CheckedGatewayResponse::JsonSuccess {
                length: MAX_JSON_BYTES
            })
        );
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &json_headers("0"), JSON),
            Err(GatewayResponseError::EmptyJsonBody)
        );
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::OK,
                &json_headers(&(MAX_JSON_BYTES + 1).to_string()),
                JSON
            ),
            Err(GatewayResponseError::ResponseTooLarge)
        );
    }

    #[test]
    fn json_chunked_and_any_transfer_encoding_are_refused() {
        // Red control: the previous revision accepted a chunked JSON document.
        let chunked = headers(&[
            ("content-type", "application/json"),
            ("transfer-encoding", "chunked"),
        ]);
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &chunked, JSON),
            Err(GatewayResponseError::UnexpectedTransferEncoding)
        );

        for refused in [
            "chunked",
            "gzip",
            "identity",
            "gzip, chunked",
            "chunked, chunked",
            "",
        ] {
            let map = headers(&[
                ("content-type", "application/json"),
                ("content-length", "2"),
                ("transfer-encoding", refused),
            ]);
            assert_eq!(
                check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, JSON),
                Err(GatewayResponseError::UnexpectedTransferEncoding),
                "{refused}"
            );
        }
    }

    #[test]
    fn json_missing_content_length_is_close_delimited_and_refused() {
        let map = headers(&[("content-type", "application/json")]);
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, JSON),
            Err(GatewayResponseError::CloseDelimitedBody)
        );
    }

    #[test]
    fn json_media_type_parameters_are_narrow() {
        for accepted in [
            "application/json",
            "application/json; charset=utf-8",
            "Application/JSON; Charset=\"UTF-8\"",
            "application/json;charset=utf-8",
        ] {
            let map = headers(&[("content-type", accepted), ("content-length", "2")]);
            assert_eq!(
                check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, JSON),
                Ok(CheckedGatewayResponse::JsonSuccess { length: 2 }),
                "{accepted}"
            );
        }

        for refused in [
            "text/event-stream",
            "text/plain",
            "application/json; charset=utf-16",
            "application/json; charset=utf-8; charset=utf-8",
            "application/json; charset=utf-8; foo=bar",
            "application/json;",
            "application/json, text/plain",
        ] {
            let map = headers(&[("content-type", refused), ("content-length", "2")]);
            assert_eq!(
                check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, JSON),
                Err(GatewayResponseError::UnexpectedContentType),
                "{refused}"
            );
        }
    }

    #[test]
    fn malformed_lengths_are_refused() {
        for refused in [
            "",
            "+1",
            "-1",
            "1, 2",
            "1,1",
            "1.0",
            "1e3",
            " 1",
            "1 ",
            "0x10",
            "18446744073709551616",
        ] {
            assert_eq!(
                check_gateway_response(
                    Version::HTTP_11,
                    StatusCode::OK,
                    &json_headers(refused),
                    JSON
                ),
                Err(GatewayResponseError::MalformedLength),
                "{refused}"
            );
        }
    }

    #[test]
    fn duplicate_framing_and_media_type_headers_are_ambiguous() {
        let duplicate_content_type = headers(&[
            ("content-type", "application/json"),
            ("content-type", "application/json"),
            ("content-length", "2"),
        ]);
        let duplicate_content_length = headers(&[
            ("content-type", "application/json"),
            ("content-length", "2"),
            ("content-length", "2"),
        ]);
        let duplicate_transfer_encoding = headers(&[
            ("content-type", "application/json"),
            ("transfer-encoding", "chunked"),
            ("transfer-encoding", "chunked"),
        ]);
        for map in [
            duplicate_content_type,
            duplicate_content_length,
            duplicate_transfer_encoding,
        ] {
            assert_eq!(
                check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, JSON),
                Err(GatewayResponseError::AmbiguousHeaders)
            );
        }
    }

    #[test]
    fn content_encoding_and_content_range_are_refused() {
        for encoding in ["gzip", "br", "identity"] {
            let map = headers(&[
                ("content-type", "application/json"),
                ("content-length", "2"),
                ("content-encoding", encoding),
            ]);
            assert_eq!(
                check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, JSON),
                Err(GatewayResponseError::UnsupportedEncoding),
                "{encoding}"
            );
        }

        let ranged_json = headers(&[
            ("content-type", "application/json"),
            ("content-length", "2"),
            ("content-range", "bytes 0-1/2"),
        ]);
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &ranged_json, JSON),
            Err(GatewayResponseError::UnexpectedContentRange)
        );

        let mut ranged_stream = chunked_stream_headers();
        ranged_stream.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-1/2"));
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &ranged_stream, STREAM),
            Err(GatewayResponseError::UnexpectedContentRange)
        );
    }

    #[test]
    fn redirects_and_any_location_field_are_refused() {
        for status in [
            StatusCode::MOVED_PERMANENTLY,
            StatusCode::FOUND,
            StatusCode::SEE_OTHER,
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
            StatusCode::NOT_MODIFIED,
        ] {
            assert_eq!(
                check_gateway_response(Version::HTTP_11, status, &json_headers("2"), JSON),
                Err(GatewayResponseError::Redirected),
                "{status}"
            );
        }

        let mut located = json_headers("2");
        located.insert(
            LOCATION,
            HeaderValue::from_static("https://elsewhere.test/"),
        );
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &located, JSON),
            Err(GatewayResponseError::Redirected)
        );
    }

    #[test]
    fn json_statuses_outside_reviewed_set_are_refused_before_framing() {
        for status in [
            StatusCode::CONTINUE,
            StatusCode::SWITCHING_PROTOCOLS,
            // Red control: the previous revision accepted every 2xx except
            // 204/205/206, including 201.
            StatusCode::CREATED,
            StatusCode::ACCEPTED,
            StatusCode::NON_AUTHORITATIVE_INFORMATION,
            StatusCode::NO_CONTENT,
            StatusCode::RESET_CONTENT,
            StatusCode::PARTIAL_CONTENT,
            StatusCode::MULTI_STATUS,
            StatusCode::IM_USED,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::NOT_IMPLEMENTED,
            StatusCode::BAD_GATEWAY,
            StatusCode::GATEWAY_TIMEOUT,
            StatusCode::from_u16(600).expect("non-standard status"),
        ] {
            assert_eq!(
                check_gateway_response(Version::HTTP_11, status, &json_headers("2"), JSON),
                Err(GatewayResponseError::UnexpectedStatus),
                "{status}"
            );
        }
    }

    #[test]
    fn reviewed_json_refusals_are_typed_as_refusals_not_success() {
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            // 404/405 are surface-invalid classifications, never semantic
            // authority over the refusal body.
            StatusCode::NOT_FOUND,
            StatusCode::METHOD_NOT_ALLOWED,
            StatusCode::CONFLICT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let checked =
                check_gateway_response(Version::HTTP_11, status, &json_headers("2"), JSON);
            assert_eq!(
                checked,
                Ok(CheckedGatewayResponse::JsonRefusal { status, length: 2 }),
                "{status}"
            );
            assert_ne!(
                checked,
                Ok(CheckedGatewayResponse::JsonSuccess { length: 2 }),
                "{status}"
            );
        }
    }

    #[test]
    fn reviewed_json_refusals_use_the_same_exact_length_rules() {
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::BAD_REQUEST,
                &json_headers("0"),
                JSON
            ),
            Err(GatewayResponseError::EmptyJsonBody)
        );
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::SERVICE_UNAVAILABLE,
                &json_headers(&(MAX_JSON_BYTES + 1).to_string()),
                JSON
            ),
            Err(GatewayResponseError::ResponseTooLarge)
        );
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::TOO_MANY_REQUESTS,
                &headers(&[("content-type", "application/json")]),
                JSON
            ),
            Err(GatewayResponseError::CloseDelimitedBody)
        );
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::CONFLICT,
                &headers(&[
                    ("content-type", "application/json"),
                    ("transfer-encoding", "chunked"),
                ]),
                JSON
            ),
            Err(GatewayResponseError::UnexpectedTransferEncoding)
        );
    }

    #[test]
    fn only_http_1_1_is_accepted() {
        for version in [
            Version::HTTP_09,
            Version::HTTP_10,
            Version::HTTP_2,
            Version::HTTP_3,
        ] {
            assert_eq!(
                check_gateway_response(version, StatusCode::OK, &json_headers("2"), JSON),
                Err(GatewayResponseError::UnsupportedVersion),
                "{version:?}"
            );
        }
    }

    #[test]
    fn stream_requires_200_and_event_stream_without_parameters() {
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::OK,
                &chunked_stream_headers(),
                STREAM
            ),
            Ok(CheckedGatewayResponse::StreamChunked {
                limit: super::super::sse::MAX_STREAM_BYTES as u64
            })
        );

        for status in [
            StatusCode::CREATED,
            StatusCode::NO_CONTENT,
            StatusCode::PARTIAL_CONTENT,
            StatusCode::BAD_REQUEST,
            StatusCode::NOT_FOUND,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(
                check_gateway_response(Version::HTTP_11, status, &chunked_stream_headers(), STREAM),
                Err(GatewayResponseError::UnexpectedStatus),
                "{status}"
            );
        }

        for refused in [
            "text/event-stream; charset=utf-8",
            "text/event-stream;",
            "application/json",
            "text/plain",
        ] {
            let map = headers(&[("content-type", refused), ("transfer-encoding", "chunked")]);
            assert_eq!(
                check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, STREAM),
                Err(GatewayResponseError::UnexpectedContentType),
                "{refused}"
            );
        }
    }

    #[test]
    fn stream_explicit_lengths_are_refused_including_zero() {
        // Red control: the previous revision accepted a normal stream length
        // and treated a declared zero as an empty success.
        let maximum = super::super::sse::MAX_STREAM_BYTES.to_string();
        for length in ["0", "2", maximum.as_str()] {
            assert_eq!(
                check_gateway_response(
                    Version::HTTP_11,
                    StatusCode::OK,
                    &stream_headers(length),
                    STREAM
                ),
                Err(GatewayResponseError::StreamContentLength),
                "{length}"
            );
        }
    }

    #[test]
    fn stream_requires_exactly_one_chunked_coding() {
        assert_eq!(
            check_gateway_response(
                Version::HTTP_11,
                StatusCode::OK,
                &headers(&[("content-type", "text/event-stream")]),
                STREAM
            ),
            Err(GatewayResponseError::CloseDelimitedBody)
        );

        for refused in ["gzip", "identity", "gzip, chunked", "chunked, chunked", ""] {
            let map = headers(&[
                ("content-type", "text/event-stream"),
                ("transfer-encoding", refused),
            ]);
            assert_eq!(
                check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, STREAM),
                Err(GatewayResponseError::AmbiguousHeaders),
                "{refused}"
            );
        }

        let duplicate = headers(&[
            ("content-type", "text/event-stream"),
            ("transfer-encoding", "chunked"),
            ("transfer-encoding", "chunked"),
        ]);
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &duplicate, STREAM),
            Err(GatewayResponseError::AmbiguousHeaders)
        );
    }

    #[test]
    fn chunked_transfer_coding_is_case_insensitive() {
        let map = headers(&[
            ("content-type", "text/event-stream"),
            ("transfer-encoding", "  ChUnKeD  "),
        ]);
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, STREAM),
            Ok(CheckedGatewayResponse::StreamChunked {
                limit: super::super::sse::MAX_STREAM_BYTES as u64
            })
        );
    }

    #[test]
    fn stream_redirect_encoding_and_range_are_refused() {
        let mut located = chunked_stream_headers();
        located.insert(
            LOCATION,
            HeaderValue::from_static("https://elsewhere.test/"),
        );
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &located, STREAM),
            Err(GatewayResponseError::Redirected)
        );

        let encoded = headers(&[
            ("content-type", "text/event-stream"),
            ("transfer-encoding", "chunked"),
            ("content-encoding", "gzip"),
        ]);
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &encoded, STREAM),
            Err(GatewayResponseError::UnsupportedEncoding)
        );
    }

    #[test]
    fn cache_and_connection_headers_are_not_validity_gates() {
        let map = headers(&[
            ("content-type", "application/json"),
            ("content-length", "2"),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
            ("connection", "close"),
        ]);
        assert_eq!(
            check_gateway_response(Version::HTTP_11, StatusCode::OK, &map, JSON),
            Ok(CheckedGatewayResponse::JsonSuccess { length: 2 })
        );
    }

    #[test]
    fn checked_phases_report_their_kind() {
        assert_eq!(
            CheckedGatewayResponse::JsonSuccess { length: 2 }.kind(),
            GatewayResponseKind::Json
        );
        assert_eq!(
            CheckedGatewayResponse::JsonRefusal {
                status: StatusCode::BAD_REQUEST,
                length: 2
            }
            .kind(),
            GatewayResponseKind::Json
        );
        assert_eq!(
            CheckedGatewayResponse::StreamChunked { limit: 1 }.kind(),
            GatewayResponseKind::Stream
        );
    }

    #[test]
    fn errors_are_fixed_and_payload_free() {
        for (error, code) in [
            (
                GatewayResponseError::UnsupportedVersion,
                "gateway_response_unsupported_version",
            ),
            (
                GatewayResponseError::Redirected,
                "gateway_response_redirected",
            ),
            (
                GatewayResponseError::UnexpectedStatus,
                "gateway_response_unexpected_status",
            ),
            (
                GatewayResponseError::UnsupportedEncoding,
                "gateway_response_unsupported_encoding",
            ),
            (
                GatewayResponseError::UnexpectedContentRange,
                "gateway_response_unexpected_content_range",
            ),
            (
                GatewayResponseError::AmbiguousHeaders,
                "gateway_response_ambiguous_headers",
            ),
            (
                GatewayResponseError::MalformedLength,
                "gateway_response_malformed_length",
            ),
            (
                GatewayResponseError::ResponseTooLarge,
                "gateway_response_too_large",
            ),
            (
                GatewayResponseError::CloseDelimitedBody,
                "gateway_response_close_delimited",
            ),
            (
                GatewayResponseError::UnexpectedContentType,
                "gateway_response_unexpected_content_type",
            ),
            (
                GatewayResponseError::UnexpectedTransferEncoding,
                "gateway_response_unexpected_transfer_encoding",
            ),
            (
                GatewayResponseError::StreamContentLength,
                "gateway_response_stream_content_length",
            ),
            (
                GatewayResponseError::EmptyJsonBody,
                "gateway_response_empty_json_body",
            ),
        ] {
            assert_eq!(error.code(), code);
            assert_eq!(error.to_string(), code);
            assert_eq!(
                format!("{error:?}"),
                format!("GatewayResponseError({code})")
            );
        }
    }
}
