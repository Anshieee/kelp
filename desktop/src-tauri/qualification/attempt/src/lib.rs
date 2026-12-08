#![forbid(unsafe_code)]
//! Standalone, offline-only single-use OIDC authorization attempt for the local
//! qualification callback (§§3–4 of
//! `KELP-LOCAL-QUALIFICATION-CONTRACT-2026-11-30.md`).
//!
//! This crate is a research slice outside the product tree. It performs no
//! network I/O: no listener, no socket bind, no browser launch, no TLS, no token
//! request, no discovery, no JWKS fetch, no IPC, no profile build and no issuer
//! process. It only constructs one attempt from a caller-supplied ephemeral
//! IPv4 loopback port and later parses one caller-supplied raw HTTP/1.1 header
//! block as pure bytes.
//!
//! The pinned values are immutable constants. There is no issuer override, no
//! redirect-scheme override, no authority parameter and no setter: the only
//! input is the nonzero port returned by an actual `127.0.0.1:0` bind.
//!
//! Lifecycle and custody:
//!
//! * [`Attempt::begin`] generates independent 32-byte random values for the
//!   PKCE verifier, `state` and `nonce`, encodes them as unpadded base64url and
//!   derives the S256 challenge. The verifier is held only inside the attempt.
//! * [`Attempt::authorization_url`] borrows the attempt and returns an
//!   [`AuthorizationUrl`] wrapper for a future explicit browser launcher. The
//!   wrapper deliberately implements neither `Debug` nor `Serialize` and wipes
//!   its buffer on drop.
//! * [`Attempt::consume`] takes `self` by value, so an attempt is processed
//!   exactly once at the type-system level. The raw header block is borrowed,
//!   never stored, echoed, logged or included in an error.
//! * Only a successful parse returns [`CodeExchange`], which is
//!   non-`Clone`, non-`Debug` and non-`Serialize`. Its getters borrow the
//!   retained values. The code, verifier and nonce are held in `Zeroizing`
//!   buffers and wiped when the exchange is dropped; `redirect_uri` is not
//!   confidential and is a plain owned string.
//!
//! The attempt is intentionally small and reusable: browser launch, the real
//! loopback listener and the token POST are separate future steps.
//!
//! # Compile-time properties
//!
//! The attempt and the URL are not printable:
//!
//! ```compile_fail
//! let attempt = qualification_attempt::Attempt::begin(49152).unwrap();
//! let _ = format!("{attempt:?}");
//! ```
//!
//! ```compile_fail
//! let attempt = qualification_attempt::Attempt::begin(49152).unwrap();
//! let url = attempt.authorization_url();
//! let _ = format!("{url:?}");
//! ```
//!
//! A success value is not printable either:
//!
//! ```compile_fail
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let attempt = qualification_attempt::Attempt::begin(49152)?;
//! let exchange = attempt.consume(b"")?;
//! let _ = format!("{exchange:?}");
//! # Ok(())
//! # }
//! ```
//!
//! Consumption is one-shot:
//!
//! ```compile_fail
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let attempt = qualification_attempt::Attempt::begin(49152)?;
//! let _first = attempt.consume(b"")?;
//! let _second = attempt.consume(b"")?; // use after move
//! # Ok(())
//! # }
//! ```

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// Pinned qualification issuer (exact, no trailing-slash drift).
pub const ISSUER: &str = "https://kelp-issuer.test:18443/realms/kelp-preview-qualification";
/// Pinned authorization endpoint: `<issuer>/protocol/openid-connect/auth`.
pub const AUTHORIZATION_ENDPOINT: &str =
    "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/protocol/openid-connect/auth";
/// Public OIDC native client id; also the ID-token audience and both tokens'
/// `azp`.
pub const CLIENT_ID: &str = "kelp-linux-qualification";
/// Exact callback path used for both authorization and future exchange.
pub const CALLBACK_PATH: &str = "/oauth/callback";
/// Protocol `openid` plus the four service scopes from contract §4.2.
pub const SCOPE: &str =
    "openid kelp.access kelp.consent.text kelp.inference.chat kelp.session.self";

/// Maximum accepted request line length, in bytes.
pub const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
/// Maximum accepted raw header-block length, in bytes. This is the whole input,
/// including the request line and the terminating `CRLF CRLF`.
pub const MAX_HEADER_BLOCK_BYTES: usize = 16 * 1024;
/// Maximum accepted callback query parameters after decoding.
pub const MAX_PARAMETERS: usize = 32;
/// Maximum accepted authorization-code length, in bytes.
pub const MAX_CODE_BYTES: usize = 8 * 1024;
/// Maximum accepted `state` length, in bytes.
pub const MAX_STATE_BYTES: usize = 512;
/// Maximum accepted `iss` length, in bytes.
pub const MAX_ISSUER_BYTES: usize = 2_048;

const TOKEN_BYTES: usize = 32;
const MAX_HEADER_FIELDS: usize = 64;
const HEX: &[u8; 16] = b"0123456789ABCDEF";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free attempt failure. No variant carries a request line,
/// query, code, state, nonce, verifier, host value or issuer value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AttemptError {
    /// The caller supplied port zero instead of an OS-assigned ephemeral port.
    InvalidPort,
    /// The system random source failed or repeatedly produced a collision.
    RandomFailure,
    /// The raw header block exceeded [`MAX_HEADER_BLOCK_BYTES`].
    HeadersTooLarge,
    /// The request line exceeded [`MAX_REQUEST_LINE_BYTES`].
    RequestLineTooLong,
    /// More than [`MAX_HEADER_FIELDS`] header fields were supplied.
    TooManyHeaders,
    /// More than [`MAX_PARAMETERS`] callback parameters were supplied.
    TooManyParameters,
    /// The header block did not end with an exact `CRLF CRLF` terminator.
    MissingHeaderTerminator,
    /// The request line did not have the exact `METHOD SP TARGET SP VERSION`
    /// shape.
    MalformedRequestLine,
    /// A line contained a bare `CR` or `LF` rather than `CRLF`.
    MalformedLineEnding,
    /// A header field did not have a valid token name followed immediately by
    /// a colon.
    MalformedHeader,
    /// A header field started with a space (obs-fold continuation).
    ObsFold,
    /// Bytes followed the header terminator (a body or trailing bytes).
    BodyNotAllowed,
    /// The request method was not `GET`.
    MethodNotGet,
    /// The request target was not origin-form (it did not begin with `/`).
    TargetNotOriginForm,
    /// The request version was not exactly `HTTP/1.1`.
    UnsupportedVersion,
    /// The exact [`CALLBACK_PATH`] was not requested.
    UnexpectedPath,
    /// The target had no query, or the query was structurally malformed.
    MalformedQuery,
    /// A percent escape was truncated or used a non-hex digit.
    InvalidPercentEncoding,
    /// Percent-decoded bytes were not valid UTF-8.
    InvalidUtf8,
    /// A raw or percent-decoded value contained a control character.
    ControlCharacter,
    /// A raw header-block byte was outside printable ASCII (above `0x7E`).
    NonAsciiHeader,
    /// A parameter name appeared more than once after strict decoding.
    DuplicateParameter,
    /// A parameter name outside the accepted callback set appeared.
    UnexpectedParameter,
    /// The callback was an OAuth error response (`error` was present).
    ErrorResponse,
    /// `code` was absent or empty.
    MissingCode,
    /// `state` was absent or empty.
    MissingState,
    /// `iss` was absent.
    MissingIssuer,
    /// `code` was too long or was not bounded visible ASCII.
    InvalidCode,
    /// `state` was too long or was not bounded visible ASCII.
    InvalidState,
    /// `state` did not match the attempt's generated value in constant time.
    StateMismatch,
    /// `iss` was not the exact pinned RFC 9207 issuer.
    IssuerMismatch,
    /// The `Host` field was absent or was not exactly `127.0.0.1:<port>`.
    InvalidHost,
    /// More than one `Host` field was supplied.
    DuplicateHost,
    /// A framing header (`Transfer-Encoding`, `Content-Length`, `Expect`,
    /// `Trailer`, `Upgrade`) made the request ambiguous.
    ForbiddenFraming,
}

impl AttemptError {
    /// Stable, non-secret code suitable for logs or transport.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidPort => "invalid_port",
            Self::RandomFailure => "random_failure",
            Self::HeadersTooLarge => "headers_too_large",
            Self::RequestLineTooLong => "request_line_too_long",
            Self::TooManyHeaders => "too_many_headers",
            Self::TooManyParameters => "too_many_parameters",
            Self::MissingHeaderTerminator => "missing_header_terminator",
            Self::MalformedRequestLine => "malformed_request_line",
            Self::MalformedLineEnding => "malformed_line_ending",
            Self::MalformedHeader => "malformed_header",
            Self::ObsFold => "obs_fold",
            Self::BodyNotAllowed => "body_not_allowed",
            Self::MethodNotGet => "method_not_get",
            Self::TargetNotOriginForm => "target_not_origin_form",
            Self::UnsupportedVersion => "unsupported_version",
            Self::UnexpectedPath => "unexpected_path",
            Self::MalformedQuery => "malformed_query",
            Self::InvalidPercentEncoding => "invalid_percent_encoding",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::ControlCharacter => "control_character",
            Self::NonAsciiHeader => "non_ascii_header",
            Self::DuplicateParameter => "duplicate_parameter",
            Self::UnexpectedParameter => "unexpected_parameter",
            Self::ErrorResponse => "error_response",
            Self::MissingCode => "missing_code",
            Self::MissingState => "missing_state",
            Self::MissingIssuer => "missing_issuer",
            Self::InvalidCode => "invalid_code",
            Self::InvalidState => "invalid_state",
            Self::StateMismatch => "state_mismatch",
            Self::IssuerMismatch => "issuer_mismatch",
            Self::InvalidHost => "invalid_host",
            Self::DuplicateHost => "duplicate_host",
            Self::ForbiddenFraming => "forbidden_framing",
        }
    }
}

impl core::fmt::Display for AttemptError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl core::fmt::Debug for AttemptError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "AttemptError({})", self.code())
    }
}

impl std::error::Error for AttemptError {}

// ---------------------------------------------------------------------------
// One-shot attempt
// ---------------------------------------------------------------------------

/// One authorization attempt, bound to an already-bound ephemeral IPv4
/// loopback port.
///
/// The type deliberately implements neither `Debug`, `Clone` nor `Serialize`.
/// The verifier, `state` and `nonce` are held in zeroizing buffers. Dropping
/// the attempt without a successful [`Attempt::consume`] wipes them.
pub struct Attempt {
    port: u16,
    redirect_uri: String,
    state: Zeroizing<String>,
    nonce: Zeroizing<String>,
    verifier: Zeroizing<String>,
}

impl Attempt {
    /// Construct the single attempt for `port`.
    ///
    /// `port` must be a nonzero port assigned by the OS for a previous
    /// `127.0.0.1:0` bind. This function does not bind anything and does not
    /// verify that the port is currently owned by the caller.
    pub fn begin(port: u16) -> Result<Self, AttemptError> {
        if port == 0 {
            return Err(AttemptError::InvalidPort);
        }
        let rng = SystemRandom::new();
        let verifier = random_token(&rng, &[])?;
        let state = random_token(&rng, &[verifier.as_str()])?;
        let nonce = random_token(&rng, &[verifier.as_str(), state.as_str()])?;
        Ok(Self {
            port,
            redirect_uri: format!("http://127.0.0.1:{port}{CALLBACK_PATH}"),
            state,
            nonce,
            verifier,
        })
    }

    /// Build the exact authorization URL for a future explicit browser
    /// launcher.
    ///
    /// The returned wrapper borrows nothing from the attempt, but it is not
    /// printable and wipes its buffer on drop. The URL contains the one-use
    /// `state`, `nonce` and S256 challenge, but never the PKCE verifier.
    pub fn authorization_url(&self) -> AuthorizationUrl {
        let challenge = Zeroizing::new(s256_challenge(self.verifier.as_str()));
        let mut url = Zeroizing::new(String::with_capacity(512));
        url.push_str(AUTHORIZATION_ENDPOINT);
        url.push_str("?client_id=");
        push_form_component(&mut url, CLIENT_ID);
        url.push_str("&response_type=code&scope=");
        push_form_component(&mut url, SCOPE);
        url.push_str("&redirect_uri=");
        push_form_component(&mut url, &self.redirect_uri);
        url.push_str("&state=");
        push_form_component(&mut url, self.state.as_str());
        url.push_str("&nonce=");
        push_form_component(&mut url, self.nonce.as_str());
        url.push_str("&code_challenge=");
        push_form_component(&mut url, challenge.as_str());
        url.push_str("&code_challenge_method=S256");
        AuthorizationUrl(url)
    }

    /// Consume the attempt exactly once and validate one raw HTTP/1.1 header
    /// block.
    ///
    /// `raw` must be the complete bytes from the loopback connection up to and
    /// including the blank line, with no body and no trailing bytes. Nothing is
    /// read from a socket here.
    ///
    /// On success the returned [`CodeExchange`] owns the retained code,
    /// verifier, redirect URI and nonce. On failure the attempt and all of its
    /// confidential buffers are dropped and wiped.
    pub fn consume(self, raw: &[u8]) -> Result<CodeExchange, AttemptError> {
        let Self {
            port,
            redirect_uri,
            state,
            nonce,
            verifier,
        } = self;
        let ParsedCallback { code } = parse_request(raw, port, state.as_str())?;
        Ok(CodeExchange {
            code,
            verifier,
            redirect_uri,
            nonce,
        })
    }
}

/// Authorization URL for a future explicit browser launcher.
///
/// Deliberately implements neither `Debug` nor `Serialize`; the inner buffer
/// is wiped on drop. Use [`AuthorizationUrl::as_str`] only at the point where
/// the URL is handed to the browser launcher.
pub struct AuthorizationUrl(Zeroizing<String>);

impl AuthorizationUrl {
    /// Borrow the URL text. Do not log it: it contains one-use protocol
    /// values.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Successfully validated single-use callback material.
///
/// The type deliberately implements neither `Debug`, `Clone` nor `Serialize`.
/// `code`, `verifier` and `nonce` are held in zeroizing buffers and wiped when
/// the exchange is dropped. The getters borrow rather than transfer ownership;
/// a downstream token request must copy only what it needs into its own
/// zeroizing request buffer and must not log these values.
pub struct CodeExchange {
    code: Zeroizing<String>,
    verifier: Zeroizing<String>,
    redirect_uri: String,
    nonce: Zeroizing<String>,
}

impl CodeExchange {
    /// Borrow the bounded ASCII authorization code.
    pub fn code(&self) -> &str {
        self.code.as_str()
    }

    /// Borrow the original PKCE verifier for the future token request.
    pub fn verifier(&self) -> &str {
        self.verifier.as_str()
    }

    /// Borrow the exact redirect URI that must be sent byte-for-byte on the
    /// future token request.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Borrow the original nonce for downstream ID-token validation.
    pub fn nonce(&self) -> &str {
        self.nonce.as_str()
    }
}

// ---------------------------------------------------------------------------
// Randomness and PKCE
// ---------------------------------------------------------------------------

fn random_token(rng: &SystemRandom, excluded: &[&str]) -> Result<Zeroizing<String>, AttemptError> {
    for _ in 0..8 {
        let mut bytes = [0_u8; TOKEN_BYTES];
        rng.fill(&mut bytes)
            .map_err(|_| AttemptError::RandomFailure)?;
        let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes));
        bytes.zeroize();
        if excluded.iter().all(|value| *value != token.as_str()) {
            return Ok(token);
        }
    }
    Err(AttemptError::RandomFailure)
}

fn s256_challenge(verifier: &str) -> String {
    let digest = digest(&SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest.as_ref())
}

fn push_form_component(output: &mut String, value: &str) {
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                output.push(char::from(byte));
            }
            b' ' => output.push_str("%20"),
            _ => {
                output.push('%');
                output.push(char::from(HEX[usize::from(byte >> 4)]));
                output.push(char::from(HEX[usize::from(byte & 0x0F)]));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Raw HTTP/1.1 header-block parsing
// ---------------------------------------------------------------------------

struct ParsedCallback {
    code: Zeroizing<String>,
}

fn parse_request(
    raw: &[u8],
    port: u16,
    expected_state: &str,
) -> Result<ParsedCallback, AttemptError> {
    if raw.len() > MAX_HEADER_BLOCK_BYTES {
        return Err(AttemptError::HeadersTooLarge);
    }
    let Some(terminator) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
        return Err(AttemptError::MissingHeaderTerminator);
    };
    if terminator + 4 != raw.len() {
        return Err(AttemptError::BodyNotAllowed);
    }
    let block = &raw[..terminator];

    for &byte in block {
        if byte == b'\r' || byte == b'\n' {
            continue;
        }
        if byte >= 0x80 {
            return Err(AttemptError::NonAsciiHeader);
        }
        if byte < 0x20 || byte == 0x7F {
            return Err(AttemptError::ControlCharacter);
        }
    }

    let lines = split_crlf(block)?;
    let (request_line, header_lines) = lines
        .split_first()
        .ok_or(AttemptError::MalformedRequestLine)?;
    let request_line = *request_line;
    if request_line.len() > MAX_REQUEST_LINE_BYTES {
        return Err(AttemptError::RequestLineTooLong);
    }
    if request_line.is_empty() {
        return Err(AttemptError::MalformedRequestLine);
    }

    let mut parts = request_line.split(|&byte| byte == b' ');
    let method = parts.next().ok_or(AttemptError::MalformedRequestLine)?;
    let target = parts.next().ok_or(AttemptError::MalformedRequestLine)?;
    let version = parts.next().ok_or(AttemptError::MalformedRequestLine)?;
    if parts.next().is_some() {
        return Err(AttemptError::MalformedRequestLine);
    }
    if method != &b"GET"[..] {
        return Err(AttemptError::MethodNotGet);
    }
    if version != &b"HTTP/1.1"[..] {
        return Err(AttemptError::UnsupportedVersion);
    }
    if target.is_empty() || target.first() != Some(&b'/') {
        return Err(AttemptError::TargetNotOriginForm);
    }
    if target.contains(&b'#') {
        return Err(AttemptError::MalformedQuery);
    }
    let Some(query_start) = target.iter().position(|&byte| byte == b'?') else {
        return Err(AttemptError::MalformedQuery);
    };
    if &target[..query_start] != CALLBACK_PATH.as_bytes() {
        return Err(AttemptError::UnexpectedPath);
    }
    let query = &target[query_start + 1..];
    if query.contains(&b'#') {
        return Err(AttemptError::MalformedQuery);
    }

    if header_lines.len() > MAX_HEADER_FIELDS {
        return Err(AttemptError::TooManyHeaders);
    }
    let mut host: Option<&[u8]> = None;
    for line in header_lines {
        let line = *line;
        if line.is_empty() {
            return Err(AttemptError::MalformedHeader);
        }
        if line[0] == b' ' || line[0] == b'\t' {
            return Err(AttemptError::ObsFold);
        }
        let Some(colon) = line.iter().position(|&byte| byte == b':') else {
            return Err(AttemptError::MalformedHeader);
        };
        let name = &line[..colon];
        if name.is_empty() || !name.iter().all(|&byte| is_tchar(byte)) {
            return Err(AttemptError::MalformedHeader);
        }
        let value = trim_spaces(&line[colon + 1..]);
        if name.eq_ignore_ascii_case(b"host") {
            if host.is_some() {
                return Err(AttemptError::DuplicateHost);
            }
            host = Some(value);
        } else if name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"content-length")
            || name.eq_ignore_ascii_case(b"expect")
            || name.eq_ignore_ascii_case(b"trailer")
            || name.eq_ignore_ascii_case(b"upgrade")
        {
            return Err(AttemptError::ForbiddenFraming);
        }
    }
    let Some(host) = host else {
        return Err(AttemptError::InvalidHost);
    };
    let expected_host = format!("127.0.0.1:{port}");
    if host != expected_host.as_bytes() {
        return Err(AttemptError::InvalidHost);
    }

    parse_callback_query(query, expected_state)
}

fn split_crlf(block: &[u8]) -> Result<Vec<&[u8]>, AttemptError> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index + 1 < block.len() {
        if block[index] == b'\r' && block[index + 1] == b'\n' {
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
    for line in &lines {
        if line.contains(&b'\r') || line.contains(&b'\n') {
            return Err(AttemptError::MalformedLineEnding);
        }
    }
    Ok(lines)
}

fn is_tchar(byte: u8) -> bool {
    matches!(
        byte,
        b'!'
            | b'#'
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

fn trim_spaces(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|&byte| byte != b' ')
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|&byte| byte != b' ')
        .map_or(start, |index| index + 1);
    &value[start..end]
}

fn parse_callback_query(
    query: &[u8],
    expected_state: &str,
) -> Result<ParsedCallback, AttemptError> {
    if query.is_empty() {
        return Err(AttemptError::MissingCode);
    }
    let mut pairs: Vec<(Zeroizing<String>, Zeroizing<String>)> = Vec::new();
    for segment in query.split(|&byte| byte == b'&') {
        if segment.is_empty() {
            return Err(AttemptError::MalformedQuery);
        }
        let Some(equals) = segment.iter().position(|&byte| byte == b'=') else {
            return Err(AttemptError::MalformedQuery);
        };
        let name = percent_decode(&segment[..equals])?;
        let value = percent_decode(&segment[equals + 1..])?;
        if name.is_empty() {
            return Err(AttemptError::MalformedQuery);
        }
        if pairs.len() >= MAX_PARAMETERS {
            return Err(AttemptError::TooManyParameters);
        }
        if pairs
            .iter()
            .any(|(existing, _)| existing.as_str() == name.as_str())
        {
            return Err(AttemptError::DuplicateParameter);
        }
        pairs.push((name, value));
    }

    if pairs.iter().any(|(name, _)| name.as_str() == "error") {
        return Err(AttemptError::ErrorResponse);
    }

    let mut code = None;
    let mut state = None;
    let mut issuer = None;
    for (name, value) in pairs {
        match name.as_str() {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "iss" => issuer = Some(value),
            // Keycloak may echo a session detail. It is never authority and is
            // deliberately ignored after the duplicate check above.
            "session_state" => {}
            _ => return Err(AttemptError::UnexpectedParameter),
        }
    }

    let Some(code) = code else {
        return Err(AttemptError::MissingCode);
    };
    let Some(state) = state else {
        return Err(AttemptError::MissingState);
    };
    let Some(issuer) = issuer else {
        return Err(AttemptError::MissingIssuer);
    };

    if code.as_str().is_empty() {
        return Err(AttemptError::MissingCode);
    }
    if code.len() > MAX_CODE_BYTES
        || !code
            .as_str()
            .bytes()
            .all(|byte| (0x21..=0x7E).contains(&byte))
    {
        return Err(AttemptError::InvalidCode);
    }
    if state.as_str().is_empty() {
        return Err(AttemptError::MissingState);
    }
    if state.len() > MAX_STATE_BYTES
        || !state.as_str().is_ascii()
        || !state
            .as_str()
            .bytes()
            .all(|byte| (0x21..=0x7E).contains(&byte))
    {
        return Err(AttemptError::InvalidState);
    }
    if !constant_time_eq(state.as_str(), expected_state) {
        return Err(AttemptError::StateMismatch);
    }
    if issuer.len() > MAX_ISSUER_BYTES || !issuer.as_str().is_ascii() || issuer.as_str() != ISSUER {
        return Err(AttemptError::IssuerMismatch);
    }
    Ok(ParsedCallback { code })
}

fn percent_decode(input: &[u8]) -> Result<Zeroizing<String>, AttemptError> {
    let mut decoded: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::with_capacity(input.len()));
    let mut index = 0;
    while index < input.len() {
        match input[index] {
            b'%' => {
                if index + 2 >= input.len() {
                    return Err(AttemptError::InvalidPercentEncoding);
                }
                let high = hex_value(input[index + 1])?;
                let low = hex_value(input[index + 2])?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    if decoded.iter().any(|&byte| byte < 0x20 || byte == 0x7F) {
        return Err(AttemptError::ControlCharacter);
    }
    if std::str::from_utf8(&decoded).is_err() {
        return Err(AttemptError::InvalidUtf8);
    }
    let bytes = std::mem::take(&mut *decoded);
    let value = String::from_utf8(bytes).map_err(|_| AttemptError::InvalidUtf8)?;
    Ok(Zeroizing::new(value))
}

fn hex_value(byte: u8) -> Result<u8, AttemptError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(AttemptError::InvalidPercentEncoding),
    }
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}
