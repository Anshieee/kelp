//! HTTP/SSE bridge between the webview and `chat/api.py`.
//!
//! The webview cannot call the server directly: there is no CORS layer, and the
//! server's CSRF gate compares `Origin` to `Host` and rejects non-http schemes,
//! so a `tauri://` origin fails twice over. Rust makes the calls instead, keeps
//! the cookie jar, and forwards SSE frames as Tauri events.
//!
//! The Hosted address in `KELP_SERVER_URL` is parsed once into a strict
//! canonical origin (see [`hosted`]); an invalid override fails closed and no
//! request is attempted with it.
//!
//! Two locks are shared by every path: the Hosted committed-session lock
//! (`HostedBridge::session`) and the stream registry
//! (`StreamRegistry::current`). They are always taken in that order — session
//! first, registry second — and neither is held across an `.await`. The
//! sign-in attempt epoch orders competing publications. A separate committed
//! generation changes only when sign-in or sign-out swaps the client and
//! drains the stream registry. A Hosted WebView presents that generation on
//! each REST/open/close invoke, and the native session lock orders validation
//! and admission against transitions. A stale WebView cannot use the new
//! client or replace or cancel a stream registered under the new generation.
//!
//! The bearer is used once, in `bridge_sign_in`. Nothing else carries it.

mod hosted;

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::HeaderValue;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{Emitter, State};
use tokio::time::Instant;

#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
use crate::local_transport::{LocalTransport, LocalTransportError};

const SERVER_ENV: &str = "KELP_SERVER_URL";
/// The fixed non-URL label the Hosted backend reports when the configured
/// origin is missing or invalid. The raw override is never surfaced.
const HOSTED_UNAVAILABLE_LABEL: &str = "unavailable";
/// Bound for one sign-in bearer. Every token this server issues is far
/// shorter; a larger value is refused before a request is built.
const MAX_BEARER_LEN: usize = 4096;
/// Bound for one CSRF token read from the accepted cookie jar.
const MAX_CSRF_LEN: usize = 512;
/// Bound for one session cookie value read from the accepted cookie jar.
const MAX_SESSION_COOKIE_LEN: usize = 4096;
/// The fixed non-URL label the Local backend reports to the webview.
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
const LOCAL_SERVER_LABEL: &str = "local";
/// Bound for one incomplete Local SSE frame held across reads.
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
const LOCAL_STREAM_FRAME_LIMIT: usize = 1024 * 1024;
/// Debug builds talk to a local `make serve` instance. Release builds default
/// to the https placeholder and fail closed (a connection error, not a silent
/// cleartext dial) until the operator sets KELP_SERVER_URL — a packaged app
/// must never default to loopback in production.
#[cfg(debug_assertions)]
const DEFAULT_SERVER: &str = "http://127.0.0.1:8000";
#[cfg(not(debug_assertions))]
const DEFAULT_SERVER: &str = "https://kelp.example.com";

/// A failure the webview can render without parsing HTTP itself.
#[derive(Debug, Serialize)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl ApiError {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            code: "transport".into(),
            message: message.into(),
            retryable: true,
        }
    }

    /// Read the server's `{ok:false, error:{...}}` envelope.
    fn from_body(status: u16, body: &Value) -> Self {
        let error = body.get("error").cloned().unwrap_or(Value::Null);
        let text = |key: &str, fallback: &str| {
            error
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_string()
        };
        Self {
            status,
            code: text("code", "request_failed"),
            message: text("message", "The request did not go through."),
            retryable: error
                .get("retryable")
                .and_then(Value::as_bool)
                .unwrap_or(status >= 500 || status == 429),
        }
    }

    /// A missing or invalid `KELP_SERVER_URL`. No request is attempted.
    fn hosted_unconfigured() -> Self {
        Self {
            status: 0,
            code: "hosted_unconfigured".into(),
            message: "The desktop has no valid hosted server address.".into(),
            retryable: false,
        }
    }

    /// Fixed transport failure: no URL, error text, or body.
    fn hosted_transport() -> Self {
        Self::transport("The server did not answer.")
    }

    /// Fixed read deadline: the body did not finish in time.
    fn hosted_timeout() -> Self {
        Self::transport("The server took too long to answer.")
    }

    /// A redirect is not part of the Hosted contract and is never followed or
    /// interpreted as success.
    fn hosted_unexpected_redirect() -> Self {
        Self {
            status: 502,
            code: "unexpected_redirect".into(),
            message: "The server returned an unexpected redirect.".into(),
            retryable: false,
        }
    }

    fn hosted_response_too_large() -> Self {
        Self {
            status: 502,
            code: "response_too_large".into(),
            message: "The server response was too large.".into(),
            retryable: false,
        }
    }

    /// A 2xx sign-in that did not carry the documented `{ok:true}` envelope.
    fn hosted_invalid_response() -> Self {
        Self {
            status: 502,
            code: "invalid_response".into(),
            message: "The server did not return a sign-in session.".into(),
            retryable: false,
        }
    }

    /// A sign-in proof that cannot be put on the wire as a header value. The
    /// rejected value is never echoed, length-counted, or otherwise surfaced.
    fn hosted_invalid_credential() -> Self {
        Self {
            status: 400,
            code: "invalid_credential".into(),
            message: "The sign-in credential is not usable.".into(),
            retryable: false,
        }
    }

    /// A sign-in that finished after a newer attempt or a sign-out superseded
    /// it. The candidate jar is discarded; the current state is untouched.
    fn hosted_sign_in_superseded() -> Self {
        Self {
            status: 409,
            code: "sign_in_superseded".into(),
            message: "The sign-in was replaced by a newer request.".into(),
            retryable: false,
        }
    }

    fn hosted_generation_required() -> Self {
        Self {
            status: 400,
            code: "hosted_generation_required".into(),
            message: "A hosted session generation is required.".into(),
            retryable: false,
        }
    }

    fn hosted_session_changed() -> Self {
        Self {
            status: 409,
            code: "hosted_session_changed".into(),
            message: "The hosted session changed.".into(),
            retryable: false,
        }
    }

    /// The native session cannot be read, advanced, or replaced: its lock is
    /// poisoned, a counter is exhausted, or a replacement client could not
    /// be built. Fixed local refusal, never a receipt: the identity was not
    /// swapped and no remote revocation was sent.
    fn hosted_session_unavailable() -> Self {
        Self {
            status: 500,
            code: "session_unavailable".into(),
            message: "The desktop could not reach its saved session.".into(),
            retryable: false,
        }
    }

    /// The stream registry cannot admit an open or close because its lock is
    /// poisoned. A fixed local refusal raised before a request is built or a
    /// task is spawned — never a transport error, and not retryable: the
    /// registry stays poisoned for the life of the process.
    fn hosted_stream_registry_unavailable() -> Self {
        Self {
            status: 500,
            code: "stream_registry_unavailable".into(),
            message: "The desktop could not reach its live streams.".into(),
            retryable: false,
        }
    }

    fn from_body_read(error: hosted::BodyError) -> Self {
        match error {
            hosted::BodyError::TooLarge => Self::hosted_response_too_large(),
            hosted::BodyError::Timeout => Self::hosted_timeout(),
            hosted::BodyError::Transport => Self::hosted_transport(),
        }
    }
}

/// Fixed Local refusals. None of these ever includes a URL, transport error,
/// credential, or header value.
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
impl ApiError {
    fn fixed(status: u16, code: &str, message: &str, retryable: bool) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            retryable,
        }
    }

    fn local_transport() -> Self {
        Self::fixed(
            0,
            "local_transport",
            "The local sidecar did not answer.",
            true,
        )
    }

    fn local_unavailable() -> Self {
        Self::fixed(
            0,
            "local_unavailable",
            "The local sidecar is not running.",
            false,
        )
    }

    /// A Local 401 is remapped away from 401 so the webview never offers the
    /// hosted sign-in prompt for a Rust-owned owner credential.
    fn local_auth_failed() -> Self {
        Self::fixed(
            500,
            "local_auth_failed",
            "The local sidecar rejected the desktop owner credential.",
            false,
        )
    }

    fn local_sign_in_refused() -> Self {
        Self::fixed(
            400,
            "local_sign_in_unavailable",
            "Local mode does not use a hosted sign-in.",
            false,
        )
    }

    fn local_sign_out_refused() -> Self {
        Self::fixed(
            400,
            "local_sign_out_unavailable",
            "Local mode does not use a hosted sign-out.",
            false,
        )
    }

    fn local_approvals_unavailable() -> Self {
        Self::fixed(
            400,
            "local_approvals_unavailable",
            "Approvals are not available in local mode.",
            false,
        )
    }

    /// No redirect is part of the Local contract. The error is fixed and never
    /// interprets the redirect body.
    fn local_unexpected_redirect() -> Self {
        Self::fixed(
            502,
            "unexpected_redirect",
            "The local sidecar returned an unexpected redirect.",
            false,
        )
    }
}

/// One route segment of a backend id (`thread_…`, `turn_…`, `approval_…`).
/// Backend ids are hex/UUID-style spellings; anything outside this charset is
/// rejected rather than smuggled into a URL.
fn is_id_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The optional invoke argument preserves Local's wire contract. Hosted uses
/// `Value` so wrong JSON types also get the same structured native refusal.
fn parse_expected_generation(value: Option<&Value>) -> Result<u64, ApiError> {
    let text = value
        .and_then(Value::as_str)
        .ok_or_else(ApiError::hosted_generation_required)?;
    if text.is_empty()
        || text.len() > 20
        || (text.len() > 1 && text.starts_with('0'))
        || !text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ApiError::hosted_generation_required());
    }
    text.parse()
        .map_err(|_| ApiError::hosted_generation_required())
}

const HOSTED_SESSION_CHANGED_EVENT: &str = "bridge-hosted-session-changed";

fn generation_payload(generation: u64) -> Value {
    json!({ "generation": generation.to_string() })
}

fn sign_in_payload(generation: u64) -> Value {
    json!({ "ok": true, "generation": generation.to_string() })
}

/// Percent-encode a path segment per RFC 3986, leaving unreserved bytes alone.
/// Combined with the id checks below this is belt and braces: a validated id
/// encodes to itself, and anything unvalidated never reaches a URL.
fn encode_path_segment(segment: &str) -> String {
    const UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.~";
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        if UNRESERVED.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A credential value that may be placed in a header: non-empty, bounded, and
/// visible ASCII only. Space and all control bytes are refused, so a value
/// can never inject a second header or smuggle a folded line.
fn is_credential_token(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// Wrap one already-validated credential as a sensitive header value.
fn credential_header(value: &str, max: usize) -> Option<HeaderValue> {
    if !is_credential_token(value, max) {
        return None;
    }
    let mut header = HeaderValue::from_str(value).ok()?;
    header.set_sensitive(true);
    Some(header)
}

/// The double-submit half of a Hosted mutation, present only when the committed
/// session has a CSRF value. An unsigned bridge omits `X-CSRF-Token` entirely
/// rather than sending an empty one; the value is re-validated here so a header
/// the HTTP layer would refuse never reaches a request.
fn csrf_header(csrf: Option<&str>) -> Option<HeaderValue> {
    csrf.and_then(|value| credential_header(value, MAX_CSRF_LEN))
}

/// Environment variable the launcher uses to hand Rust the owner bearer for a
/// loopback Local server. Read at request time, never stored, never logged.
const LOCAL_OWNER_TOKEN_ENV: &str = "KELP_LOCAL_OWNER_TOKEN";

/// Shown when a loopback Local server is targeted without a launch token.
const LOCAL_OWNER_TOKEN_MISSING: &str =
    "Kelp has no local owner token. Relaunch with KELP_LOCAL_OWNER_TOKEN set.";

/// The Local owner bearer, if the launcher provided one.
fn local_owner_bearer() -> Option<HeaderValue> {
    let raw = std::env::var(LOCAL_OWNER_TOKEN_ENV).ok()?;
    bearer_authorization(raw.trim())
}

/// True when the request target is the loopback Local server.
fn is_loopback_url(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
}

/// Build the `Authorization: Bearer …` value from an untrusted token. The
/// token itself is validated first; the prefix adds the one permitted space.
fn bearer_authorization(bearer: &str) -> Option<HeaderValue> {
    if !is_credential_token(bearer, MAX_BEARER_LEN) {
        return None;
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {bearer}")).ok()?;
    header.set_sensitive(true);
    Some(header)
}

/// Read one cookie value out of a request `Cookie` header (the same shape the
/// jar produces). Only the exact cookie name matches; an empty value is
/// treated as absent.
fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|pair| {
        let pair = pair.trim();
        let (key, value) = pair.split_once('=')?;
        (key == name && !value.is_empty()).then_some(value)
    })
}

/// Read the session/CSRF pair the jar would send to one URL.
///
/// Querying the jar (instead of re-reading `Set-Cookie`) means a cookie the
/// policy rejected — wrong path, expired, `Secure` on a cleartext origin — is
/// treated as a failed sign-in. The values are returned only so tests can
/// assert they survive; the bridge never stores or logs the session value.
fn accepted_cookies_for_url(jar: &Jar, url: &reqwest::Url) -> Result<(String, String), ApiError> {
    let header = jar
        .cookies(url)
        .and_then(|value| value.to_str().ok().map(str::to_string))
        .ok_or_else(ApiError::hosted_invalid_response)?;
    let session = cookie_value(&header, "session")
        .filter(|value| is_credential_token(value, MAX_SESSION_COOKIE_LEN))
        .ok_or_else(ApiError::hosted_invalid_response)?;
    let csrf = cookie_value(&header, "csrf")
        .filter(|value| is_credential_token(value, MAX_CSRF_LEN))
        .ok_or_else(ApiError::hosted_invalid_response)?;
    // Prove the value is usable as the header it will become; a value the
    // header layer would reject must not be committed as a session.
    credential_header(csrf, MAX_CSRF_LEN).ok_or_else(ApiError::hosted_invalid_response)?;
    Ok((session.to_string(), csrf.to_string()))
}

/// Prove the candidate jar kept the two cookies the server contract requires
/// on *both* the sign-in route and an ordinary app route, and return the
/// readable CSRF half.
///
/// Checking the app route as well as the sign-in route means a jar that scoped
/// the pair to `/api/auth` (or any other subtree that does not cover the app)
/// is a failed sign-in: the bridge would otherwise publish a session that
/// every subsequent `/api/threads` call cannot use.
fn accepted_session_cookies(
    jar: &Jar,
    sign_in_url: &reqwest::Url,
    app_url: &reqwest::Url,
) -> Result<(String, String), ApiError> {
    let sign_in = accepted_cookies_for_url(jar, sign_in_url)?;
    let app = accepted_cookies_for_url(jar, app_url)?;
    // Different values under the same cookie name would mean the two routes
    // are authenticated by different sessions.
    if sign_in != app {
        return Err(ApiError::hosted_invalid_response());
    }
    Ok(sign_in)
}

/// The committed sign-in contract: 2xx, `{ok:true, session:{csrf_token}}`,
/// and a body CSRF value identical to the cookie the jar accepted. The body
/// value is never used in place of the cookie; the equality check only rejects
/// a response that disagrees with itself.
fn validate_sign_in_response(
    status: u16,
    value: &Value,
    csrf_cookie: &str,
) -> Result<(), ApiError> {
    if !(200..300).contains(&status) || value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(ApiError::hosted_invalid_response());
    }
    let session = value
        .get("session")
        .and_then(Value::as_object)
        .ok_or_else(ApiError::hosted_invalid_response)?;
    let body_csrf = session
        .get("csrf_token")
        .and_then(Value::as_str)
        .ok_or_else(ApiError::hosted_invalid_response)?;
    if body_csrf != csrf_cookie {
        return Err(ApiError::hosted_invalid_response());
    }
    Ok(())
}

/// The Hosted backend's committed session identity.
///
/// `client` always exists, so an unsigned bridge can still issue a request and
/// receive the server's 401. `csrf` is `Some` only after a fully validated
/// sign-in; it is the exact readable cookie value the jar accepted.
///
/// `epoch` is the monotonic sign-in attempt epoch. Every read and advance is
/// ordered by the same lock as the client/CSRF swap. A sign-in completion can
/// only observe a stale epoch while it holds the lock that would perform its
/// swap, and a sign-out advances the epoch and clears the identity in one
/// critical section.
/// `generation` changes only with a committed client swap and stream drain;
/// renderers use it to present the identity under which they chose an action.
struct HostedSession {
    client: reqwest::Client,
    csrf: Option<String>,
    epoch: u64,
    generation: u64,
}

/// The hosted backend's mutable session state. Kept intact for the default
/// path: cookie jar, server text, and CSRF half.
struct HostedBridge {
    /// `None` when the configured override failed validation: every Hosted
    /// request is refused before a URL is built.
    origin: Option<hosted::HostedOrigin>,
    server: String,
    session: Mutex<HostedSession>,
}

/// The one backend a [`Bridge`] talks to. The variant is fixed at startup; no
/// command can select, construct, or fall back to the other one.
enum Backend {
    Hosted(HostedBridge),
    #[cfg(all(
        any(test, feature = "local-dev", feature = "bundled-runtime"),
        target_os = "linux"
    ))]
    Local {
        transport: Arc<LocalTransport>,
        /// Best-effort child liveness set by `LocalRuntime::shutdown`.
        closed: Arc<AtomicBool>,
    },
}

/// One stream registration. `generation` distinguishes the current owner of a
/// thread id from an older task that has not wound down yet.
struct StreamRegistration {
    generation: u64,
    cancel: tokio::sync::watch::Sender<bool>,
}

/// An admitted Hosted stream. Session generation is wire metadata, separate
/// from the registry token that guards ownership of the thread subscription.
#[derive(Debug)]
struct HostedStream {
    client: reqwest::Client,
    url: reqwest::Url,
    registration: u64,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
    session_generation: u64,
}

/// Generation-checked stream ownership shared by the Hosted and Local
/// backends. Every open gets a fresh generation; emissions and terminal
/// cleanup check that generation under the same lock, so a replaced task can
/// never write to the thread map or emit into the new stream's lifetime.
struct StreamRegistry {
    next_generation: AtomicU64,
    current: Mutex<HashMap<String, StreamRegistration>>,
}

impl StreamRegistry {
    fn new() -> Self {
        Self {
            next_generation: AtomicU64::new(0),
            current: Mutex::new(HashMap::new()),
        }
    }

    /// Replace any current registration and return this task's generation and
    /// cancellation receiver. Local passes its shutdown flag so the closed
    /// check happens under the same lock as insertion: `RunEvent::Exit` (flag,
    /// then drain) cannot be raced by a new stream. Hosted passes `None`; it
    /// has no process-lifetime closed flag.
    ///
    /// Callers that also need the Hosted committed identity must use
    /// [`HostedBridge::register_stream`], which holds the session lock across
    /// this call (session lock, then registry lock).
    fn start(
        &self,
        thread_id: &str,
        closed: Option<&AtomicBool>,
    ) -> Option<(u64, tokio::sync::watch::Receiver<bool>)> {
        let generation = self
            .next_generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let (cancel, receiver) = tokio::sync::watch::channel(false);
        let mut current = self.current.lock().ok()?;
        if closed.is_some_and(|closed| closed.load(Ordering::SeqCst)) {
            return None;
        }
        let replaced = current.insert(
            thread_id.to_owned(),
            StreamRegistration { generation, cancel },
        );
        drop(current);
        if let Some(replaced) = replaced {
            let _ = replaced.cancel.send(true);
        }
        Some((generation, receiver))
    }

    /// True only for the current owner. Used by focused tests; production
    /// emissions go through [`Self::emit_if_current`].
    #[cfg(test)]
    fn is_current(&self, thread_id: &str, generation: u64) -> bool {
        self.current
            .lock()
            .ok()
            .map(|current| current.get(thread_id).map(|entry| entry.generation))
            .flatten()
            == Some(generation)
    }

    /// Run one emission under the registration lock, only while this task owns
    /// the thread. Holding the lock through the emit means a replacement cannot
    /// interleave between the ownership check and the write.
    fn emit_if_current<F: FnOnce()>(&self, thread_id: &str, generation: u64, emit: F) -> bool {
        let Ok(current) = self.current.lock() else {
            return false;
        };
        if current.get(thread_id).map(|entry| entry.generation) != Some(generation) {
            return false;
        }
        emit();
        true
    }

    /// Emit the terminal state and remove only this generation. A replaced task
    /// must not remove the new owner's entry or emit its closed event.
    fn finish_if_current<F: FnOnce()>(&self, thread_id: &str, generation: u64, emit: F) -> bool {
        let Ok(mut current) = self.current.lock() else {
            return false;
        };
        if current.get(thread_id).map(|entry| entry.generation) != Some(generation) {
            return false;
        }
        emit();
        current.remove(thread_id);
        true
    }

    /// Signal the current stream without removing it: its own terminal path
    /// emits `closed` and cleans up. Returns false only if the registry is
    /// poisoned; a close of a missing thread is an ordinary no-op.
    fn cancel_current(&self, thread_id: &str) -> bool {
        let Ok(current) = self.current.lock() else {
            return false;
        };
        if let Some(entry) = current.get(thread_id) {
            let _ = entry.cancel.send(true);
        }
        true
    }

    /// Shutdown path: drain everything and cancel. Drained receivers no longer
    /// own an entry, so their terminal paths emit nothing.
    ///
    /// A poisoned registry is still drained. Taking the poisoned guard is safe
    /// here and nowhere else: after a poison the registry is never used for
    /// accepting (`start` keeps returning `None`) or emitting
    /// (`emit_if_current`/`finish_if_current` keep returning `false`), so the
    /// only remaining effect is to signal cancellation and drop the senders.
    /// Leaving the streams running would be worse than reading a map whose
    /// worst case after a panic is a lost or stale entry — either way the
    /// entries are removed and only their cancellation channel is touched.
    fn cancel_all(&self) {
        let mut current = match self.current.lock() {
            Ok(current) => current,
            Err(poisoned) => poisoned.into_inner(),
        };
        let drained: Vec<StreamRegistration> = current.drain().map(|(_, entry)| entry).collect();
        drop(current);
        for entry in drained {
            let _ = entry.cancel.send(true);
        }
    }
}

pub struct Bridge {
    backend: Backend,
    /// Generation-checked stream registrations for whichever backend this
    /// bridge owns. One registry means Hosted and Local share the same
    /// replace/signal/suppress mechanics.
    streams: Arc<StreamRegistry>,
    reachable: Mutex<Option<bool>>,
}

impl HostedBridge {
    fn new() -> Self {
        let configured = match std::env::var(SERVER_ENV) {
            Ok(value) => Some(value),
            // A non-Unicode value is an invalid override, not an absent one:
            // it must fail closed instead of falling back to the default.
            Err(std::env::VarError::NotUnicode(_)) => return Self::invalid(),
            Err(std::env::VarError::NotPresent) => None,
        };
        Self::from_configured(configured)
    }

    /// Build from an already-read override. `None` and an empty/whitespace
    /// value select the build default; anything else must parse exactly.
    fn from_configured(configured: Option<String>) -> Self {
        let raw = configured.filter(|value| !value.trim().is_empty());
        let origin = match raw {
            None => hosted::HostedOrigin::parse(DEFAULT_SERVER).ok(),
            Some(raw) => hosted::HostedOrigin::parse(&raw).ok(),
        };
        match origin {
            Some(origin) => {
                let server = origin.as_str().to_string();
                Self::with_origin(origin, server)
            }
            None => Self::invalid(),
        }
    }

    fn with_origin(origin: hosted::HostedOrigin, server: String) -> Self {
        Self {
            origin: Some(origin),
            server,
            session: Mutex::new(HostedSession {
                client: Self::client(),
                csrf: None,
                epoch: 0,
                generation: 0,
            }),
        }
    }

    fn invalid() -> Self {
        Self {
            origin: None,
            server: HOSTED_UNAVAILABLE_LABEL.to_string(),
            session: Mutex::new(HostedSession {
                client: Self::client(),
                csrf: None,
                epoch: 0,
                generation: 0,
            }),
        }
    }

    fn client() -> reqwest::Client {
        Self::client_with_jar(Arc::new(Jar::default()))
    }

    /// Build one client over an explicit jar. A sign-in uses a fresh jar so
    /// the shared/committed jar is never mutated by an unvalidated response;
    /// the caller queries this jar directly to prove the cookies survived the
    /// cookie policy (path, domain, expiry, secure) before publishing.
    ///
    /// Startup and candidate construction treat a builder failure as a broken
    /// invariant (there is no session to refuse yet). Transition paths use
    /// [`Self::try_client_with_jar`] instead, so a builder failure becomes a
    /// fixed refusal rather than a panic — and never a panic under a lock.
    fn client_with_jar(jar: Arc<Jar>) -> reqwest::Client {
        Self::try_client_with_jar(jar).expect("failed to build the bridge HTTP client")
    }

    /// The fallible form of [`Self::client_with_jar`]. Every client shares the
    /// same policy: no ambient proxy, no redirect following, one connect
    /// timeout. A failure is reported as the fixed native session refusal, with
    /// no builder or TLS detail.
    fn try_client_with_jar(jar: Arc<Jar>) -> Result<reqwest::Client, ApiError> {
        reqwest::Client::builder()
            .cookie_provider(jar)
            // System/ambient proxy configuration must not reroute Hosted
            // traffic, and a redirect is a server behaviour change that this
            // bridge does not follow.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(hosted::CONNECT_TIMEOUT)
            .build()
            .map_err(|_| ApiError::hosted_session_unavailable())
    }

    fn origin(&self) -> Result<&hosted::HostedOrigin, ApiError> {
        self.origin
            .as_ref()
            .ok_or_else(ApiError::hosted_unconfigured)
    }

    fn lock_session(&self) -> Result<std::sync::MutexGuard<'_, HostedSession>, ApiError> {
        self.session
            .lock()
            .map_err(|_| ApiError::hosted_session_unavailable())
    }

    fn generation(&self) -> Result<u64, ApiError> {
        Ok(self.lock_session()?.generation)
    }

    /// A loopback cleartext origin is the packaged Local runtime: it behaves
    /// like Local in the UI while still using this bridge's owner-token HTTP.
    fn local_runtime(&self) -> bool {
        self.origin
            .as_ref()
            .is_some_and(hosted::HostedOrigin::is_local_runtime)
    }

    fn session_for_generation(
        &self,
        expected: u64,
    ) -> Result<std::sync::MutexGuard<'_, HostedSession>, ApiError> {
        let session = self.lock_session()?;
        if session.generation != expected {
            return Err(ApiError::hosted_session_changed());
        }
        Ok(session)
    }

    /// Snapshot the committed request identity. Cloning a `reqwest::Client`
    /// shares its jar; holding the lock only for the clone keeps a slow
    /// request from blocking a concurrent sign-in or sign-out.
    ///
    /// A poisoned session lock is a fixed local refusal: an ordinary REST call
    /// must be refused before a URL or request exists, never downgraded to an
    /// unsigned client that would silently hit the server without its session.
    /// A healthy but unsigned bridge still returns `(client, None)`, which is
    /// the unchanged "no CSRF header" behaviour.
    fn snapshot(&self, expected: u64) -> Result<(reqwest::Client, Option<String>), ApiError> {
        let session = self.session_for_generation(expected)?;
        Ok((session.client.clone(), session.csrf.clone()))
    }

    /// Check renderer authority, snapshot the committed client and register
    /// this thread's stream in one critical section.
    ///
    /// Lock order is Hosted session then stream registry — the same order used
    /// by [`Self::commit_session`] and [`Self::take_session_for_sign_out`].
    /// Holding the session lock across the registration is what closes the
    /// snapshot/registration window: a session replacement or sign-out drain
    /// cannot fall between the two, so the stream is either registered before
    /// the transition (and drained by it) or registered after it (and bound to
    /// the new committed identity). No lock is held across an `.await`; the
    /// caller spawns the request after this returns.
    ///
    /// A stale or poisoned session is refused before building a URL or
    /// touching the registry. An unusable registry refuses before spawning a
    /// task or constructing a request.
    fn register_stream(
        &self,
        streams: &StreamRegistry,
        thread_id: &str,
        after: u64,
        expected: u64,
    ) -> Result<HostedStream, ApiError> {
        let session = self.session_for_generation(expected)?;
        let url = self
            .origin()?
            .url_for(&format!(
                "/api/threads/{}/stream?after={}",
                encode_path_segment(thread_id),
                after
            ))
            .ok_or_else(ApiError::hosted_unconfigured)?;
        let (registration, cancel_rx) = streams
            .start(thread_id, None)
            .ok_or_else(ApiError::hosted_stream_registry_unavailable)?;
        Ok(HostedStream {
            client: session.client.clone(),
            url,
            registration,
            cancel_rx,
            session_generation: session.generation,
        })
    }

    fn close_stream(
        &self,
        streams: &StreamRegistry,
        thread_id: &str,
        expected: u64,
    ) -> Result<(), ApiError> {
        // Keep the session guard through cancellation, in session→registry
        // order. A close admitted by the old session cannot signal a new one.
        let _session = self.session_for_generation(expected)?;
        if !streams.cancel_current(thread_id) {
            return Err(ApiError::hosted_stream_registry_unavailable());
        }
        Ok(())
    }

    /// Start a sign-in attempt and return its epoch.
    ///
    /// The epoch is advanced inside the guarded session, so this claim is
    /// ordered against every commit and sign-out transition through the same
    /// lock. A poisoned session lock cannot produce a usable epoch: the
    /// returned error is a fixed refusal, and the caller sends no request.
    fn begin_attempt(&self) -> Result<u64, ApiError> {
        let mut session = self.lock_session()?;
        if session.generation == u64::MAX {
            return Err(ApiError::hosted_session_unavailable());
        }
        session.epoch = session
            .epoch
            .checked_add(1)
            .ok_or_else(ApiError::hosted_session_unavailable)?;
        Ok(session.epoch)
    }

    /// Publish one fully validated sign-in. The epoch check and the swap happen
    /// under the same lock, so no newer attempt and no sign-out can interleave
    /// between them: both advance the same guarded epoch, which means a stale
    /// completion either sees the newer value here or has already published
    /// before the newer transition began.
    ///
    /// A stale epoch and an unusable lock are distinct outcomes: the caller
    /// reports the first as `sign_in_superseded` and the second as a session
    /// failure. Neither swaps the client, replaces the CSRF value, or drains a
    /// stream.
    ///
    /// Every stream opened under the previous committed identity is drained in
    /// the same critical section (session lock, then registry lock): a new
    /// session neither inherits old-session subscriptions nor cancels one that
    /// opens after the swap, which binds to the new client instead.
    fn commit_session(
        &self,
        streams: &StreamRegistry,
        attempt: u64,
        client: reqwest::Client,
        csrf: String,
    ) -> Result<u64, CommitError> {
        let mut session = self.session.lock().map_err(|_| CommitError::Unavailable)?;
        if session.epoch != attempt {
            return Err(CommitError::Stale);
        }
        let generation = session
            .generation
            .checked_add(1)
            .ok_or(CommitError::Unavailable)?;
        session.client = client;
        session.csrf = Some(csrf);
        session.generation = generation;
        streams.cancel_all();
        Ok(generation)
    }

    /// Validate one sign-in completion against its candidate jar and publish
    /// only when every check passes. The candidate client is moved into the
    /// committed slot atomically with the CSRF half; on any failure the
    /// previously committed identity (or the unsigned initial state) remains.
    #[allow(clippy::too_many_arguments)]
    fn publish_sign_in(
        &self,
        streams: &StreamRegistry,
        attempt: u64,
        client: reqwest::Client,
        jar: &Jar,
        sign_in_url: &reqwest::Url,
        app_url: &reqwest::Url,
        status: u16,
        value: &Value,
    ) -> Result<u64, ApiError> {
        let (_session, csrf) = accepted_session_cookies(jar, sign_in_url, app_url)?;
        validate_sign_in_response(status, value, &csrf)?;
        self.commit_session(streams, attempt, client, csrf)
            .map_err(|error| match error {
                CommitError::Stale => ApiError::hosted_sign_in_superseded(),
                CommitError::Unavailable => ApiError::hosted_session_unavailable(),
            })
    }

    /// Invalidate the local identity and hand back the old snapshot for a
    /// best-effort remote revocation.
    ///
    /// The epoch bump and the swap are one critical section: an in-flight
    /// sign-in has either already published (and is captured here) or will
    /// observe the advanced epoch and refuse, and an attempt that begins after
    /// this transition claims its epoch from the fresh slot and publishes into
    /// it without being clobbered. A newer sign-in is never touched by the old
    /// snapshot's late remote call.
    ///
    /// Every stream registration is drained under the same session lock
    /// (session lock, then registry lock), so no registration can slip between
    /// the identity swap and the drain. A stream opened after this call takes
    /// the fresh unsigned client and is not cancelled.
    ///
    /// A poisoned session lock means none of that happened: the error is
    /// returned instead of a snapshot, and the caller must not build a receipt
    /// or attempt a remote call.
    fn take_session_for_sign_out(
        &self,
        streams: &StreamRegistry,
    ) -> Result<ClearedHostedSession, ClearError> {
        // Build the replacement client before the critical section: a builder
        // failure is then a fixed refusal taken without holding the lock (and
        // without a panic under it), and the lock is only held for the swap and
        // drain.
        let fresh = Self::try_client_with_jar(Arc::new(Jar::default()))
            .map_err(|_| ClearError::Unavailable)?;
        let mut session = self.lock_session().map_err(|_| ClearError::Unavailable)?;
        // Check both counters before changing either or draining anything.
        let epoch = session.epoch.checked_add(1).ok_or(ClearError::Exhausted)?;
        let generation = session
            .generation
            .checked_add(1)
            .ok_or(ClearError::Exhausted)?;
        session.epoch = epoch;
        session.generation = generation;
        // Replace the jar even when the slot already looks unsigned: the
        // sign-out contract is that no client from before this call survives,
        // and the fresh client is what a later sign-in replaces atomically.
        let csrf = session.csrf.take();
        let client = std::mem::replace(&mut session.client, fresh);
        // Drain while the identity is still locked: a concurrent registration
        // either completed before this point (and is cancelled) or blocks until
        // the fresh client is visible.
        streams.cancel_all();
        Ok(ClearedHostedSession {
            generation,
            revocation: csrf.map(|csrf| (client, csrf)),
        })
    }
}

/// Why a sign-in completion could not be published. Kept distinct so a stale
/// completion is never reported as a broken session store, and vice versa.
#[derive(Debug, PartialEq, Eq)]
enum CommitError {
    /// A newer attempt or a sign-out advanced the guarded epoch first.
    Stale,
    /// The session lock is poisoned or the committed generation is exhausted.
    Unavailable,
}

#[derive(Debug)]
enum ClearError {
    /// The existing best-effort drain still applies if native state cannot
    /// be reached or a replacement client cannot be built.
    Unavailable,
    /// Refuse without touching the existing identity or streams.
    Exhausted,
}

#[derive(Debug)]
struct ClearedHostedSession {
    generation: u64,
    revocation: Option<(reqwest::Client, String)>,
}

impl Bridge {
    /// The default hosted bridge. Behaviour is unchanged from the first
    /// bridge: `KELP_SERVER_URL`, a cookie jar, and per-session CSRF.
    pub fn new() -> Self {
        Self::from_backend(Backend::Hosted(HostedBridge::new()))
    }

    /// A bridge bound to one verified Local transport and its owned child's
    /// liveness flag. Never constructed unless the guard already passed.
    #[cfg(all(
        any(test, feature = "local-dev", feature = "bundled-runtime"),
        target_os = "linux"
    ))]
    pub(crate) fn local(transport: LocalTransport, closed: Arc<AtomicBool>) -> Self {
        Self::from_backend(Backend::Local {
            transport: Arc::new(transport),
            closed,
        })
    }

    fn from_backend(backend: Backend) -> Self {
        Self {
            backend,
            streams: Arc::new(StreamRegistry::new()),
            reachable: Mutex::new(None),
        }
    }

    /// Test-only constructor that exercises the Hosted override path without
    /// mutating process environment.
    #[cfg(test)]
    fn hosted_with_server(configured: Option<&str>) -> Self {
        Self::from_backend(Backend::Hosted(HostedBridge::from_configured(
            configured.map(str::to_string),
        )))
    }

    fn hosted(&self) -> Option<&HostedBridge> {
        match &self.backend {
            Backend::Hosted(hosted) => Some(hosted),
            #[cfg(all(
                any(test, feature = "local-dev", feature = "bundled-runtime"),
                target_os = "linux"
            ))]
            Backend::Local { .. } => None,
        }
    }

    fn is_local(&self) -> bool {
        match &self.backend {
            Backend::Hosted(_) => false,
            #[cfg(all(
                any(test, feature = "local-dev", feature = "bundled-runtime"),
                target_os = "linux"
            ))]
            Backend::Local { .. } => true,
        }
    }

    fn local_runtime(&self) -> bool {
        self.is_local() || self.hosted().is_some_and(|hosted| hosted.local_runtime())
    }

    fn backend_name(&self) -> &'static str {
        if self.local_runtime() {
            "local"
        } else {
            "hosted"
        }
    }

    /// Resolve the generation fence for one command. A true Local bridge has
    /// none. The packaged loopback runtime and the public health probe may use
    /// the committed generation when the caller has no fence yet; every other
    /// Hosted command still requires the renderer to supply it.
    fn command_generation(
        &self,
        value: Option<&Value>,
        allow_current: bool,
    ) -> Result<Option<u64>, ApiError> {
        if self.is_local() {
            return Ok(None);
        }
        let hosted = self.hosted().ok_or_else(ApiError::hosted_unconfigured)?;
        if value.is_none() && (allow_current || hosted.local_runtime()) {
            return Ok(Some(hosted.generation()?));
        }
        Ok(Some(parse_expected_generation(value)?))
    }

    fn server_label(&self) -> &str {
        match &self.backend {
            Backend::Hosted(hosted) => hosted.server.as_str(),
            #[cfg(all(
                any(test, feature = "local-dev", feature = "bundled-runtime"),
                target_os = "linux"
            ))]
            Backend::Local { .. } => LOCAL_SERVER_LABEL,
        }
    }

    fn hosted_session_generation(&self) -> Result<Value, ApiError> {
        let hosted = self.hosted().ok_or_else(|| ApiError {
            status: 400,
            code: "local_hosted_session_generation_unavailable".into(),
            message: "Local mode does not use a hosted session generation.".into(),
            retryable: false,
        })?;
        hosted.generation().map(generation_payload)
    }

    /// Cancel every live stream. Used on sign-out and on `RunEvent::Exit`;
    /// draining the map releases every sender, and the tasks' terminal paths
    /// then see they are no longer current and emit nothing.
    #[cfg_attr(not(feature = "local-dev"), allow(dead_code))]
    pub(crate) fn cancel_all_streams(&self) {
        self.streams.cancel_all();
    }

    /// The local half of a Hosted sign-out: clear the committed identity, drain
    /// every stream, and hand back the previous snapshot for a best-effort
    /// remote revocation.
    ///
    /// Refusals never return a snapshot or a receipt. On the existing
    /// poisoned-lock/builder refusal path, stop old streams best-effort without
    /// claiming a swap. Exhaustion refuses the transition without any change.
    fn take_hosted_session_for_sign_out(
        &self,
        hosted: &HostedBridge,
    ) -> Result<ClearedHostedSession, ApiError> {
        match hosted.take_session_for_sign_out(&self.streams) {
            Ok(snapshot) => Ok(snapshot),
            Err(ClearError::Unavailable) => {
                self.cancel_all_streams();
                Err(ApiError::hosted_session_unavailable())
            }
            Err(ClearError::Exhausted) => Err(ApiError::hosted_session_unavailable()),
        }
    }

    /// Tell every window whether the server can be reached, but only when the
    /// answer *changes*: a flapping connection must not spam the pet with
    /// events, and the first answer is worth emitting so it can leave `idle`.
    fn note_reachability(&self, app: &tauri::AppHandle, reachable: bool) {
        let changed = match self.reachable.lock() {
            Ok(mut slot) => {
                let changed = *slot != Some(reachable);
                *slot = Some(reachable);
                changed
            }
            Err(_) => false,
        };
        if changed {
            let _ = app.emit("bridge-reachability", json!({ "reachable": reachable }));
        }
    }
}

/// The routes the webview is allowed to reach through `bridge_api`, with the
/// methods each accepts. This is an allowlist, not a prefix check: the webview
/// is untrusted input (any XSS reaches these commands), so a caller-controlled
/// `path` like `/api/../admin` or `/other-host` must be rejected, not
/// concatenated. Keep in sync with `desktop/src/bridge.ts`.
fn check_api_route(method: &reqwest::Method, path: &str) -> Result<(), ApiError> {
    if !path.starts_with('/') || path.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(ApiError::transport("Unsupported bridge request"));
    }
    let allowed = match (method.as_str(), path) {
        ("GET", "/api/healthz") => true,
        ("GET", "/api/threads") => true,
        ("POST", "/api/threads") => true,
        // `GET /api/auth/session` is handled by bridge_sign_in, not bridge_api,
        // and `DELETE /api/auth/session` by bridge_sign_out — they are not
        // re-exposed here.
        _ => false,
    };
    if allowed {
        return Ok(());
    }
    // `GET /api/threads?limit=N` is the only call that carries a query.
    if *method == reqwest::Method::GET {
        if let Some(rest) = path.strip_prefix("/api/threads?limit=") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(());
            }
        }
    }
    let segments: Vec<&str> = path.split('/').collect();
    let allowed = match (method.as_str(), segments.as_slice()) {
        ("GET", ["", "api", "threads", id]) => is_id_segment(id),
        ("POST", ["", "api", "threads", id, "turns"]) => is_id_segment(id),
        ("POST", ["", "api", "turns", id, "stop"]) => is_id_segment(id),
        ("POST", ["", "api", "turns", id, "retry"]) => is_id_segment(id),
        ("POST", ["", "api", "approvals", id, "decision"]) => is_id_segment(id),
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(ApiError::transport("Unsupported bridge request"))
    }
}

/// Map one Hosted response status and parsed body to the bridge error shape.
///
/// Redirects are never followed by the client, and a 3xx is never parsed as a
/// success envelope; it is a fixed refusal with no location or body text.
fn hosted_status(status: u16, body: &Value) -> Result<(), ApiError> {
    if (300..400).contains(&status) {
        return Err(ApiError::hosted_unexpected_redirect());
    }
    if status >= 400 {
        return Err(ApiError::from_body(status, body));
    }
    Ok(())
}

/// What the bridge can honestly say about the remote half of a sign-out.
///
/// Local jar clearing is never evidence of a remote revocation: only an
/// explicit server acknowledgement moves an outcome to `Confirmed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RevocationOutcome {
    /// The server acknowledged the exact bounded contract.
    Confirmed(u64),
    /// A committed session existed but no acknowledgement was obtained.
    Unconfirmed,
    /// No committed session existed, so no remote call was attempted.
    NotNeeded,
}

impl RevocationOutcome {
    /// The fixed IPC label. Renderer code branches on this string.
    fn label(self) -> &'static str {
        match self {
            Self::Confirmed(_) => "confirmed",
            Self::Unconfirmed => "unconfirmed",
            Self::NotNeeded => "not_needed",
        }
    }

    /// The backward-compatible `revoked` count. Only a confirmed outcome may
    /// report a non-zero value.
    fn count(self) -> u64 {
        match self {
            Self::Confirmed(revoked) => revoked,
            Self::Unconfirmed | Self::NotNeeded => 0,
        }
    }
}

/// Classify a sign-out completion from the pure facts: whether a committed
/// session was captured, and the remote exchange result if one was attempted.
///
/// `Confirmed` requires a bounded, exact acknowledgement: a 2xx status and a
/// JSON object carrying `ok: true` and `revoked` equal to the integer `0` or
/// `1`. A transport fault (`None`), a redirect, a non-2xx envelope, a missing
/// or malformed count, or any other shape stays `Unconfirmed`.
fn revocation_outcome(had_session: bool, remote: Option<(u16, &Value)>) -> RevocationOutcome {
    if !had_session {
        return RevocationOutcome::NotNeeded;
    }
    let Some((status, value)) = remote else {
        return RevocationOutcome::Unconfirmed;
    };
    if !(200..300).contains(&status) {
        return RevocationOutcome::Unconfirmed;
    }
    let Some(object) = value.as_object() else {
        return RevocationOutcome::Unconfirmed;
    };
    if object.get("ok").and_then(Value::as_bool) != Some(true) {
        return RevocationOutcome::Unconfirmed;
    }
    match object.get("revoked").and_then(Value::as_u64) {
        Some(revoked @ (0 | 1)) => RevocationOutcome::Confirmed(revoked),
        _ => RevocationOutcome::Unconfirmed,
    }
}

/// The one sign-out IPC payload. `ok`/`revoked` stay for existing callers; the
/// fixed `revocation` label tells the renderer whether a remote revocation was
/// actually acknowledged.
fn sign_out_payload(outcome: RevocationOutcome) -> Value {
    json!({
        "ok": true,
        "revoked": outcome.count(),
        "revocation": outcome.label(),
    })
}

impl Bridge {
    /// Perform one Hosted exchange over an explicit request identity. The
    /// deadline starts before the header phase and is passed unchanged to the
    /// body read, so headers and body share one budget. `client` may be the
    /// committed client or the snapshot a sign-out captured, which is what
    /// keeps a late sign-out from touching a newer session.
    async fn hosted_exchange(
        &self,
        app: &tauri::AppHandle,
        origin: &hosted::HostedOrigin,
        client: &reqwest::Client,
        csrf: Option<&str>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), ApiError> {
        let url = origin
            .url_for(path)
            .ok_or_else(ApiError::hosted_unconfigured)?;
        let deadline = Instant::now() + hosted::REST_TIMEOUT;
        let mut request = client.request(method.clone(), url.clone());

        // Rust is not a browser: it supplies the same-origin proof itself. The
        // loopback local profile requires exactly one Origin on every request,
        // GETs included, so the header is sent unconditionally.
        request = request.header(reqwest::header::ORIGIN, origin.as_str());
        if method != reqwest::Method::GET {
            // The double-submit half is sent only when a committed session has
            // a CSRF value; an unsigned bridge omits the header rather than
            // sending an empty one.
            if let Some(csrf) = csrf_header(csrf) {
                request = request.header("X-CSRF-Token", csrf);
            }
        }
        // The Local profile authenticates every request with the owner bearer and
        // never accepts a session cookie. A loopback target without the token
        // fails loudly rather than going out unauthenticated.
        if is_loopback_url(&url) {
            match local_owner_bearer() {
                Some(value) => {
                    request = request.header(reqwest::header::AUTHORIZATION, value);
                }
                None => return Err(ApiError::transport(LOCAL_OWNER_TOKEN_MISSING)),
            }
        }
        if let Some(payload) = body {
            request = request.json(&payload);
        }

        let mut response = match tokio::time::timeout_at(deadline, request.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => {
                self.note_reachability(app, false);
                return Err(ApiError::hosted_transport());
            }
            Err(_) => {
                self.note_reachability(app, false);
                return Err(ApiError::hosted_timeout());
            }
        };
        // Any answer at all — including a 500 — proves the server is there.
        self.note_reachability(app, true);

        let status = response.status().as_u16();
        let body = hosted::read_body_until(&mut response, hosted::REST_BODY_LIMIT, deadline)
            .await
            .map_err(ApiError::from_body_read)?;
        let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        Ok((status, value))
    }

    async fn hosted_request(
        &self,
        app: &tauri::AppHandle,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        expected_generation: u64,
    ) -> Result<Value, ApiError> {
        let hosted = self.hosted().ok_or_else(ApiError::hosted_unconfigured)?;
        // A matching generation admits a snapshot of exactly this client and
        // CSRF half. A subsequent transition cannot make this request switch
        // identities; there is no replay on the newly committed client.
        let (client, csrf) = hosted.snapshot(expected_generation)?;
        let origin = hosted.origin()?;
        let (status, value) = self
            .hosted_exchange(app, origin, &client, csrf.as_deref(), method, path, body)
            .await?;
        // Redirects are not followed by the client and are never treated as a
        // success envelope.
        hosted_status(status, &value)?;
        Ok(value)
    }
}

/// Map one bounded Local REST reply to the webview error shape.
///
/// A 401 becomes the fixed non-401 `local_auth_failed`; transport failures are
/// never rendered here at all. HTTP envelopes come from the local server and
/// contain fixed text only.
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
fn local_error(status: u16, body: &[u8]) -> ApiError {
    // Redirects are never part of the Local profile: the transport does not
    // follow them, and the bridge must not read the redirect body as a
    // success or as a server envelope.
    if (300..400).contains(&status) {
        return ApiError::local_unexpected_redirect();
    }
    if status == 401 {
        return ApiError::local_auth_failed();
    }
    let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    ApiError::from_body(status, &value)
}

/// The three ways the header phase of one SSE subscription can end.
enum StreamHeaders<T> {
    Ready(T),
    Cancelled,
    TimedOut,
}

/// Wait for one response under both the caller's cancellation signal and a
/// finite header deadline. Cancellation is checked first, so a close that
/// races a slow dial still tears the task down without waiting for the
/// deadline. Dropping the send future cancels the underlying request.
async fn race_stream_headers<T>(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
    future: impl Future<Output = T>,
) -> StreamHeaders<T> {
    if *cancel.borrow() {
        return StreamHeaders::Cancelled;
    }
    tokio::select! {
        biased;
        // `changed()` also returns `Err` when every sender was dropped, which
        // is a cancellation for this task.
        _ = cancel.changed() => StreamHeaders::Cancelled,
        result = tokio::time::timeout_at(deadline, future) => match result {
            Ok(value) => StreamHeaders::Ready(value),
            Err(_) => StreamHeaders::TimedOut,
        },
    }
}

/// Emit one stream state only while this task still owns the thread. A
/// replaced task's emission is dropped under the registration lock.
fn emit_stream_state(
    streams: &StreamRegistry,
    handle: &tauri::AppHandle,
    thread_id: &str,
    generation: u64,
    value: Value,
) {
    streams.emit_if_current(thread_id, generation, || {
        let _ = handle.emit("chat-stream-state", value);
    });
}

/// Emit the terminal `closed` state and remove only this generation. A stale
/// task cannot remove the new owner's registration or emit its terminal state.
fn finish_stream(
    streams: &StreamRegistry,
    handle: &tauri::AppHandle,
    thread_id: &str,
    generation: u64,
    session_generation: Option<u64>,
) {
    streams.finish_if_current(thread_id, generation, || {
        let _ = handle.emit(
            "chat-stream-state",
            stream_payload(
                json!({ "threadId": thread_id, "state": "closed" }),
                session_generation,
            ),
        );
    });
}

/// Add only native Hosted session metadata; the SSE body stays nested under
/// `data` and cannot supply or overwrite the outer generation. Local
/// emissions retain their existing JSON shape.
fn stream_payload(mut value: Value, session_generation: Option<u64>) -> Value {
    if let Some(generation) = session_generation {
        value["sessionGeneration"] = Value::String(generation.to_string());
    }
    value
}

#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
fn is_local_approval_decision(method: &reqwest::Method, path: &str) -> bool {
    if *method != reqwest::Method::POST {
        return false;
    }
    let segments: Vec<&str> = path.split('/').collect();
    matches!(
        segments.as_slice(),
        ["", "api", "approvals", id, "decision"] if is_id_segment(id)
    )
}

#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
impl Bridge {
    fn local_closed(&self) -> bool {
        self.local_closed_flag()
            .map_or(true, |closed| closed.load(Ordering::SeqCst))
    }

    fn local_closed_flag(&self) -> Option<Arc<AtomicBool>> {
        match &self.backend {
            Backend::Local { closed, .. } => Some(Arc::clone(closed)),
            Backend::Hosted(_) => None,
        }
    }

    fn local_transport(&self) -> Option<Arc<LocalTransport>> {
        match &self.backend {
            Backend::Local { transport, .. } => Some(Arc::clone(transport)),
            Backend::Hosted(_) => None,
        }
    }

    fn close_local_stream(&self, thread_id: &str) {
        // Signal the current owner without deleting its registration: the
        // task's own terminal path emits `closed` and removes only its token.
        self.streams.cancel_current(thread_id);
    }

    /// Execute one Local REST call through the sealed transport method. The
    /// command path never receives a request builder or a response stream.
    async fn local_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ApiError> {
        if self.local_closed() {
            return Err(ApiError::local_unavailable());
        }
        let transport = self
            .local_transport()
            .ok_or_else(ApiError::local_unavailable)?;
        let response = transport
            .send_api(method, path, body)
            .await
            .map_err(|_| ApiError::local_transport())?;
        let status = response.status();
        if status >= 300 {
            return Err(local_error(status, response.body()));
        }
        Ok(serde_json::from_slice(response.body()).unwrap_or(Value::Null))
    }

    /// Open one Local SSE subscription. Cancellation is honoured before
    /// headers and while reading; frames reuse the hosted `chat-event` and
    /// `chat-stream-state` shapes.
    async fn open_local_stream(
        &self,
        app: &tauri::AppHandle,
        thread_id: String,
        after: u64,
    ) -> Result<(), ApiError> {
        if self.local_closed() {
            return Err(ApiError::local_unavailable());
        }
        let transport = self
            .local_transport()
            .ok_or_else(ApiError::local_unavailable)?;
        let closed = self
            .local_closed_flag()
            .ok_or_else(ApiError::local_unavailable)?;
        let streams = Arc::clone(&self.streams);

        // Atomic with the closed check inside `start`: Exit sets the flag and
        // then drains, so a new registration cannot slip past the shutdown.
        let Some((generation, mut cancel_rx)) = streams.start(&thread_id, Some(&closed)) else {
            return Err(ApiError::local_unavailable());
        };

        let handle = app.clone();
        let id = thread_id;
        tauri::async_runtime::spawn(async move {
            let response = match transport.open_stream(&id, after, &mut cancel_rx).await {
                Ok(response) => response,
                Err(LocalTransportError::Cancelled) => {
                    finish_stream(&streams, &handle, &id, generation, None);
                    return;
                }
                Err(_) => {
                    emit_stream_state(
                        &streams,
                        &handle,
                        &id,
                        generation,
                        json!({
                            "threadId": id,
                            "state": "error",
                            "message": "The local sidecar did not answer the live stream.",
                        }),
                    );
                    finish_stream(&streams, &handle, &id, generation, None);
                    return;
                }
            };

            let status = response.status().as_u16();
            if status == 401 {
                emit_stream_state(
                    &streams,
                    &handle,
                    &id,
                    generation,
                    json!({
                        "threadId": id,
                        "state": "error",
                        "status": 500,
                        "message": "The local sidecar rejected the desktop owner credential.",
                    }),
                );
                finish_stream(&streams, &handle, &id, generation, None);
                return;
            }
            if !response.status().is_success() {
                emit_stream_state(
                    &streams,
                    &handle,
                    &id,
                    generation,
                    json!({
                        "threadId": id,
                        "state": "error",
                        "status": status,
                        "message": "The local sidecar refused the live stream.",
                    }),
                );
                finish_stream(&streams, &handle, &id, generation, None);
                return;
            }

            emit_stream_state(
                &streams,
                &handle,
                &id,
                generation,
                json!({ "threadId": id, "state": "open" }),
            );

            let mut body = response.bytes_stream();
            let mut buffer = String::new();

            loop {
                tokio::select! {
                    _ = cancel_rx.changed() => break,
                    chunk = body.next() => match chunk {
                        Some(Ok(bytes)) => {
                            let oversized = feed_local_stream(
                                &mut buffer,
                                &bytes,
                                LOCAL_STREAM_FRAME_LIMIT,
                                |frame| {
                                    if let Some(event) = frame_event(&id, frame) {
                                        streams.emit_if_current(&id, generation, || {
                                            let _ = handle.emit("chat-event", event);
                                        });
                                    }
                                },
                            );
                            if oversized {
                                emit_stream_state(
                                    &streams,
                                    &handle,
                                    &id,
                                    generation,
                                    json!({
                                        "threadId": id,
                                        "state": "error",
                                        "message": "The local live stream sent an oversized frame.",
                                    }),
                                );
                                break;
                            }
                        }
                        Some(Err(_)) => {
                            emit_stream_state(
                                &streams,
                                &handle,
                                &id,
                                generation,
                                json!({
                                    "threadId": id,
                                    "state": "error",
                                    "message": "The local live stream stopped.",
                                }),
                            );
                            break;
                        }
                        None => break,
                    },
                }
            }

            finish_stream(&streams, &handle, &id, generation, None);
        });

        Ok(())
    }
}

#[tauri::command]
pub fn bridge_server_url(bridge: State<'_, Bridge>) -> String {
    bridge.server_label().to_string()
}

/// Report the Hosted address together with where it came from, so the webview
/// never presents a build default as a configured server.
#[tauri::command]
pub fn bridge_server_status(bridge: State<'_, Bridge>) -> Value {
    let configured = matches!(
        std::env::var(SERVER_ENV),
        Ok(ref value) if !value.trim().is_empty()
    );
    json!({
        "url": bridge.server_label(),
        "source": if configured { "configured" } else { "default" },
    })
}

/// The one authoritative backend label. Local never reports a URL or port.
#[tauri::command]
pub fn bridge_backend(bridge: State<'_, Bridge>) -> String {
    bridge.backend_name().to_string()
}

/// Read current committed metadata only. The transition event is merely a
/// hint to re-read here; every Hosted action is still checked by native IPC.
#[tauri::command]
pub fn bridge_hosted_session_generation(bridge: State<'_, Bridge>) -> Result<Value, ApiError> {
    bridge.hosted_session_generation()
}

#[tauri::command]
pub async fn bridge_sign_in(
    app: tauri::AppHandle,
    bridge: State<'_, Bridge>,
    bearer: String,
    device_label: String,
) -> Result<Value, ApiError> {
    #[cfg(all(
        any(test, feature = "local-dev", feature = "bundled-runtime"),
        target_os = "linux"
    ))]
    if bridge.is_local() {
        // Local mode never mints a hosted session and never reads the UI
        // bearer. The owner credential is Rust-owned and never crosses this
        // command.
        return Err(ApiError::local_sign_in_refused());
    }
    let hosted = bridge.hosted().ok_or_else(ApiError::hosted_unconfigured)?;
    let origin = hosted.origin()?;
    // Refuse malformed proofs before building a URL or dialing. The error is
    // fixed and never contains the token or its length.
    let authorization =
        bearer_authorization(&bearer).ok_or_else(ApiError::hosted_invalid_credential)?;
    let url = origin
        .url_for("/api/auth/session")
        .ok_or_else(ApiError::hosted_unconfigured)?;
    // Publication also proves the accepted cookies are visible to an ordinary
    // app route, not just the sign-in route.
    let app_url = origin
        .url_for("/api/threads")
        .ok_or_else(ApiError::hosted_unconfigured)?;

    // The attempt epoch is claimed before the request, under the same lock that
    // guards the committed identity. A later sign-in or a sign-out advances it,
    // and `commit_session` then refuses this completion. If the epoch cannot be
    // claimed at all, nothing is sent.
    let attempt = hosted.begin_attempt()?;

    // The candidate client owns its own jar. Nothing a failed, oversize, or
    // malformed sign-in writes is visible to the committed client, and the
    // committed jar is untouched until every check below passes.
    let jar = Arc::new(Jar::default());
    let client = HostedBridge::client_with_jar(Arc::clone(&jar));
    let deadline = Instant::now() + hosted::REST_TIMEOUT;

    let mut response = match tokio::time::timeout_at(
        deadline,
        client
            .post(url.clone())
            .header(reqwest::header::ORIGIN, origin.as_str())
            .header(reqwest::header::AUTHORIZATION, authorization)
            .json(&json!({ "device_label": device_label }))
            .send(),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => {
            bridge.note_reachability(&app, false);
            return Err(ApiError::hosted_transport());
        }
        Err(_) => {
            bridge.note_reachability(&app, false);
            return Err(ApiError::hosted_timeout());
        }
    };
    bridge.note_reachability(&app, true);

    let status = response.status().as_u16();
    let body = hosted::read_body_until(&mut response, hosted::REST_BODY_LIMIT, deadline)
        .await
        .map_err(ApiError::from_body_read)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

    // A 3xx or >=400 is the server's fixed error, still with the previous
    // committed identity (initially unsigned). Nothing is published here.
    hosted_status(status, &value)?;

    // Only a valid 2xx envelope, valid jar-backed cookies on both the sign-in
    // and app routes, and a matching body CSRF may replace the committed
    // session.
    let generation = hosted.publish_sign_in(
        &bridge.streams,
        attempt,
        client,
        &jar,
        &url,
        &app_url,
        status,
        &value,
    )?;

    let _ = app.emit(HOSTED_SESSION_CHANGED_EVENT, generation_payload(generation));
    Ok(sign_in_payload(generation))
}

#[tauri::command]
pub async fn bridge_sign_out(
    app: tauri::AppHandle,
    bridge: State<'_, Bridge>,
) -> Result<Value, ApiError> {
    #[cfg(all(
        any(test, feature = "local-dev", feature = "bundled-runtime"),
        target_os = "linux"
    ))]
    if bridge.is_local() {
        // No hosted session exists to revoke. Cancel local subscriptions and
        // return the fixed refusal; the Rust-owned child stays owned.
        bridge.cancel_all_streams();
        return Err(ApiError::local_sign_out_refused());
    }
    let hosted = bridge.hosted().ok_or_else(ApiError::hosted_unconfigured)?;

    // Invalidate locally first: advance the epoch (so an in-flight sign-in
    // cannot publish), swap in a fresh unsigned jar, and drain every stream —
    // all in one critical section, so no registration can land between the
    // identity swap and the drain holding the old client. The old snapshot is
    // captured for a best-effort remote revocation; the completion below never
    // writes to the live state, so a newer sign-in is not clobbered.
    //
    // If the native session cannot be cleared, this returns a fixed error and
    // the command rejects: there is no receipt for a sign-out that did not
    // happen, and no request is attempted. The renderer treats an IPC rejection
    // as "could not confirm", never as a completed local logout.
    let ClearedHostedSession {
        generation,
        revocation: snapshot,
    } = bridge.take_hosted_session_for_sign_out(hosted)?;
    // The hint identifies this exact local clear, regardless of when a later
    // sign-in commits or the old session's remote DELETE finishes.
    let _ = app.emit(HOSTED_SESSION_CHANGED_EVENT, generation_payload(generation));
    let had_session = snapshot.is_some();

    let remote = match snapshot {
        Some((client, csrf)) => match hosted.origin() {
            Ok(origin) => bridge
                .hosted_exchange(
                    &app,
                    origin,
                    &client,
                    Some(&csrf),
                    reqwest::Method::DELETE,
                    "/api/auth/session",
                    None,
                )
                .await
                .ok(),
            // A committed session existed but this bridge has no usable
            // origin, so no remote call was attempted.
            Err(_) => None,
        },
        // Nothing was signed in locally, so there is no remote session this
        // bridge can honestly claim to have revoked.
        None => None,
    };

    // Clearing the local jar is not evidence of a remote revocation: only an
    // exact bounded server acknowledgement is reported as `confirmed`, and any
    // transport fault, redirect, or malformed body as `unconfirmed`.
    Ok(sign_out_payload(revocation_outcome(
        had_session,
        remote.as_ref().map(|(status, value)| (*status, value)),
    )))
}

#[tauri::command]
pub async fn bridge_api(
    app: tauri::AppHandle,
    bridge: State<'_, Bridge>,
    method: String,
    path: String,
    body: Option<Value>,
    expected_generation: Option<Value>,
) -> Result<Value, ApiError> {
    let health_probe = method.eq_ignore_ascii_case("GET") && path == "/api/healthz";
    let expected = bridge.command_generation(expected_generation.as_ref(), health_probe)?;
    let method = reqwest::Method::from_bytes(method.to_uppercase().as_bytes())
        .map_err(|_| ApiError::transport("Unsupported method"))?;
    if method != reqwest::Method::GET
        && method != reqwest::Method::POST
        && method != reqwest::Method::DELETE
    {
        return Err(ApiError::transport("Unsupported method"));
    }
    if let Some(expected) = expected {
        check_api_route(&method, &path)?;
        bridge
            .hosted_request(&app, method, &path, body, expected)
            .await
    } else {
        // Local has no approval surface. Refuse a decision explicitly rather
        // than smuggling it into the LocalTransport allowlist.
        #[cfg(all(
            any(test, feature = "local-dev", feature = "bundled-runtime"),
            target_os = "linux"
        ))]
        if is_local_approval_decision(&method, &path) {
            return Err(ApiError::local_approvals_unavailable());
        }
        #[cfg(all(
            any(test, feature = "local-dev", feature = "bundled-runtime"),
            target_os = "linux"
        ))]
        {
            bridge.local_request(method, &path, body).await
        }
        #[cfg(not(all(
            any(test, feature = "local-dev", feature = "bundled-runtime"),
            target_os = "linux"
        )))]
        {
            Err(ApiError::transport("Unsupported bridge request"))
        }
    }
}

/// Open one SSE subscription. Frames arrive as `chat-event`.
#[tauri::command]
pub async fn bridge_open_stream(
    app: tauri::AppHandle,
    bridge: State<'_, Bridge>,
    thread_id: String,
    after: u64,
    expected_generation: Option<Value>,
) -> Result<(), ApiError> {
    let expected = bridge.command_generation(expected_generation.as_ref(), false)?;
    if !is_id_segment(&thread_id) {
        return Err(ApiError::transport("Unsupported bridge request"));
    }
    let Some(expected) = expected else {
        #[cfg(all(
            any(test, feature = "local-dev", feature = "bundled-runtime"),
            target_os = "linux"
        ))]
        {
            return bridge.open_local_stream(&app, thread_id, after).await;
        }
        #[cfg(not(all(
            any(test, feature = "local-dev", feature = "bundled-runtime"),
            target_os = "linux"
        )))]
        {
            return Err(ApiError::transport("Unsupported bridge request"));
        }
    };
    let hosted = bridge.hosted().ok_or_else(ApiError::hosted_unconfigured)?;
    let streams = Arc::clone(&bridge.streams);

    // Snapshot the committed client and register this stream in one critical
    // section (session lock, then registry lock), so a sign-in or sign-out
    // transition cannot fall between them. Registration is also atomic with
    // the cancellation signal, so an older task either sees the new generation
    // under the same lock (and emits nothing) or is already gone. There is no
    // Hosted closed flag.
    //
    // A refused identity or registry is a fixed local error, propagated before
    // the task below is spawned or any request is built — never `transport`.
    let HostedStream {
        client,
        url,
        registration,
        mut cancel_rx,
        session_generation,
    } = hosted.register_stream(&streams, &thread_id, after, expected)?;

    let handle = app.clone();
    let id = thread_id;

    tauri::async_runtime::spawn(async move {
        let state = |value| {
            emit_stream_state(
                &streams,
                &handle,
                &id,
                registration,
                stream_payload(value, Some(session_generation)),
            );
        };
        let finish = || {
            finish_stream(
                &streams,
                &handle,
                &id,
                registration,
                Some(session_generation),
            )
        };
        let deadline = Instant::now() + hosted::STREAM_HEADER_TIMEOUT;
        let mut stream_request = client
            .get(url.clone())
            .header(reqwest::header::ORIGIN, url.origin().ascii_serialization())
            .header("Accept", "text/event-stream");
        if is_loopback_url(&url) {
            match local_owner_bearer() {
                Some(value) => {
                    stream_request =
                        stream_request.header(reqwest::header::AUTHORIZATION, value);
                }
                None => {
                    finish();
                    return;
                }
            }
        }
        let request = stream_request.send();

        // The header phase is cancellable and bounded. The body is long-lived
        // only after a success response actually arrives.
        let response = match race_stream_headers(&mut cancel_rx, deadline, request).await {
            StreamHeaders::Cancelled => {
                finish();
                return;
            }
            StreamHeaders::TimedOut => {
                state(json!({
                    "threadId": &id,
                    "state": "error",
                    "message": "The server took too long to open the live stream.",
                }));
                finish();
                return;
            }
            StreamHeaders::Ready(Err(_)) => {
                state(json!({
                    "threadId": &id,
                    "state": "error",
                    "message": "The server did not answer the live stream.",
                }));
                finish();
                return;
            }
            StreamHeaders::Ready(Ok(response)) => response,
        };

        if !response.status().is_success() {
            state(json!({
                "threadId": &id,
                "state": "error",
                "status": response.status().as_u16(),
            }));
            finish();
            return;
        }

        state(json!({ "threadId": &id, "state": "open" }));

        let mut body = response.bytes_stream();
        // Bytes are framed before decoding: a chunk may split a delimiter or
        // one multi-byte UTF-8 sequence. Only complete frames are decoded, and
        // an incomplete frame is bounded before the buffer grows.
        let mut frames = hosted::SseFrames::new(hosted::STREAM_FRAME_LIMIT);

        loop {
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => break,
                chunk = body.next() => match chunk {
                    Some(Ok(bytes)) => match frames.push(&bytes) {
                        Ok(complete) => {
                            for frame in complete {
                                if let Some(event) = frame_event(&id, &frame) {
                                    streams.emit_if_current(&id, registration, || {
                                        let _ = handle.emit(
                                            "chat-event",
                                            stream_payload(event, Some(session_generation)),
                                        );
                                    });
                                }
                            }
                        }
                        Err(_) => {
                            state(json!({
                                "threadId": &id,
                                "state": "error",
                                "message": "The live stream sent a frame the desktop could not read.",
                            }));
                            break;
                        }
                    },
                    Some(Err(_)) => {
                        state(json!({
                            "threadId": &id,
                            "state": "error",
                            "message": "The live stream stopped.",
                        }));
                        break;
                    }
                    None => break,
                },
            }
        }

        finish();
    });

    Ok(())
}

#[tauri::command]
pub fn bridge_close_stream(
    bridge: State<'_, Bridge>,
    thread_id: String,
    expected_generation: Option<Value>,
) -> Result<(), ApiError> {
    if bridge.is_local() {
        #[cfg(all(
            any(test, feature = "local-dev", feature = "bundled-runtime"),
            target_os = "linux"
        ))]
        bridge.close_local_stream(&thread_id);
        return Ok(());
    }
    let expected = bridge
        .command_generation(expected_generation.as_ref(), false)?
        .ok_or_else(ApiError::hosted_generation_required)?;
    let hosted = bridge.hosted().ok_or_else(ApiError::hosted_unconfigured)?;
    hosted.close_stream(&bridge.streams, &thread_id, expected)
}

/// Feed one Local SSE chunk. Frames end with a blank line, so drain every
/// complete frame and report whether the incomplete leftover exceeds `limit`.
/// The hosted path keeps its own limits; this bound is Local-only.
fn feed_local_stream(
    buffer: &mut String,
    bytes: &[u8],
    limit: usize,
    mut on_frame: impl FnMut(&str),
) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut rest = text.as_ref();
    while !rest.is_empty() {
        // A complete frame is drained as soon as its blank line arrives, so
        // it never counts against the incomplete-frame bound.
        if let Some(index) = rest.find("\n\n") {
            buffer.push_str(&rest[..index + 2]);
            rest = &rest[index + 2..];
            while let Some(index) = buffer.find("\n\n") {
                let frame: String = buffer.drain(..index + 2).collect();
                on_frame(&frame);
            }
            continue;
        }
        let room = limit.saturating_add(1).saturating_sub(buffer.len());
        if room == 0 {
            return true;
        }
        let mut take = rest.len().min(room);
        while !rest.is_char_boundary(take) {
            take -= 1;
        }
        if take == 0 {
            return true;
        }
        buffer.push_str(&rest[..take]);
        rest = &rest[take..];
        while let Some(index) = buffer.find("\n\n") {
            let frame: String = buffer.drain(..index + 2).collect();
            on_frame(&frame);
        }
        if buffer.len() > limit {
            return true;
        }
    }
    false
}

/// Parse one SSE frame into the shared `chat-event` payload. Callers emit the
/// result through the stream registry so it is guarded by stream ownership.
fn frame_event(thread_id: &str, frame: &str) -> Option<Value> {
    let mut id: Option<String> = None;
    let mut event: Option<String> = None;
    let mut data = String::new();

    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("id:") {
            id = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        }
    }

    if data.is_empty() {
        return None;
    }

    let parsed: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
    let kind = event.or_else(|| {
        parsed
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
    });

    Some(json!({
        "threadId": thread_id,
        "id": id,
        "event": kind,
        "data": parsed,
    }))
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
