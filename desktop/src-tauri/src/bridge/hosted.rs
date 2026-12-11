//! Validated Hosted origin, bounded response reads, and byte-oriented SSE
//! framing.
//!
//! The Hosted backend address comes from `KELP_SERVER_URL`. It is parsed once,
//! strictly, into a [`HostedOrigin`]: `https` plus a canonical DNS/IPv4/IPv6 host
//! and an optional explicit port. Plain `http` is accepted only for the
//! loopback literals `127.0.0.1`, `::1` and `localhost`, in debug and release
//! alike, so a packaged tester build can talk to the local server without the
//! compile-time `local-dev` feature. Any other cleartext host is refused. The
//! parser never trims, lowercases, percent-decodes, or otherwise normalizes
//! its input: a spelling that a URL parser would silently rewrite (uppercase
//! host, `:443`, a path, userinfo, a query, a fragment, a trailing dot) is
//! refused instead. An override that fails to parse is not kept anywhere and
//! never reaches a request builder; the bridge answers one fixed error.
//!
//! REST and session bodies are read through [`BoundedBody`], which counts the
//! bytes actually accumulated (never `Content-Length`) and refuses to grow
//! past [`REST_BODY_LIMIT`]. The caller additionally applies
//! [`REST_TIMEOUT`].
//!
//! SSE bodies are chunked at arbitrary byte boundaries, so a multi-byte UTF-8
//! sequence or a frame delimiter can be split across reads. [`SseFrames`]
//! buffers bytes, finds the wire's `\n\n` boundary first, and decodes UTF-8
//! exactly once per complete frame. An incomplete frame is bounded before the
//! buffer grows past [`STREAM_FRAME_LIMIT`].

use std::fmt;
use std::time::Duration;

use reqwest::Url;

/// Bound for one non-streaming Hosted REST or session response.
pub(super) const REST_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// Overall deadline for one Hosted REST or session request.
pub(super) const REST_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for establishing a Hosted connection, including TLS.
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Deadline for receiving the HTTP response headers of one Hosted SSE
/// subscription. The body itself is long-lived and is not bounded by this.
pub(super) const STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(15);
/// Bound for one incomplete Hosted SSE frame held across reads.
pub(super) const STREAM_FRAME_LIMIT: usize = 1024 * 1024;

/// The only cleartext hosts this bridge accepts. This is the single place the
/// loopback decision is made, shared by origin parsing and runtime Local mode.
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

fn is_loopback_host(host: &str) -> bool {
    LOOPBACK_HOSTS.contains(&host)
}

/// Why a configured Hosted address is not usable. No variant carries the raw
/// override, so neither `Display` nor `Debug` can expose it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostedOriginError {
    /// The value is not a canonical origin this bridge is willing to dial.
    NotCanonical,
    /// A cleartext loopback origin was configured outside a debug build.
    CleartextDenied,
}

impl fmt::Display for HostedOriginError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotCanonical => "the hosted origin is not a canonical https origin",
            Self::CleartextDenied => "cleartext loopback is only available in debug builds",
        })
    }
}

/// One validated Hosted origin. The canonical text is the only spelling that
/// ever reaches a request, an `Origin` header, or the webview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostedOrigin {
    scheme: &'static str,
    host: String,
    port: Option<u16>,
    text: String,
}

impl HostedOrigin {
    /// Parse the configured value as this build accepts it. Cleartext is
    /// limited to the loopback literals by the host check below, so a release
    /// package can reach the local server without the compile-time feature.
    pub(super) fn parse(raw: &str) -> Result<Self, HostedOriginError> {
        Self::parse_with_cleartext(raw, true)
    }

    /// Parse with an explicit policy for loopback cleartext, so the stricter
    /// refusal is testable. Non-loopback cleartext is always refused.
    pub(super) fn parse_with_cleartext(
        raw: &str,
        allow_cleartext_loopback: bool,
    ) -> Result<Self, HostedOriginError> {
        // No ambient normalization: only visible ASCII, and at most the one
        // trailing slash old configurations may carry. Two slashes are a path
        // (`//`), not a canonical spelling.
        if raw.is_empty()
            || !raw.is_ascii()
            || raw
                .bytes()
                .any(|byte| byte < 0x21 || byte == 0x7f || byte == b'\\' || byte == b'%')
        {
            return Err(HostedOriginError::NotCanonical);
        }
        let trimmed = raw.strip_suffix('/').unwrap_or(raw);
        if trimmed.ends_with('/') || trimmed.is_empty() {
            return Err(HostedOriginError::NotCanonical);
        }

        let (scheme, authority) = trimmed
            .split_once("://")
            .ok_or(HostedOriginError::NotCanonical)?;
        if scheme != "https" && scheme != "http" {
            return Err(HostedOriginError::NotCanonical);
        }
        // A path, userinfo, query, or fragment would make the origin
        // ambiguous; `//` and `@` have no place in a canonical authority.
        if authority.is_empty()
            || authority.contains('/')
            || authority.contains('@')
            || authority.contains('?')
            || authority.contains('#')
        {
            return Err(HostedOriginError::NotCanonical);
        }

        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            // Bracketed IPv6. Only the loopback literal is admitted by the
            // host check below; the canonical text keeps its brackets.
            let (host, suffix) = rest.split_once(']').ok_or(HostedOriginError::NotCanonical)?;
            let port = match suffix {
                "" => None,
                _ => Some(parse_port(
                    suffix.strip_prefix(':').ok_or(HostedOriginError::NotCanonical)?,
                )?),
            };
            (host, port)
        } else {
            if authority.matches(':').count() > 1 {
                return Err(HostedOriginError::NotCanonical);
            }
            match authority.rsplit_once(':') {
                Some((host, port)) => (host, Some(parse_port(port)?)),
                None => (authority, None),
            }
        };
        if !is_canonical_host(host) {
            return Err(HostedOriginError::NotCanonical);
        }

        match scheme {
            "https" => {
                // An explicit default port is the same URL after ambient
                // normalization, so it is not a canonical spelling here.
                if port == Some(443) {
                    return Err(HostedOriginError::NotCanonical);
                }
            }
            "http" => {
                // The one cleartext exception: a loopback literal. Every other
                // http host fails closed, and the opt-in still gates the
                // loopback form for the stricter test policy.
                if !is_loopback_host(host) || !allow_cleartext_loopback {
                    return Err(HostedOriginError::CleartextDenied);
                }
                if port.is_none() || port == Some(80) {
                    return Err(HostedOriginError::NotCanonical);
                }
            }
            _ => return Err(HostedOriginError::NotCanonical),
        }

        let scheme: &'static str = if scheme == "https" { "https" } else { "http" };
        let display_host = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
        let text = match port {
            Some(port) => format!("{scheme}://{display_host}:{port}"),
            None => format!("{scheme}://{display_host}"),
        };
        Ok(Self {
            scheme,
            host: host.to_string(),
            port,
            text,
        })
    }

    /// The canonical `scheme://host[:port]` spelling.
    pub(super) fn as_str(&self) -> &str {
        &self.text
    }

    /// True for the loopback cleartext target that must behave like Local:
    /// same label, same UI wording, same owner-token authentication.
    pub(super) fn is_local_runtime(&self) -> bool {
        self.scheme == "http" && is_loopback_host(&self.host)
    }

    /// Build one origin-form request URL and re-check that the URL parser did
    /// not reach a different origin. A path that is not origin-form, or any
    /// normalization that changed scheme/host/port, returns `None`.
    pub(super) fn url_for(&self, path: &str) -> Option<Url> {
        // Origin-form only: no absolute URL, no scheme-relative path, no
        // fragment or backslash. A space or a control byte would be
        // percent-encoded by the URL parser behind our back, so it is refused
        // rather than silently rewritten into a different request target.
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.contains(['#', '\\'])
            || path.bytes().any(|byte| byte < 0x21 || byte >= 0x7f)
        {
            return None;
        }
        let url = Url::parse(&format!("{}{}", self.text, path)).ok()?;
        // IPv6 hosts may be reported with or without their URL brackets.
        let host_matches = url.host_str().is_some_and(|actual| {
            actual == self.host
                || actual
                    .strip_prefix('[')
                    .and_then(|host| host.strip_suffix(']'))
                    == Some(self.host.as_str())
        });
        if url.scheme() != self.scheme
            || !host_matches
            || url.port() != self.port
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        Some(url)
    }
}

/// A port is canonical decimal: no sign, no leading zero, in `1..=65535`.
fn parse_port(text: &str) -> Result<u16, HostedOriginError> {
    if text.is_empty()
        || text.len() > 5
        || !text.bytes().all(|byte| byte.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return Err(HostedOriginError::NotCanonical);
    }
    let port: u32 = text.parse().map_err(|_| HostedOriginError::NotCanonical)?;
    if !(1..=65535).contains(&port) {
        return Err(HostedOriginError::NotCanonical);
    }
    Ok(port as u16)
}

/// A host is canonical when it is already the lowercase ASCII spelling a URL
/// parser would keep: no uppercase, no trailing dot, no empty or hyphen-edge
/// label, and a dotted-quad is a valid IPv4 literal.
fn is_canonical_host(host: &str) -> bool {
    // The loopback literals are exact spellings, including bare IPv6 ::1.
    if is_loopback_host(host) {
        return true;
    }
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let valid_label = |label: &&str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    if !labels.iter().all(valid_label) {
        return false;
    }
    let numeric = labels
        .iter()
        .all(|label| label.bytes().all(|byte| byte.is_ascii_digit()));
    if !numeric {
        return true;
    }
    labels.len() == 4
        && labels.iter().all(|octet| {
            octet.len() <= 3
                && (octet.len() == 1 || !octet.starts_with('0'))
                && octet
                    .parse::<u16>()
                    .map(|value| value <= 255)
                    .unwrap_or(false)
        })
}

/// Why one bounded body read failed. Fixed variants only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BodyError {
    TooLarge,
    Transport,
    Timeout,
}

/// Byte accumulator that refuses to pass its configured cap.
///
/// The check uses the bytes actually received, not a declared
/// `Content-Length`, and a refused chunk appends nothing.
pub(super) struct BoundedBody {
    limit: usize,
    bytes: Vec<u8>,
}

impl BoundedBody {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<(), BodyError> {
        if self.bytes.len().saturating_add(chunk.len()) > self.limit {
            return Err(BodyError::TooLarge);
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Read a response body under one accumulation cap. Transport faults collapse
/// to a fixed variant; the caller never sees a `reqwest::Error`.
pub(super) async fn read_body(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BodyError> {
    let mut body = BoundedBody::new(limit);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => body.push(&chunk)?,
            Ok(None) => return Ok(body.into_bytes()),
            Err(_) => return Err(BodyError::Transport),
        }
    }
}

/// Read a response body under one absolute deadline. The caller computes the
/// deadline once for the whole exchange (headers and body), so a slow header
/// phase consumes the same budget as a slow body rather than starting a second
/// independent timer.
pub(super) async fn read_body_until(
    response: &mut reqwest::Response,
    limit: usize,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, BodyError> {
    match tokio::time::timeout_at(deadline, read_body(response, limit)).await {
        Ok(result) => result,
        Err(_) => Err(BodyError::Timeout),
    }
}

/// Why one SSE chunk could not be framed. Fixed variants only; no bytes are
/// carried outward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameError {
    TooLarge,
    InvalidUtf8,
}

/// Byte-oriented SSE framer for the existing `\n\n` wire format.
///
/// Chunks may split a frame, a delimiter, or one multi-byte UTF-8 sequence.
/// Only a complete frame is decoded, and it is decoded strictly; the buffer
/// never grows past `limit + 2` bytes before the delimiter is examined.
pub(super) struct SseFrames {
    buffer: Vec<u8>,
    limit: usize,
}

impl SseFrames {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            buffer: Vec::new(),
            limit,
        }
    }

    /// Append one chunk and return every complete frame it finished.
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>, FrameError> {
        let mut frames = Vec::new();
        let mut remaining = chunk;
        while !remaining.is_empty() {
            // Leave room for the delimiter only: an incomplete frame may not
            // grow past the bound.
            let room = self
                .limit
                .saturating_add(2)
                .saturating_sub(self.buffer.len());
            if room == 0 {
                return Err(FrameError::TooLarge);
            }
            let take = room.min(remaining.len());
            self.buffer.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];

            loop {
                let Some(end) = frame_end(&self.buffer) else {
                    break;
                };
                let rest = self.buffer.split_off(end + 2);
                let frame = std::mem::replace(&mut self.buffer, rest);
                let text =
                    std::str::from_utf8(&frame[..end]).map_err(|_| FrameError::InvalidUtf8)?;
                frames.push(text.to_string());
            }

            if self.buffer.len() > self.limit {
                return Err(FrameError::TooLarge);
            }
        }
        Ok(frames)
    }
}

fn frame_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|pair| pair == b"\n\n")
}
