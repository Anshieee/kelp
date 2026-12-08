//! Pure bounded HTTP/1.1 request-head parser for the owned loopback bridge.
//!
//! This module accepts caller-supplied bytes and either refuses them with a
//! fixed, payload-free error or returns the minimum typed values a later bridge
//! worker needs. It performs no I/O: no socket, listener, network call, process,
//! browser, file, environment, clock, log, credential read or persistence. It
//! does not verify the bridge credential and does not look at the JSON body.
//!
//! # Accepted request
//!
//! Exactly one request head with the closed shape
//! `POST /v1/chat/completions HTTP/1.1`, using strict `CRLF` line endings.
//! `httparse` is the header parser; the strict line and byte checks around it
//! reject the bare `LF` spellings `httparse` tolerates. The caller supplies the
//! [`SocketAddrV4`] the listener actually bound; it must be a loopback address
//! with a nonzero port, and `Host` must be exactly that numeric authority. In
//! production the bridge binds `127.0.0.1`, so the only accepted authority is
//! `127.0.0.1:<bound port>`.
//!
//! The header set is closed and each field may appear at most once:
//!
//! * `Host` - exactly the bound numeric authority.
//! * `Authorization` - exactly `Bearer ` plus one nonempty credential of at
//!   most [`MAX_CREDENTIAL_BYTES`] visible ASCII bytes.
//! * `Content-Length` - one canonical positive decimal no larger than the
//!   frozen [`MAX_RAW_BYTES`] body cap.
//! * `Content-Type` - exactly `application/json`.
//! * `Accept`, `Accept-Encoding`, `User-Agent` - inert fixed-client metadata.
//! * `Connection` - exactly `keep-alive`.
//!
//! Any other field, any duplicate field, obs-fold, framing control
//! (`Transfer-Encoding`, `TE`, `Trailer`, `Expect`, `Upgrade`,
//! `Proxy-Connection`, `Content-Encoding`, `Content-Range`, `Range`) and any
//! non-ASCII, control or bare line-ending byte is refused.
//!
//! # Progress and bounds
//!
//! The head through its terminating `CRLF CRLF` is at most
//! [`MAX_HEAD_BYTES`] bytes and at most [`MAX_HEADER_FIELDS`] header fields.
//! Before the terminator is present, an in-bounds buffer is
//! [`HeadProgress::NeedMore`]; nothing is inferred about the eventual request.
//! Once the head is complete, [`HeadProgress::Complete`] carries the validated
//! head byte count, the declared body length, and the buffered body prefix.
//!
//! Only the first request head is ever parsed. Bytes after the exact declared
//! body length are refused rather than interpreted as a pipelined request, and
//! a shorter body prefix is returned untouched for the caller to extend. Body
//! bytes are opaque: this module never parses, inspects, re-encodes or echoes
//! JSON.
//!
//! # Errors
//!
//! Every refusal is a fixed [`BridgeHeadError`] with a static code and the
//! stable HTTP status class a later bridge response should use. No error,
//! `Display` or `Debug` output carries request bytes, header values, paths,
//! credentials or body content.

#![forbid(unsafe_code)]

use std::fmt;
use std::net::SocketAddrV4;

use crate::local_qualification::sidecar_wire::MAX_RAW_BYTES;

/// Hard upper bound for one complete request head, including the terminating
/// `CRLF CRLF`.
pub(crate) const MAX_HEAD_BYTES: usize = 8 * 1024;

/// Fixed number of header field slots handed to `httparse` and accepted here.
pub(crate) const MAX_HEADER_FIELDS: usize = 16;

/// Maximum accepted bridge credential length in bytes.
pub(crate) const MAX_CREDENTIAL_BYTES: usize = 4 * 1024;

/// The only accepted request target.
const ROUTE: &str = "/v1/chat/completions";

/// The only accepted media type.
const CONTENT_TYPE: &str = "application/json";

const TERMINATOR: &[u8; 4] = b"\r\n\r\n";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free refusal for one loopback bridge request head.
///
/// No variant carries request bytes, paths, header values, credentials or body
/// content.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeHeadError {
    /// The caller supplied a non-loopback address or port zero.
    InvalidBound,
    /// The head exceeded [`MAX_HEAD_BYTES`] before its terminator.
    HeadTooLarge,
    /// More than [`MAX_HEADER_FIELDS`] header fields were supplied.
    TooManyHeaders,
    /// The request line or header syntax was malformed.
    MalformedHead,
    /// A line ended with a bare `CR` or `LF` instead of `CRLF`.
    BareLineEnding,
    /// A head byte was a control character, `DEL` or non-ASCII.
    IllegalCharacter,
    /// A header line was folded onto its predecessor.
    ObsFold,
    /// The request version was not exactly `HTTP/1.1`.
    UnsupportedVersion,
    /// The request method was not exactly `POST`.
    MethodNotPost,
    /// The request target was not exactly `/v1/chat/completions`.
    RouteNotChatCompletions,
    /// No `Host` field was present.
    MissingHost,
    /// `Host` was not exactly the bound numeric loopback authority.
    InvalidHost,
    /// `Host` appeared more than once.
    DuplicateHost,
    /// No `Authorization` field was present.
    MissingAuthorization,
    /// `Authorization` was not exactly `Bearer ` plus one bounded credential.
    InvalidAuthorization,
    /// `Authorization` appeared more than once.
    DuplicateAuthorization,
    /// No `Content-Length` field was present.
    MissingContentLength,
    /// `Content-Length` was not one canonical positive decimal.
    InvalidContentLength,
    /// `Content-Length` appeared more than once.
    DuplicateContentLength,
    /// The declared body length exceeded [`MAX_RAW_BYTES`].
    BodyTooLarge,
    /// No `Content-Type` field was present.
    MissingContentType,
    /// `Content-Type` was not exactly `application/json`.
    InvalidContentType,
    /// `Content-Type` appeared more than once.
    DuplicateContentType,
    /// An inert field appeared more than once.
    DuplicateHeader,
    /// A framing or hop-by-hop control was supplied.
    FramingControl,
    /// A field outside the closed header set was supplied.
    UnknownHeader,
    /// Buffered bytes after the head exceeded the declared body length.
    BodyExceedsDeclaredLength,
}

impl BridgeHeadError {
    /// Stable, non-secret code suitable for logs or transport.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::InvalidBound => "invalid_bound",
            Self::HeadTooLarge => "head_too_large",
            Self::TooManyHeaders => "too_many_headers",
            Self::MalformedHead => "malformed_head",
            Self::BareLineEnding => "bare_line_ending",
            Self::IllegalCharacter => "illegal_character",
            Self::ObsFold => "obs_fold",
            Self::UnsupportedVersion => "unsupported_version",
            Self::MethodNotPost => "method_not_post",
            Self::RouteNotChatCompletions => "route_not_chat_completions",
            Self::MissingHost => "missing_host",
            Self::InvalidHost => "invalid_host",
            Self::DuplicateHost => "duplicate_host",
            Self::MissingAuthorization => "missing_authorization",
            Self::InvalidAuthorization => "invalid_authorization",
            Self::DuplicateAuthorization => "duplicate_authorization",
            Self::MissingContentLength => "missing_content_length",
            Self::InvalidContentLength => "invalid_content_length",
            Self::DuplicateContentLength => "duplicate_content_length",
            Self::BodyTooLarge => "body_too_large",
            Self::MissingContentType => "missing_content_type",
            Self::InvalidContentType => "invalid_content_type",
            Self::DuplicateContentType => "duplicate_content_type",
            Self::DuplicateHeader => "duplicate_header",
            Self::FramingControl => "framing_control",
            Self::UnknownHeader => "unknown_header",
            Self::BodyExceedsDeclaredLength => "body_exceeds_declared_length",
        }
    }

    /// Stable HTTP status class a later bridge response should use.
    pub(crate) const fn http_status(self) -> u16 {
        match self {
            Self::InvalidBound => 500,
            Self::HeadTooLarge | Self::TooManyHeaders => 431,
            Self::BodyTooLarge => 413,
            Self::MethodNotPost => 405,
            Self::RouteNotChatCompletions => 404,
            Self::MissingAuthorization
            | Self::InvalidAuthorization
            | Self::DuplicateAuthorization => 401,
            Self::MissingContentLength => 411,
            Self::MissingContentType | Self::InvalidContentType | Self::DuplicateContentType => 415,
            Self::UnsupportedVersion => 505,
            _ => 400,
        }
    }
}

impl fmt::Display for BridgeHeadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for BridgeHeadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BridgeHeadError({})", self.code())
    }
}

impl std::error::Error for BridgeHeadError {}

// ---------------------------------------------------------------------------
// Successful values
// ---------------------------------------------------------------------------

/// Borrowed bridge credential from one exact `Authorization: Bearer ...` field.
///
/// Deliberately not `Debug`/`Display`/`Serialize`: bytes are exposed only
/// through the explicit accessor and must never be logged. The bytes borrow
/// the caller's buffer; verification belongs to the next bridge worker.
#[derive(Clone, Copy)]
pub(crate) struct BridgeCredential<'a> {
    bytes: &'a [u8],
}

impl<'a> BridgeCredential<'a> {
    /// Borrow the credential bytes. Never format, log or retain them.
    pub(crate) const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Credential length in bytes.
    pub(crate) const fn len(&self) -> usize {
        self.bytes.len()
    }
}

/// One validated request head and its buffered body prefix.
///
/// Deliberately not `Debug`/`Display`: it borrows the bridge credential. No
/// field is owned, so nothing is copied or retained past the caller's buffer.
pub(crate) struct ParsedHead<'a> {
    head_bytes: usize,
    body_len: usize,
    body_prefix: &'a [u8],
    credential: BridgeCredential<'a>,
}

impl<'a> ParsedHead<'a> {
    /// Validated head length in bytes, including the terminating `CRLF CRLF`.
    pub(crate) const fn head_bytes(&self) -> usize {
        self.head_bytes
    }

    /// Declared body length from the single canonical `Content-Length`.
    pub(crate) const fn body_len(&self) -> usize {
        self.body_len
    }

    /// Buffered body bytes after the head; at most [`Self::body_len`].
    pub(crate) const fn body_prefix(&self) -> &'a [u8] {
        self.body_prefix
    }

    /// Borrow the exact bridge credential supplied in the request.
    pub(crate) const fn credential(&self) -> BridgeCredential<'a> {
        self.credential
    }
}

/// Progress of one bounded request-head read.
pub(crate) enum HeadProgress<'a> {
    /// No complete `CRLF CRLF` head is buffered yet; read more bytes.
    NeedMore,
    /// The first head is complete and validated.
    Complete(ParsedHead<'a>),
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Parse one bounded HTTP/1.1 request head from `buffer`.
///
/// `bound` is the loopback `SocketAddrV4` the bridge listener actually bound.
/// The returned [`ParsedHead`] borrows `buffer`; no bytes are copied and the
/// credential is not verified here.
pub(crate) fn parse_request_head(
    buffer: &[u8],
    bound: SocketAddrV4,
) -> Result<HeadProgress<'_>, BridgeHeadError> {
    if !bound.ip().is_loopback() || bound.port() == 0 {
        return Err(BridgeHeadError::InvalidBound);
    }

    // Scanning only the cap keeps the work bounded even if the caller buffered
    // a much larger body. A terminator beyond the cap can never be accepted.
    let search = &buffer[..buffer.len().min(MAX_HEAD_BYTES)];
    let Some(terminator) = find_terminator(search) else {
        check_line_endings(search)?;
        return if buffer.len() < MAX_HEAD_BYTES {
            Ok(HeadProgress::NeedMore)
        } else {
            Err(BridgeHeadError::HeadTooLarge)
        };
    };
    let head_end = terminator + TERMINATOR.len();
    let head = &buffer[..head_end];
    check_line_endings(head)?;
    check_characters(&head[..terminator])?;

    let lines = split_crlf(&head[..terminator])?;
    let (request_line, header_lines) = lines.split_first().ok_or(BridgeHeadError::MalformedHead)?;
    if request_line.is_empty() {
        return Err(BridgeHeadError::MalformedHead);
    }
    if header_lines.len() > MAX_HEADER_FIELDS {
        return Err(BridgeHeadError::TooManyHeaders);
    }

    let fields = parse_header_fields(header_lines)?;

    let host = fields.host.ok_or(BridgeHeadError::MissingHost)?;
    let expected_host = format!("{}:{}", bound.ip(), bound.port());
    if host != expected_host.as_bytes() {
        return Err(BridgeHeadError::InvalidHost);
    }

    let credential = parse_authorization(
        fields
            .authorization
            .ok_or(BridgeHeadError::MissingAuthorization)?,
    )?;

    let content_type = fields
        .content_type
        .ok_or(BridgeHeadError::MissingContentType)?;
    if content_type != CONTENT_TYPE.as_bytes() {
        return Err(BridgeHeadError::InvalidContentType);
    }

    let body_len = parse_content_length(
        fields
            .content_length
            .ok_or(BridgeHeadError::MissingContentLength)?,
    )?;

    check_httparse(head, head_end)?;

    let body_prefix = &buffer[head_end..];
    if body_prefix.len() > body_len {
        return Err(BridgeHeadError::BodyExceedsDeclaredLength);
    }

    Ok(HeadProgress::Complete(ParsedHead {
        head_bytes: head_end,
        body_len,
        body_prefix,
        credential,
    }))
}

/// Required fields borrowed from the one closed header set.
struct HeaderFields<'a> {
    host: Option<&'a [u8]>,
    authorization: Option<&'a [u8]>,
    content_length: Option<&'a [u8]>,
    content_type: Option<&'a [u8]>,
}

/// Parse the closed header set. Inert metadata is validated for shape and
/// uniqueness but never retained.
fn parse_header_fields<'a>(header_lines: &[&'a [u8]]) -> Result<HeaderFields<'a>, BridgeHeadError> {
    let mut fields = HeaderFields {
        host: None,
        authorization: None,
        content_length: None,
        content_type: None,
    };
    let mut accept = false;
    let mut accept_encoding = false;
    let mut connection = false;
    let mut user_agent = false;

    for line in header_lines {
        let line = *line;
        if line.is_empty() {
            return Err(BridgeHeadError::MalformedHead);
        }
        if line[0] == b' ' || line[0] == b'\t' {
            return Err(BridgeHeadError::ObsFold);
        }
        let colon = line
            .iter()
            .position(|&byte| byte == b':')
            .ok_or(BridgeHeadError::MalformedHead)?;
        let name = &line[..colon];
        if name.is_empty() || !name.iter().all(|&byte| is_tchar(byte)) {
            return Err(BridgeHeadError::MalformedHead);
        }
        let Some(value) = line[colon + 1..].strip_prefix(b" ") else {
            return Err(BridgeHeadError::MalformedHead);
        };
        // Canonical `Name: value` only: no double, leading or trailing space.
        if value.is_empty() || value[0] == b' ' || value[value.len() - 1] == b' ' {
            return Err(BridgeHeadError::MalformedHead);
        }

        if name.eq_ignore_ascii_case(b"host") {
            if fields.host.replace(value).is_some() {
                return Err(BridgeHeadError::DuplicateHost);
            }
        } else if name.eq_ignore_ascii_case(b"authorization") {
            if fields.authorization.replace(value).is_some() {
                return Err(BridgeHeadError::DuplicateAuthorization);
            }
        } else if name.eq_ignore_ascii_case(b"content-length") {
            if fields.content_length.replace(value).is_some() {
                return Err(BridgeHeadError::DuplicateContentLength);
            }
        } else if name.eq_ignore_ascii_case(b"content-type") {
            if fields.content_type.replace(value).is_some() {
                return Err(BridgeHeadError::DuplicateContentType);
            }
        } else if name.eq_ignore_ascii_case(b"accept") {
            if accept {
                return Err(BridgeHeadError::DuplicateHeader);
            }
            accept = true;
        } else if name.eq_ignore_ascii_case(b"accept-encoding") {
            if accept_encoding {
                return Err(BridgeHeadError::DuplicateHeader);
            }
            accept_encoding = true;
        } else if name.eq_ignore_ascii_case(b"connection") {
            if !value.eq_ignore_ascii_case(b"keep-alive") {
                return Err(BridgeHeadError::FramingControl);
            }
            if connection {
                return Err(BridgeHeadError::DuplicateHeader);
            }
            connection = true;
        } else if name.eq_ignore_ascii_case(b"user-agent") {
            if user_agent {
                return Err(BridgeHeadError::DuplicateHeader);
            }
            user_agent = true;
        } else if is_forbidden_framing(name) {
            return Err(BridgeHeadError::FramingControl);
        } else {
            return Err(BridgeHeadError::UnknownHeader);
        }
    }

    Ok(fields)
}

/// `httparse` is the structural header parser. The checks above already
/// enforce exact CRLF and canonical spelling, so its leniency cannot widen the
/// accepted grammar.
fn check_httparse(head: &[u8], head_end: usize) -> Result<(), BridgeHeadError> {
    let mut header_slots = [httparse::EMPTY_HEADER; MAX_HEADER_FIELDS];
    let mut request = httparse::Request::new(&mut header_slots);
    match request.parse(head) {
        Ok(httparse::Status::Complete(consumed)) if consumed == head_end => {}
        Ok(httparse::Status::Complete(_) | httparse::Status::Partial) => {
            return Err(BridgeHeadError::MalformedHead);
        }
        Err(httparse::Error::TooManyHeaders) => return Err(BridgeHeadError::TooManyHeaders),
        Err(httparse::Error::Version) => return Err(BridgeHeadError::UnsupportedVersion),
        Err(_) => return Err(BridgeHeadError::MalformedHead),
    }
    if request.method != Some("POST") {
        return Err(BridgeHeadError::MethodNotPost);
    }
    if request.path != Some(ROUTE) {
        return Err(BridgeHeadError::RouteNotChatCompletions);
    }
    if request.version != Some(1) {
        return Err(BridgeHeadError::UnsupportedVersion);
    }
    Ok(())
}

/// Locate the first `CRLF CRLF` in an already bounded slice.
fn find_terminator(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(TERMINATOR.len())
        .position(|window| window == TERMINATOR)
}

/// Reject a bare `CR` or `LF` before the head terminator. A trailing `CR` is
/// still inconclusive, so it is accepted here and rechecked on the next read.
fn check_line_endings(bytes: &[u8]) -> Result<(), BridgeHeadError> {
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => match bytes.get(index + 1) {
                Some(b'\n') => index += 2,
                Some(_) => return Err(BridgeHeadError::BareLineEnding),
                None => return Ok(()),
            },
            b'\n' => return Err(BridgeHeadError::BareLineEnding),
            _ => index += 1,
        }
    }
    Ok(())
}

/// Request-line and header bytes are printable ASCII; body bytes are not
/// inspected at all.
fn check_characters(bytes: &[u8]) -> Result<(), BridgeHeadError> {
    if bytes
        .iter()
        .any(|&byte| byte != b'\r' && byte != b'\n' && !(0x20..=0x7e).contains(&byte))
    {
        return Err(BridgeHeadError::IllegalCharacter);
    }
    Ok(())
}

/// Split a strict-CRLF head block into the request line and header lines.
fn split_crlf(block: &[u8]) -> Result<Vec<&[u8]>, BridgeHeadError> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < block.len() {
        if block[index] == b'\r' {
            if block.get(index + 1) != Some(&b'\n') {
                return Err(BridgeHeadError::BareLineEnding);
            }
            lines.push(&block[start..index]);
            index += 2;
            start = index;
        } else {
            index += 1;
        }
    }
    if start < block.len() {
        lines.push(&block[start..]);
    }
    Ok(lines)
}

/// Exact `Bearer ` plus one bounded, space-free, visible credential.
fn parse_authorization(value: &[u8]) -> Result<BridgeCredential<'_>, BridgeHeadError> {
    let Some(credential) = value.strip_prefix(b"Bearer ") else {
        return Err(BridgeHeadError::InvalidAuthorization);
    };
    if credential.is_empty()
        || credential.len() > MAX_CREDENTIAL_BYTES
        || credential.contains(&b' ')
    {
        return Err(BridgeHeadError::InvalidAuthorization);
    }
    Ok(BridgeCredential { bytes: credential })
}

/// One canonical positive decimal no larger than the frozen body cap.
fn parse_content_length(value: &[u8]) -> Result<usize, BridgeHeadError> {
    if value.is_empty() || value[0] == b'0' || !value.iter().all(u8::is_ascii_digit) {
        return Err(BridgeHeadError::InvalidContentLength);
    }
    let mut parsed = 0usize;
    for &byte in value {
        parsed = parsed
            .checked_mul(10)
            .and_then(|value| value.checked_add(usize::from(byte - b'0')))
            .ok_or(BridgeHeadError::BodyTooLarge)?;
    }
    if parsed > MAX_RAW_BYTES {
        return Err(BridgeHeadError::BodyTooLarge);
    }
    Ok(parsed)
}

/// The fixed and hop-by-hop controls that could change framing or force an
/// unsupported body interpretation.
fn is_forbidden_framing(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"transfer-encoding")
        || name.eq_ignore_ascii_case(b"te")
        || name.eq_ignore_ascii_case(b"trailer")
        || name.eq_ignore_ascii_case(b"expect")
        || name.eq_ignore_ascii_case(b"upgrade")
        || name.eq_ignore_ascii_case(b"proxy-connection")
        || name.eq_ignore_ascii_case(b"content-encoding")
        || name.eq_ignore_ascii_case(b"content-range")
        || name.eq_ignore_ascii_case(b"range")
}

/// RFC 7230 token byte.
fn is_tchar(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use super::*;

    const PORT: u16 = 49_152;
    const TOKEN: &str = "fixture-bridge-credential-0123456789";

    fn bound() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, PORT)
    }

    fn fixed_lines(body_len: usize) -> Vec<String> {
        vec![
            format!("Host: 127.0.0.1:{PORT}"),
            "Connection: keep-alive".to_string(),
            "User-Agent: python-httpx/0.28.1".to_string(),
            format!("Authorization: Bearer {TOKEN}"),
            "Content-Type: application/json".to_string(),
            "Accept: text/event-stream".to_string(),
            "Accept-Encoding: identity".to_string(),
            format!("Content-Length: {body_len}"),
        ]
    }

    fn assemble(
        method: &str,
        target: &str,
        version: &str,
        lines: &[String],
        body: &[u8],
    ) -> Vec<u8> {
        let mut head = format!("{method} {target} {version}\r\n");
        for line in lines {
            head.push_str(line);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    fn fixed_request(body: &[u8]) -> Vec<u8> {
        assemble("POST", ROUTE, "HTTP/1.1", &fixed_lines(body.len()), body)
    }

    fn padded_head(target: usize, body_len: usize) -> Vec<u8> {
        let mut lines = fixed_lines(body_len);
        lines.retain(|line| !line.starts_with("User-Agent:"));
        let base = assemble("POST", ROUTE, "HTTP/1.1", &lines, &[]);
        let prefix = "User-Agent: ";
        let needed = target
            .checked_sub(base.len() + prefix.len() + 2)
            .expect("padding fits");
        assert!(needed > 0, "padding value must be nonempty");
        lines.push(format!("{prefix}{}", "u".repeat(needed)));
        let head = assemble("POST", ROUTE, "HTTP/1.1", &lines, &[]);
        assert_eq!(head.len(), target);
        head
    }

    fn expect_complete(buffer: &[u8]) -> ParsedHead<'_> {
        match parse_request_head(buffer, bound()) {
            Ok(HeadProgress::Complete(head)) => head,
            Ok(HeadProgress::NeedMore) => panic!("expected a complete head"),
            Err(error) => panic!("expected a complete head, got {error}"),
        }
    }

    fn expect_error(buffer: &[u8], expected: BridgeHeadError) -> BridgeHeadError {
        match parse_request_head(buffer, bound()) {
            Err(error) => {
                assert_eq!(error, expected);
                error
            }
            Ok(_) => panic!("expected error {}", expected.code()),
        }
    }

    fn expect_error_at(
        buffer: &[u8],
        bound: SocketAddrV4,
        expected: BridgeHeadError,
    ) -> BridgeHeadError {
        match parse_request_head(buffer, bound) {
            Err(error) => {
                assert_eq!(error, expected);
                error
            }
            Ok(_) => panic!("expected error {}", expected.code()),
        }
    }

    #[test]
    fn accepted_fixed_httpx_request_returns_complete_head() {
        let body = br#"{"model":"kelp-preview-local","stream":true}"#;
        let buffer = fixed_request(body);
        let head_len = buffer.len() - body.len();
        let head = expect_complete(&buffer);
        assert_eq!(head.head_bytes(), head_len);
        assert_eq!(head.body_len(), body.len());
        assert_eq!(head.body_prefix(), body);
        assert_eq!(head.credential().as_bytes(), TOKEN.as_bytes());
        assert_eq!(head.credential().len(), TOKEN.len());
    }

    #[test]
    fn accepted_head_borrows_the_caller_buffer() {
        let buffer = fixed_request(b"{}");
        let start = buffer.as_ptr() as usize;
        let end = start + buffer.len();
        let head = expect_complete(&buffer);
        let credential = head.credential().as_bytes().as_ptr() as usize;
        let body = head.body_prefix().as_ptr() as usize;
        assert!(credential >= start && credential < end);
        assert!(body >= start && body < end);
    }

    #[test]
    fn every_partial_head_prefix_reports_need_more() {
        let buffer = fixed_request(b"{}");
        let head_len = buffer.len() - 2;
        for cut in 0..head_len {
            match parse_request_head(&buffer[..cut], bound()) {
                Ok(HeadProgress::NeedMore) => {}
                Ok(HeadProgress::Complete(_)) => panic!("prefix {cut} reported complete"),
                Err(error) => panic!("prefix {cut} was refused: {error}"),
            }
        }
    }

    #[test]
    fn complete_head_with_partial_body_returns_buffered_prefix() {
        let body = b"12345";
        let buffer = fixed_request(body);
        let head_len = buffer.len() - body.len();
        let head = expect_complete(&buffer[..head_len + 2]);
        assert_eq!(head.head_bytes(), head_len);
        assert_eq!(head.body_len(), 5);
        assert_eq!(head.body_prefix(), b"12");
    }

    #[test]
    fn body_is_opaque_and_preserved_byte_for_byte() {
        let body = b"\x00\xff\r\nnot-json{";
        let buffer = fixed_request(body);
        let head = expect_complete(&buffer);
        assert_eq!(head.body_len(), body.len());
        assert_eq!(head.body_prefix(), body);
    }

    #[test]
    fn bytes_beyond_the_declared_body_are_rejected() {
        let mut buffer = fixed_request(b"hello");
        buffer.extend_from_slice(b"GET /v1/chat/completions HTTP/1.1\r\n\r\n");
        expect_error(&buffer, BridgeHeadError::BodyExceedsDeclaredLength);
    }

    #[test]
    fn one_extra_byte_beyond_the_declared_body_is_rejected() {
        let mut buffer = fixed_request(b"hello");
        buffer.push(b'!');
        expect_error(&buffer, BridgeHeadError::BodyExceedsDeclaredLength);
    }

    #[test]
    fn invalid_bound_is_rejected() {
        for ip in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(192, 168, 1, 7),
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(172, 16, 0, 1),
        ] {
            expect_error_at(
                &fixed_request(b"{}"),
                SocketAddrV4::new(ip, PORT),
                BridgeHeadError::InvalidBound,
            );
        }
        expect_error_at(
            &fixed_request(b"{}"),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            BridgeHeadError::InvalidBound,
        );
        match parse_request_head(b"", bound()) {
            Ok(HeadProgress::NeedMore) => {}
            Ok(HeadProgress::Complete(_)) => panic!("empty buffer reported complete"),
            Err(error) => panic!("empty buffer was refused: {error}"),
        }
    }

    #[test]
    fn wrong_method_is_rejected() {
        for method in ["GET", "PUT", "DELETE", "post", "Post"] {
            let buffer = assemble(method, ROUTE, "HTTP/1.1", &fixed_lines(2), b"{}");
            expect_error(&buffer, BridgeHeadError::MethodNotPost);
        }
    }

    #[test]
    fn wrong_route_is_rejected() {
        for target in [
            "/v1/chat/completion",
            "/v1/chat/completions/",
            "/v1/chat/completions?stream=1",
            "/v1/chat/completions#fragment",
            "http://127.0.0.1/v1/chat/completions",
            "//v1/chat/completions",
        ] {
            let buffer = assemble("POST", target, "HTTP/1.1", &fixed_lines(2), b"{}");
            expect_error(&buffer, BridgeHeadError::RouteNotChatCompletions);
        }
    }

    #[test]
    fn unsupported_version_is_rejected() {
        for version in ["HTTP/1.0", "HTTP/2", "HTTP/1.2"] {
            let buffer = assemble("POST", ROUTE, version, &fixed_lines(2), b"{}");
            expect_error(&buffer, BridgeHeadError::UnsupportedVersion);
        }
    }

    #[test]
    fn host_must_be_the_exact_bound_authority() {
        for host in [
            format!("127.0.0.1:{}", PORT + 1),
            "localhost:49152".to_string(),
            "127.0.0.1".to_string(),
            "[::1]:49152".to_string(),
            "127.0.0.1:49152.".to_string(),
            "127.0.0.1:049152".to_string(),
        ] {
            let mut lines = fixed_lines(2);
            lines[0] = format!("Host: {host}");
            let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
            expect_error(&buffer, BridgeHeadError::InvalidHost);
        }
    }

    #[test]
    fn missing_and_duplicate_host_are_rejected() {
        let mut lines = fixed_lines(2);
        lines.remove(0);
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::MissingHost);

        let mut lines = fixed_lines(2);
        lines.push(format!("Host: 127.0.0.1:{PORT}"));
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::DuplicateHost);
    }

    #[test]
    fn authorization_scheme_must_be_exact_bearer() {
        for value in [
            format!("bearer {TOKEN}"),
            format!("Basic {TOKEN}"),
            "Bearer".to_string(),
            format!("Bearer  {TOKEN}"),
            format!("Bearer {TOKEN} extra"),
            "BearerX token".to_string(),
        ] {
            let mut lines = fixed_lines(2);
            let index = lines
                .iter()
                .position(|line| line.starts_with("Authorization:"))
                .expect("authorization line");
            lines[index] = format!("Authorization: {value}");
            let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
            expect_error(&buffer, BridgeHeadError::InvalidAuthorization);
        }
    }

    #[test]
    fn missing_and_duplicate_authorization_are_rejected() {
        let mut lines = fixed_lines(2);
        lines.retain(|line| !line.starts_with("Authorization:"));
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::MissingAuthorization);

        let mut lines = fixed_lines(2);
        lines.push(format!("Authorization: Bearer {TOKEN}"));
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::DuplicateAuthorization);
    }

    #[test]
    fn credential_length_is_bounded() {
        let exact = "c".repeat(MAX_CREDENTIAL_BYTES);
        let mut lines = fixed_lines(2);
        let index = lines
            .iter()
            .position(|line| line.starts_with("Authorization:"))
            .expect("authorization line");
        lines[index] = format!("Authorization: Bearer {exact}");
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        let head = expect_complete(&buffer);
        assert_eq!(head.credential().len(), MAX_CREDENTIAL_BYTES);
        assert_eq!(head.credential().as_bytes(), exact.as_bytes());

        let over = "c".repeat(MAX_CREDENTIAL_BYTES + 1);
        lines[index] = format!("Authorization: Bearer {over}");
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::InvalidAuthorization);
    }

    #[test]
    fn content_length_must_be_canonical_positive_decimal() {
        for value in ["0", "00", "01", "+5", "-1", "5x", "0x10", " 5"] {
            let mut lines = fixed_lines(2);
            let index = lines
                .iter()
                .position(|line| line.starts_with("Content-Length:"))
                .expect("content length line");
            lines[index] = format!("Content-Length: {value}");
            let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
            let expected = if value == " 5" {
                BridgeHeadError::MalformedHead
            } else {
                BridgeHeadError::InvalidContentLength
            };
            expect_error(&buffer, expected);
        }
    }

    #[test]
    fn missing_and_duplicate_content_length_are_rejected() {
        let mut lines = fixed_lines(2);
        lines.retain(|line| !line.starts_with("Content-Length:"));
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::MissingContentLength);

        let mut lines = fixed_lines(2);
        lines.push("Content-Length: 2".to_string());
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::DuplicateContentLength);
    }

    #[test]
    fn content_length_uses_the_frozen_body_cap() {
        let exact = format!("Content-Length: {MAX_RAW_BYTES}");
        let mut lines = fixed_lines(2);
        let index = lines
            .iter()
            .position(|line| line.starts_with("Content-Length:"))
            .expect("content length line");
        lines[index] = exact;
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, &[]);
        let head = expect_complete(&buffer);
        assert_eq!(head.body_len(), MAX_RAW_BYTES);
        assert_eq!(head.body_prefix().len(), 0);

        lines[index] = format!("Content-Length: {}", MAX_RAW_BYTES + 1);
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, &[]);
        expect_error(&buffer, BridgeHeadError::BodyTooLarge);

        lines[index] = format!("Content-Length: {}", "9".repeat(30));
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, &[]);
        expect_error(&buffer, BridgeHeadError::BodyTooLarge);
    }

    #[test]
    fn content_type_must_be_exact_application_json() {
        for value in [
            "application/json; charset=utf-8",
            "Application/JSON",
            "text/plain",
            "application/json;",
        ] {
            let mut lines = fixed_lines(2);
            let index = lines
                .iter()
                .position(|line| line.starts_with("Content-Type:"))
                .expect("content type line");
            lines[index] = format!("Content-Type: {value}");
            let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
            expect_error(&buffer, BridgeHeadError::InvalidContentType);
        }

        let mut lines = fixed_lines(2);
        lines.retain(|line| !line.starts_with("Content-Type:"));
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::MissingContentType);

        let mut lines = fixed_lines(2);
        lines.push("Content-Type: application/json".to_string());
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::DuplicateContentType);
    }

    #[test]
    fn framing_controls_are_rejected() {
        for (name, value) in [
            ("Transfer-Encoding", "chunked"),
            ("TE", "trailers"),
            ("Trailer", "Content-Length"),
            ("Expect", "100-continue"),
            ("Upgrade", "h2c"),
            ("Proxy-Connection", "keep-alive"),
            ("Content-Encoding", "gzip"),
            ("Content-Range", "bytes 0-1/2"),
            ("Range", "bytes=0-1"),
        ] {
            let mut lines = fixed_lines(2);
            lines.push(format!("{name}: {value}"));
            let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
            expect_error(&buffer, BridgeHeadError::FramingControl);
        }

        let mut lines = fixed_lines(2);
        let index = lines
            .iter()
            .position(|line| line.starts_with("Connection:"))
            .expect("connection line");
        lines[index] = "Connection: close".to_string();
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::FramingControl);
    }

    #[test]
    fn unknown_headers_are_rejected() {
        for line in [
            "X-Forwarded-For: 127.0.0.1",
            "Cookie: session=1",
            "Proxy-Authorization: Basic Zm9v",
        ] {
            let mut lines = fixed_lines(2);
            lines.push(line.to_string());
            let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
            expect_error(&buffer, BridgeHeadError::UnknownHeader);
        }
    }

    #[test]
    fn duplicate_inert_header_is_rejected() {
        let mut lines = fixed_lines(2);
        lines.push("Accept: text/event-stream".to_string());
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::DuplicateHeader);
    }

    #[test]
    fn folded_headers_are_rejected() {
        let mut lines = fixed_lines(2);
        lines.push(" continued".to_string());
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::ObsFold);
    }

    #[test]
    fn bare_lf_and_bare_cr_are_rejected() {
        let lf_only = String::from_utf8(fixed_request(b"{}"))
            .expect("ascii request")
            .replace("\r\n", "\n");
        expect_error(lf_only.as_bytes(), BridgeHeadError::BareLineEnding);

        let head = String::from_utf8(fixed_request(b"{}")).expect("ascii request");
        let bare_cr = head.replace(
            "Connection: keep-alive\r\n",
            "Connection: keep-alive\rX\r\n",
        );
        expect_error(bare_cr.as_bytes(), BridgeHeadError::BareLineEnding);

        let bare_lf_inside = head.replace(
            "Accept-Encoding: identity\r\n",
            "Accept-Encoding: identity\n",
        );
        expect_error(bare_lf_inside.as_bytes(), BridgeHeadError::BareLineEnding);
    }

    #[test]
    fn illegal_head_bytes_are_rejected() {
        let head = String::from_utf8(fixed_request(b"{}")).expect("ascii request");
        for (needle, byte) in [
            ("text/event-stream", "text/\u{0}event-stream"),
            ("python-httpx/0.28.1", "python-\u{7f}ttpx/0.28.1"),
            ("text/event-stream", "text/\u{e9}vent-stream"),
        ] {
            let mutated = head.replace(needle, byte);
            expect_error(mutated.as_bytes(), BridgeHeadError::IllegalCharacter);
        }
    }

    #[test]
    fn canonical_header_spacing_is_enforced() {
        for replacement in [
            format!("Host:127.0.0.1:{PORT}"),
            format!("Host:  127.0.0.1:{PORT}"),
            format!("Host: 127.0.0.1:{PORT} "),
            format!("Host : 127.0.0.1:{PORT}"),
        ] {
            let mut lines = fixed_lines(2);
            lines[0] = replacement;
            let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
            expect_error(&buffer, BridgeHeadError::MalformedHead);
        }

        let mut lines = fixed_lines(2);
        let index = lines
            .iter()
            .position(|line| line.starts_with("Content-Type:"))
            .expect("content type line");
        lines[index] = "Content-Type: application/json ".to_string();
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::MalformedHead);
    }

    #[test]
    fn header_names_are_case_insensitive() {
        let mut lines = fixed_lines(2);
        for line in &mut lines {
            let (name, value) = line.split_once(": ").expect("header line");
            *line = format!("{}: {value}", name.to_ascii_lowercase());
        }
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        let head = expect_complete(&buffer);
        assert_eq!(head.credential().as_bytes(), TOKEN.as_bytes());
    }

    #[test]
    fn inert_metadata_is_optional() {
        let mut lines = fixed_lines(2);
        lines.retain(|line| {
            !line.starts_with("Accept:")
                && !line.starts_with("Accept-Encoding:")
                && !line.starts_with("User-Agent:")
                && !line.starts_with("Connection:")
        });
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        let head = expect_complete(&buffer);
        assert_eq!(head.body_len(), 2);
        assert_eq!(head.body_prefix(), b"{}");
    }

    #[test]
    fn too_many_headers_are_rejected() {
        let mut lines = fixed_lines(2);
        for index in 0..(MAX_HEADER_FIELDS - 7) {
            lines.push(format!("X-Extra-{index}: x"));
        }
        assert_eq!(lines.len(), MAX_HEADER_FIELDS + 1);
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, b"{}");
        expect_error(&buffer, BridgeHeadError::TooManyHeaders);
    }

    #[test]
    fn head_size_boundary_is_exact() {
        let exact = padded_head(MAX_HEAD_BYTES, 1);
        let head = expect_complete(&exact);
        assert_eq!(head.head_bytes(), MAX_HEAD_BYTES);
        assert_eq!(head.body_prefix().len(), 0);

        let over = padded_head(MAX_HEAD_BYTES + 1, 1);
        expect_error(&over, BridgeHeadError::HeadTooLarge);

        match parse_request_head(&exact[..MAX_HEAD_BYTES - 1], bound()) {
            Ok(HeadProgress::NeedMore) => {}
            Ok(HeadProgress::Complete(_)) => panic!("truncated head reported complete"),
            Err(error) => panic!("truncated head was refused: {error}"),
        }
        expect_error(&over[..MAX_HEAD_BYTES], BridgeHeadError::HeadTooLarge);
    }

    #[test]
    fn errors_are_static_and_never_echo_request_bytes() {
        let body_marker = "body-marker-raw-secret";
        let mut lines = fixed_lines(body_marker.len());
        lines[0] = format!("Host: 127.0.0.1:{}", PORT + 1);
        let buffer = assemble("POST", ROUTE, "HTTP/1.1", &lines, body_marker.as_bytes());
        let error = expect_error(&buffer, BridgeHeadError::InvalidHost);
        let display = format!("{error}");
        let debug = format!("{error:?}");
        let to_string = error.to_string();
        assert_eq!(display, error.code());
        assert_eq!(to_string, error.code());
        assert_eq!(debug, format!("BridgeHeadError({})", error.code()));
        for rendered in [display, debug, to_string] {
            assert!(!rendered.contains(TOKEN));
            assert!(!rendered.contains(body_marker));
            assert!(!rendered.contains(ROUTE));
        }
        assert_eq!(error.http_status(), 400);
    }

    #[test]
    fn every_error_has_a_static_code_and_status_class() {
        let errors = [
            BridgeHeadError::InvalidBound,
            BridgeHeadError::HeadTooLarge,
            BridgeHeadError::TooManyHeaders,
            BridgeHeadError::MalformedHead,
            BridgeHeadError::BareLineEnding,
            BridgeHeadError::IllegalCharacter,
            BridgeHeadError::ObsFold,
            BridgeHeadError::UnsupportedVersion,
            BridgeHeadError::MethodNotPost,
            BridgeHeadError::RouteNotChatCompletions,
            BridgeHeadError::MissingHost,
            BridgeHeadError::InvalidHost,
            BridgeHeadError::DuplicateHost,
            BridgeHeadError::MissingAuthorization,
            BridgeHeadError::InvalidAuthorization,
            BridgeHeadError::DuplicateAuthorization,
            BridgeHeadError::MissingContentLength,
            BridgeHeadError::InvalidContentLength,
            BridgeHeadError::DuplicateContentLength,
            BridgeHeadError::BodyTooLarge,
            BridgeHeadError::MissingContentType,
            BridgeHeadError::InvalidContentType,
            BridgeHeadError::DuplicateContentType,
            BridgeHeadError::DuplicateHeader,
            BridgeHeadError::FramingControl,
            BridgeHeadError::UnknownHeader,
            BridgeHeadError::BodyExceedsDeclaredLength,
        ];
        for error in errors {
            assert_eq!(format!("{error}"), error.code());
            assert_eq!(
                format!("{error:?}"),
                format!("BridgeHeadError({})", error.code())
            );
            assert!(matches!(
                error.http_status(),
                400 | 401 | 404 | 405 | 411 | 413 | 415 | 431 | 500 | 505
            ));
        }
    }
}
