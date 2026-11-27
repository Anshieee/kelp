//! Synthetic, loopback-only account sign-in fixture.
//!
//! This module is a disposable preview fixture, **not** a production OIDC
//! client or a claim of production OIDC correctness. It has one exact issuer
//! origin, one exact browser callback, one pinned Ed25519 verification key and
//! a deliberately small fixed access schema. It must not be linked into a
//! distributable Tauri binary or pointed at a live issuer. Loopback is not
//! peer attestation or a boundary against the same OS user.
//!
//! Frozen verifier behaviour:
//!
//! * `SyntheticAuth::new` accepts only an explicit
//!   `http://127.0.0.1:<nonzero-port>` origin with no userinfo, path beyond
//!   `/`, query or fragment. Issuer, token and access endpoints are derived
//!   from that origin, never from callback input.
//! * `begin` binds `127.0.0.1:0` synchronously on an owned libc socket with
//!   `SO_REUSEADDR` disabled, close-on-exec and nonblocking preserved; it
//!   creates 32 random bytes each for `state`, `nonce` and the PKCE verifier,
//!   and exposes only the S256 challenge in the authorization URL. One attempt
//!   may be active.
//! * `finish` consumes the attempt and only returns after a valid callback and
//!   a strict token exchange. Stray traffic gets a fixed error page and does
//!   not consume the attempt. The valid authorization code is exchanged once.
//! * Token responses are bounded, require exactly the documented JSON fields,
//!   require `Bearer`, and require a JOSE `EdDSA` ID token signed by the pinned
//!   key. Claims must be exactly `iss`, `aud`, `sub`, `sid`, `nonce`, `iat`,
//!   `exp`; `iss`, `aud`, `nonce`, expiry and subject/session bounds are checked.
//!   The token envelope, access envelope, JOSE header and signed claims must
//!   all be JSON objects, never positional arrays, and duplicate known fields
//!   are rejected by typed serde rather than last-wins. The ID token is never
//!   returned or accepted as the access token.
//! * Access is a bounded GET with exactly one `Authorization: Bearer` header,
//!   no query, no cookies, no redirects and no proxy. The response must contain
//!   a server-issued canonical lowercase UUID and one of the five frozen
//!   statuses. `model_alias` is required only for `ready`.
//! * `TokenBundle` stores the access and refresh credentials in [`Zeroizing`]
//!   strings, is bound to the originating `SyntheticAuth` instance, tracks the
//!   server-provided `expires_in` locally, and intentionally implements
//!   neither `Clone`, `Debug` nor `Serialize`. `access` refuses a foreign or
//!   expired bundle before any request.

use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use reqwest::blocking::Client;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::redirect::Policy;
use reqwest::Url;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair as _, UnparsedPublicKey, ED25519};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const CALLBACK_PATH: &str = "/oauth/callback";
const AUTHORIZE_PATH: &str = "/authorize";
const TOKEN_PATH: &str = "/token";
const ACCESS_PATH: &str = "/desktop/v1/access";

const MAX_CALLBACK_BYTES: usize = 8 * 1024;
const MAX_TOKEN_RESPONSE_BYTES: usize = 8 * 1024;
const MAX_ACCESS_RESPONSE_BYTES: usize = 8 * 1024;
const MAX_AUTH_CODE_BYTES: usize = 512;
const MAX_STATE_BYTES: usize = 128;
const MAX_ACCESS_TOKEN_BYTES: usize = 4096;
const MIN_ACCESS_TOKEN_BYTES: usize = 16;
const MAX_REFRESH_TOKEN_BYTES: usize = 1024;
const MAX_ID_TOKEN_BYTES: usize = 4096;
const MAX_SUBJECT_BYTES: usize = 128;
const MAX_MODEL_ALIAS_BYTES: usize = 64;
const MAX_EXPIRES_IN_SECS: u64 = 3600;
const MAX_ID_TOKEN_LIFETIME_SECS: u64 = 900;
const CLOCK_SKEW_SECS: u64 = 60;
const MAX_POLICY_VERSION: u32 = 1_000_000;

const ACCESS_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CALLBACK_READ_SLICE: Duration = Duration::from_millis(200);
const ACCEPT_POLL: Duration = Duration::from_millis(2);

const COMPLETION_BODY: &[u8] = b"<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Kelp preview sign-in</title></head><body><p>Sign-in complete. You can return to Kelp.</p></body></html>";
const FAILURE_BODY: &[u8] = b"<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Kelp preview sign-in</title></head><body><p>Sign-in could not be completed. Return to Kelp and try again.</p></body></html>";

/// Errors returned by the synthetic auth fixture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// The issuer was not the exact supported loopback HTTP origin.
    InvalidIssuer,
    /// The client id was empty, too long or not visible ASCII.
    InvalidClientId,
    /// A browser attempt is already active for this auth.
    AttemptInProgress,
    /// The system random source failed.
    Randomness,
    /// The loopback callback listener failed.
    CallbackIo,
    /// The caller-provided overall deadline elapsed.
    DeadlineExceeded,
    /// The caller requested cancellation.
    Cancelled,
    /// The token request could not be completed.
    TokenTransport,
    /// The token endpoint returned a non-200 status.
    TokenStatus(u16),
    /// The token response was malformed or failed strict validation.
    TokenResponseMalformed,
    /// The token response exceeded the fixed size cap.
    TokenResponseOversized,
    /// The ID token was not a bounded three-part JOSE object.
    IdTokenMalformed,
    /// The ID token signature did not verify with the pinned key.
    IdTokenSignature,
    /// The ID token claims failed validation.
    IdTokenClaims,
    /// The access token was not a bounded opaque token.
    AccessTokenInvalid,
    /// The locally tracked access-token lifetime has elapsed.
    AccessTokenExpired,
    /// The token response tried to reuse the ID token as access authority.
    AccessTokenIsIdToken,
    /// The access request could not be completed.
    AccessTransport,
    /// The access endpoint returned a non-200 status.
    AccessStatus(u16),
    /// The access response was malformed or failed strict validation.
    AccessResponseMalformed,
    /// The access response exceeded the fixed size cap.
    AccessResponseOversized,
    /// An attempt or token bundle belongs to a different `SyntheticAuth` instance.
    AuthMismatch,
    /// An internal invariant failed, such as a pre-epoch clock.
    Internal,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidIssuer => "issuer must be an explicit loopback HTTP origin",
            Self::InvalidClientId => "client id is invalid",
            Self::AttemptInProgress => "an authorization attempt is already active",
            Self::Randomness => "randomness unavailable",
            Self::CallbackIo => "callback listener failed",
            Self::DeadlineExceeded => "authorization deadline exceeded",
            Self::Cancelled => "authorization cancelled",
            Self::TokenTransport => "token request failed",
            Self::TokenStatus(_) => "token endpoint returned an error status",
            Self::TokenResponseMalformed => "token response malformed",
            Self::TokenResponseOversized => "token response too large",
            Self::IdTokenMalformed => "ID token malformed",
            Self::IdTokenSignature => "ID token signature invalid",
            Self::IdTokenClaims => "ID token claims invalid",
            Self::AccessTokenInvalid => "access token invalid",
            Self::AccessTokenExpired => "access token expired",
            Self::AccessTokenIsIdToken => "access token must not be the ID token",
            Self::AccessTransport => "access request failed",
            Self::AccessStatus(_) => "access endpoint returned an error status",
            Self::AccessResponseMalformed => "access response malformed",
            Self::AccessResponseOversized => "access response too large",
            Self::AuthMismatch => "authorization attempt or credential belongs to another auth",
            Self::Internal => "internal fixture error",
        })
    }
}

impl std::error::Error for AuthError {}

/// A server-issued, canonical lowercase UUID account identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountId(String);

impl AccountId {
    /// Returns the canonical lowercase UUID text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parse(value: &str) -> Result<Self, AuthError> {
        if value.len() != 36 {
            return Err(AuthError::AccessResponseMalformed);
        }
        for (index, byte) in value.bytes().enumerate() {
            match index {
                8 | 13 | 18 | 23 => {
                    if byte != b'-' {
                        return Err(AuthError::AccessResponseMalformed);
                    }
                }
                _ => {
                    if !matches!(byte, b'0'..=b'9' | b'a'..=b'f') {
                        return Err(AuthError::AccessResponseMalformed);
                    }
                }
            }
        }
        Ok(Self(value.to_string()))
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The five frozen preview access states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewAccess {
    /// The account may use the approved text model.
    Ready {
        /// Server-issued canonical lowercase UUID.
        account_id: AccountId,
        /// Version of the text disclosure accepted by policy.
        text_policy_version: u32,
        /// Server-selected text model alias.
        model_alias: String,
    },
    /// The account is signed in but has no preview grant.
    PreviewNotEnabled {
        /// Server-issued canonical lowercase UUID.
        account_id: AccountId,
        /// Version of the text disclosure accepted by policy.
        text_policy_version: u32,
    },
    /// The account's preview grant has expired.
    PreviewExpired {
        /// Server-issued canonical lowercase UUID.
        account_id: AccountId,
        /// Version of the text disclosure accepted by policy.
        text_policy_version: u32,
    },
    /// The account must accept the current text disclosure.
    ConsentRequired {
        /// Server-issued canonical lowercase UUID.
        account_id: AccountId,
        /// Version of the text disclosure accepted by policy.
        text_policy_version: u32,
    },
    /// The service is paused by the operator.
    ServicePaused {
        /// Server-issued canonical lowercase UUID.
        account_id: AccountId,
        /// Version of the text disclosure accepted by policy.
        text_policy_version: u32,
    },
}

/// In-memory credentials. Intentionally neither `Clone`, `Debug` nor
/// `Serialize`.
///
/// The bundle is bound to the originating auth and carries the local
/// access-token expiry. It is not an authentication result on its own.
pub struct TokenBundle {
    inner: Arc<AuthInner>,
    access_token: Zeroizing<String>,
    refresh_token: Zeroizing<String>,
    subject: String,
    session_id: String,
    expires_at: Instant,
}

impl TokenBundle {
    /// Stable issuer-scoped subject for the coordinator only.
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// Issuer session identifier for the coordinator only.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Rotating refresh credential for the coordinator only.
    pub fn refresh_token(&self) -> &str {
        &self.refresh_token
    }
}

struct AuthInner {
    issuer: String,
    authorize_endpoint: Url,
    token_endpoint: Url,
    access_endpoint: Url,
    client_id: String,
    verifying_key: [u8; 32],
    attempt_active: AtomicBool,
}

/// Pinned synthetic issuer/client configuration.
#[derive(Clone)]
pub struct SyntheticAuth {
    inner: Arc<AuthInner>,
}

impl SyntheticAuth {
    /// Creates a fixture bound to one exact loopback issuer origin.
    ///
    /// `signing_key` is used only to derive the pinned Ed25519 verification
    /// key; this type never signs tokens.
    pub fn new(
        issuer_base: Url,
        client_id: &str,
        signing_key: [u8; 32],
    ) -> Result<Self, AuthError> {
        let issuer = validate_issuer(&issuer_base)?;
        if client_id.is_empty()
            || client_id.len() > 128
            || !client_id.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(AuthError::InvalidClientId);
        }

        let seed = Zeroizing::new(signing_key);
        let keypair =
            Ed25519KeyPair::from_seed_unchecked(&seed[..]).map_err(|_| AuthError::Internal)?;
        let mut verifying_key = [0u8; 32];
        verifying_key.copy_from_slice(keypair.public_key().as_ref());

        let make_endpoint = |path: &str| {
            Url::parse(&format!("{issuer}{path}")).map_err(|_| AuthError::InvalidIssuer)
        };
        Ok(Self {
            inner: Arc::new(AuthInner {
                issuer: issuer.clone(),
                authorize_endpoint: make_endpoint(AUTHORIZE_PATH)?,
                token_endpoint: make_endpoint(TOKEN_PATH)?,
                access_endpoint: make_endpoint(ACCESS_PATH)?,
                client_id: client_id.to_string(),
                verifying_key,
                attempt_active: AtomicBool::new(false),
            }),
        })
    }

    /// Binds the exact loopback callback before returning an authorization URL.
    pub fn begin(&self) -> Result<BrowserAttempt, AuthError> {
        if self
            .inner
            .attempt_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(AuthError::AttemptInProgress);
        }
        let active = ActiveAttempt {
            inner: Arc::clone(&self.inner),
        };

        let listener = bind_loopback_listener()?;
        let port = listener
            .local_addr()
            .map_err(|_| AuthError::CallbackIo)?
            .port();
        if port == 0 {
            return Err(AuthError::CallbackIo);
        }

        let state = random_b64()?;
        let nonce = random_b64()?;
        let verifier = Zeroizing::new(random_b64()?);
        let challenge = b64(digest::digest(&digest::SHA256, verifier.as_bytes()).as_ref());
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");

        let mut authorization_url = self.inner.authorize_endpoint.clone();
        {
            let mut query = authorization_url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &self.inner.client_id)
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("scope", "openid")
                .append_pair("state", &state)
                .append_pair("nonce", &nonce)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256");
        }

        Ok(BrowserAttempt {
            inner: Arc::clone(&self.inner),
            listener: Some(listener),
            redirect_uri,
            state,
            nonce,
            verifier,
            authorization_url,
            _active: active,
        })
    }

    /// Reads the bounded access status for a previously authenticated account.
    pub fn access(&self, tokens: &TokenBundle) -> Result<PreviewAccess, AuthError> {
        if !Arc::ptr_eq(&tokens.inner, &self.inner) {
            return Err(AuthError::AuthMismatch);
        }
        if Instant::now() >= tokens.expires_at {
            return Err(AuthError::AccessTokenExpired);
        }
        let access_token = tokens.access_token.as_str();
        if !valid_access_token(access_token) {
            return Err(AuthError::AccessTokenInvalid);
        }
        // HeaderValue is bearer-sensitive: it is constructed only for the
        // single Authorization header, marked sensitive, and never printed or
        // returned.
        let header = bearer_header(access_token)?;
        let client = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .timeout(ACCESS_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|_| AuthError::AccessTransport)?;
        let response = client
            .get(self.inner.access_endpoint.clone())
            .header(AUTHORIZATION, header)
            .header(ACCEPT, "application/json")
            .send()
            .map_err(|_| AuthError::AccessTransport)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(AuthError::AccessStatus(status));
        }
        if !json_content_type(&response) {
            return Err(AuthError::AccessResponseMalformed);
        }
        let mut limited = response.take((MAX_ACCESS_RESPONSE_BYTES as u64) + 1);
        let mut body = Vec::new();
        limited
            .read_to_end(&mut body)
            .map_err(|_| AuthError::AccessTransport)?;
        if body.len() > MAX_ACCESS_RESPONSE_BYTES {
            return Err(AuthError::AccessResponseOversized);
        }
        let response: AccessResponse =
            parse_json_object(&body, AuthError::AccessResponseMalformed)?;
        let account_id = AccountId::parse(&response.account_id)?;
        if response.text_policy_version == 0 || response.text_policy_version > MAX_POLICY_VERSION {
            return Err(AuthError::AccessResponseMalformed);
        }
        match response.status.as_str() {
            "ready" => {
                let alias = response
                    .model_alias
                    .ok_or(AuthError::AccessResponseMalformed)?;
                if !valid_model_alias(&alias) {
                    return Err(AuthError::AccessResponseMalformed);
                }
                Ok(PreviewAccess::Ready {
                    account_id,
                    text_policy_version: response.text_policy_version,
                    model_alias: alias,
                })
            }
            "preview_not_enabled" => {
                reject_alias_when_denied(&response)?;
                Ok(PreviewAccess::PreviewNotEnabled {
                    account_id,
                    text_policy_version: response.text_policy_version,
                })
            }
            "preview_expired" => {
                reject_alias_when_denied(&response)?;
                Ok(PreviewAccess::PreviewExpired {
                    account_id,
                    text_policy_version: response.text_policy_version,
                })
            }
            "consent_required" => {
                reject_alias_when_denied(&response)?;
                Ok(PreviewAccess::ConsentRequired {
                    account_id,
                    text_policy_version: response.text_policy_version,
                })
            }
            "service_paused" => {
                reject_alias_when_denied(&response)?;
                Ok(PreviewAccess::ServicePaused {
                    account_id,
                    text_policy_version: response.text_policy_version,
                })
            }
            _ => Err(AuthError::AccessResponseMalformed),
        }
    }
}

struct ActiveAttempt {
    inner: Arc<AuthInner>,
}

impl Drop for ActiveAttempt {
    fn drop(&mut self) {
        self.inner.attempt_active.store(false, Ordering::Release);
    }
}

/// A started, single-use browser authorization attempt.
pub struct BrowserAttempt {
    inner: Arc<AuthInner>,
    listener: Option<TcpListener>,
    redirect_uri: String,
    state: String,
    nonce: String,
    verifier: Zeroizing<String>,
    authorization_url: Url,
    _active: ActiveAttempt,
}

impl BrowserAttempt {
    /// The exact authorization URL to hand to the system browser.
    pub fn authorization_url(&self) -> &Url {
        &self.authorization_url
    }

    /// Waits for exactly one valid callback, exchanges its code once, and
    /// verifies the resulting credentials.
    ///
    /// The attempt is consumed regardless of the result. Stray invalid
    /// callbacks receive a fixed error page and do not consume the attempt.
    /// `auth` must be the instance that created this attempt; a different
    /// instance is rejected with [`AuthError::AuthMismatch`].
    pub fn finish(
        self,
        auth: &SyntheticAuth,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<TokenBundle, AuthError> {
        if !Arc::ptr_eq(&self.inner, &auth.inner) {
            return Err(AuthError::AuthMismatch);
        }
        let BrowserAttempt {
            inner,
            listener,
            redirect_uri,
            state,
            nonce,
            verifier,
            authorization_url: _,
            _active,
        } = self;
        let listener = listener.ok_or(AuthError::Internal)?;
        let expected_host = format!(
            "127.0.0.1:{}",
            listener
                .local_addr()
                .map_err(|_| AuthError::CallbackIo)?
                .port()
        );

        let (code, mut stream) =
            accept_callback(&listener, &expected_host, &state, deadline, cancelled)?;
        let code = Zeroizing::new(code);
        if let Err(error) = check_deadline_cancel(deadline, cancelled) {
            let _ = write_page(&mut stream, 400, "Bad Request", FAILURE_BODY);
            return Err(error);
        }

        let tokens = match exchange_code(
            &inner,
            &redirect_uri,
            verifier.as_str(),
            &nonce,
            code.as_str(),
            deadline,
            cancelled,
        ) {
            Ok(tokens) => tokens,
            Err(error) => {
                let _ = write_page(&mut stream, 400, "Bad Request", FAILURE_BODY);
                return Err(error);
            }
        };
        if let Err(error) = check_deadline_cancel(deadline, cancelled) {
            let _ = write_page(&mut stream, 400, "Bad Request", FAILURE_BODY);
            return Err(error);
        }
        let _ = write_page(&mut stream, 200, "OK", COMPLETION_BODY);
        check_deadline_cancel(deadline, cancelled)?;
        Ok(tokens)
    }
}

fn validate_issuer(issuer_base: &Url) -> Result<String, AuthError> {
    if issuer_base.scheme() != "http"
        || issuer_base.host_str() != Some("127.0.0.1")
        || !issuer_base.username().is_empty()
        || issuer_base.password().is_some()
        || issuer_base.query().is_some()
        || issuer_base.fragment().is_some()
        || !matches!(issuer_base.path(), "" | "/")
    {
        return Err(AuthError::InvalidIssuer);
    }
    let port = issuer_base.port().ok_or(AuthError::InvalidIssuer)?;
    if port == 0 {
        return Err(AuthError::InvalidIssuer);
    }
    Ok(format!("http://127.0.0.1:{port}"))
}

fn bind_loopback_listener() -> Result<TcpListener, AuthError> {
    // SAFETY: plain libc socket creation. The descriptor is immediately owned
    // by OwnedFd, so every later error path closes it. SOCK_CLOEXEC keeps it
    // out of child processes and SO_REUSEADDR is explicitly disabled below.
    let raw_fd = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            libc::IPPROTO_TCP,
        )
    };
    if raw_fd < 0 {
        return Err(AuthError::CallbackIo);
    }
    // SAFETY: raw_fd is a fresh, uniquely owned descriptor from socket(2).
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let no_reuse: libc::c_int = 0;
    // SAFETY: fd is live and the pointer/size describe a c_int option value.
    let reuse_rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            &no_reuse as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if reuse_rc != 0 {
        return Err(AuthError::CallbackIo);
    }

    let address = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            // 127.0.0.1 in network byte order, independent of host endianness.
            s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: fd is live; address and size point to a valid sockaddr_in.
    let bind_rc = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            &address as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if bind_rc != 0 {
        return Err(AuthError::CallbackIo);
    }
    // SAFETY: fd is a bound stream socket and remains owned by OwnedFd.
    if unsafe { libc::listen(fd.as_raw_fd(), 16) } != 0 {
        return Err(AuthError::CallbackIo);
    }

    let listener = TcpListener::from(fd);
    listener
        .set_nonblocking(true)
        .map_err(|_| AuthError::CallbackIo)?;
    Ok(listener)
}

fn random_b64() -> Result<String, AuthError> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    SystemRandom::new()
        .fill(&mut bytes[..])
        .map_err(|_| AuthError::Randomness)?;
    Ok(b64(&bytes[..]))
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn check_deadline_cancel(deadline: Instant, cancelled: &AtomicBool) -> Result<Duration, AuthError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(AuthError::Cancelled);
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(AuthError::DeadlineExceeded);
    }
    Ok(remaining)
}

enum CallbackOutcome {
    Code(String),
    Rejected,
}

enum CallbackRead {
    Header(Vec<u8>),
    TooLarge,
    Invalid,
}

fn accept_callback(
    listener: &TcpListener,
    expected_host: &str,
    expected_state: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(String, TcpStream), AuthError> {
    loop {
        let remaining = check_deadline_cancel(deadline, cancelled)?;
        match listener.accept() {
            Ok((mut stream, peer)) => {
                if !peer.ip().is_loopback() {
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let slice = remaining
                    .min(CALLBACK_READ_SLICE)
                    .max(Duration::from_millis(1));
                let _ = stream.set_read_timeout(Some(slice));
                let _ = stream.set_write_timeout(Some(slice));
                match handle_callback(
                    &mut stream,
                    expected_host,
                    expected_state,
                    deadline,
                    cancelled,
                )? {
                    CallbackOutcome::Code(code) => return Ok((code, stream)),
                    CallbackOutcome::Rejected => continue,
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let sleep = ACCEPT_POLL.min(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1)),
                );
                std::thread::sleep(sleep);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(AuthError::CallbackIo),
        }
    }
}

fn handle_callback(
    stream: &mut TcpStream,
    expected_host: &str,
    expected_state: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<CallbackOutcome, AuthError> {
    let buffer = match read_callback(stream, deadline, cancelled)? {
        CallbackRead::Header(buffer) => buffer,
        CallbackRead::TooLarge => {
            let _ = write_page(stream, 431, "Request Header Fields Too Large", FAILURE_BODY);
            return Ok(CallbackOutcome::Rejected);
        }
        CallbackRead::Invalid => {
            let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
            return Ok(CallbackOutcome::Rejected);
        }
    };

    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(&buffer) {
        Ok(parsed) if parsed.is_complete() => {}
        _ => {
            let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
            return Ok(CallbackOutcome::Rejected);
        }
    }

    if request.version != Some(1) {
        let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
        return Ok(CallbackOutcome::Rejected);
    }
    if request.method != Some("GET") {
        let _ = write_page(stream, 405, "Method Not Allowed", FAILURE_BODY);
        return Ok(CallbackOutcome::Rejected);
    }
    let target = match request.path {
        Some(target) => target,
        None => {
            let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
            return Ok(CallbackOutcome::Rejected);
        }
    };

    let mut host_count = 0;
    let mut host_ok = false;
    let mut framing = false;
    for header in request.headers {
        if header.name.eq_ignore_ascii_case("host") {
            host_count += 1;
            host_ok = header.value == expected_host.as_bytes();
        } else if header.name.eq_ignore_ascii_case("content-length")
            || header.name.eq_ignore_ascii_case("transfer-encoding")
        {
            framing = true;
        }
    }
    if framing {
        let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
        return Ok(CallbackOutcome::Rejected);
    }
    if host_count != 1 || !host_ok {
        let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
        return Ok(CallbackOutcome::Rejected);
    }

    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    if path != CALLBACK_PATH {
        let _ = write_page(stream, 404, "Not Found", FAILURE_BODY);
        return Ok(CallbackOutcome::Rejected);
    }
    let Some(query) = query else {
        let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
        return Ok(CallbackOutcome::Rejected);
    };
    let (code, state) = match parse_callback_query(query) {
        Ok(parsed) => parsed,
        Err(()) => {
            let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
            return Ok(CallbackOutcome::Rejected);
        }
    };
    if !constant_time_eq(&state, expected_state) {
        let _ = write_page(stream, 400, "Bad Request", FAILURE_BODY);
        return Ok(CallbackOutcome::Rejected);
    }
    check_deadline_cancel(deadline, cancelled)?;
    Ok(CallbackOutcome::Code(code))
}

fn read_callback(
    stream: &mut TcpStream,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<CallbackRead, AuthError> {
    let mut buffer = Vec::new();
    let mut scratch = [0u8; 1024];
    loop {
        check_deadline_cancel(deadline, cancelled)?;
        if buffer.len() > MAX_CALLBACK_BYTES {
            return Ok(CallbackRead::TooLarge);
        }
        if let Some(end) = find_header_end(&buffer) {
            if buffer.len() > end + 4 {
                return Ok(CallbackRead::Invalid);
            }
            return Ok(CallbackRead::Header(buffer));
        }
        match stream.read(&mut scratch) {
            Ok(0) => return Ok(CallbackRead::Invalid),
            Ok(read) => {
                buffer.extend_from_slice(&scratch[..read]);
                if buffer.len() > MAX_CALLBACK_BYTES {
                    return Ok(CallbackRead::TooLarge);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return Ok(CallbackRead::Invalid),
        }
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_callback_query(query: &str) -> Result<(String, String), ()> {
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            return Err(());
        }
        let (name, value) = pair.split_once('=').ok_or(())?;
        match name {
            "code" => {
                if code.is_some() || !valid_callback_value(value, MAX_AUTH_CODE_BYTES) {
                    return Err(());
                }
                code = Some(value.to_string());
            }
            "state" => {
                if state.is_some() || !valid_callback_value(value, MAX_STATE_BYTES) {
                    return Err(());
                }
                state = Some(value.to_string());
            }
            _ => return Err(()),
        }
    }
    Ok((code.ok_or(())?, state.ok_or(())?))
}

fn valid_callback_value(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn exchange_code(
    inner: &Arc<AuthInner>,
    redirect_uri: &str,
    verifier: &str,
    expected_nonce: &str,
    code: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<TokenBundle, AuthError> {
    let remaining = check_deadline_cancel(deadline, cancelled)?;
    let client = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .timeout(remaining)
        .connect_timeout(remaining.min(CONNECT_TIMEOUT))
        .build()
        .map_err(|_| AuthError::TokenTransport)?;
    let body = Zeroizing::new(form_body(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", &inner.client_id),
        ("code_verifier", verifier),
    ]));
    let response = client
        .post(inner.token_endpoint.clone())
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(body.as_bytes().to_vec())
        .send()
        .map_err(|_| {
            if Instant::now() >= deadline {
                AuthError::DeadlineExceeded
            } else {
                AuthError::TokenTransport
            }
        })?;
    if cancelled.load(Ordering::Acquire) {
        return Err(AuthError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(AuthError::DeadlineExceeded);
    }
    let status = response.status().as_u16();
    if status != 200 {
        return Err(AuthError::TokenStatus(status));
    }
    if !json_content_type(&response) {
        return Err(AuthError::TokenResponseMalformed);
    }
    let mut limited = response.take((MAX_TOKEN_RESPONSE_BYTES as u64) + 1);
    let mut bytes = Zeroizing::new(Vec::new());
    limited.read_to_end(&mut bytes).map_err(|_| {
        if Instant::now() >= deadline {
            AuthError::DeadlineExceeded
        } else {
            AuthError::TokenTransport
        }
    })?;
    if bytes.len() > MAX_TOKEN_RESPONSE_BYTES {
        return Err(AuthError::TokenResponseOversized);
    }
    if Instant::now() >= deadline {
        return Err(AuthError::DeadlineExceeded);
    }
    let response: TokenResponse = parse_json_object(&bytes, AuthError::TokenResponseMalformed)?;
    if response.token_type != "Bearer"
        || response.expires_in == 0
        || response.expires_in > MAX_EXPIRES_IN_SECS
    {
        return Err(AuthError::TokenResponseMalformed);
    }
    let expires_at = Instant::now()
        .checked_add(Duration::from_secs(response.expires_in))
        .ok_or(AuthError::TokenResponseMalformed)?;
    if !valid_access_token(&response.access_token) {
        return Err(AuthError::TokenResponseMalformed);
    }
    if !valid_refresh_token(&response.refresh_token) {
        return Err(AuthError::TokenResponseMalformed);
    }
    let access_token = Zeroizing::new(response.access_token);
    let refresh_token = Zeroizing::new(response.refresh_token);
    let id_token = Zeroizing::new(response.id_token);
    if access_token.as_str() == id_token.as_str() {
        return Err(AuthError::AccessTokenIsIdToken);
    }
    let claims = verify_id_token(inner, expected_nonce, id_token.as_str())?;
    if cancelled.load(Ordering::Acquire) {
        return Err(AuthError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(AuthError::DeadlineExceeded);
    }
    Ok(TokenBundle {
        inner: Arc::clone(inner),
        access_token,
        refresh_token,
        subject: claims.sub,
        session_id: claims.sid,
        expires_at,
    })
}

fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn form_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    encoded
}

fn json_content_type(response: &reqwest::blocking::Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().eq_ignore_ascii_case("application/json"))
        .unwrap_or(false)
}

fn bearer_header(access_token: &str) -> Result<HeaderValue, AuthError> {
    let bearer = Zeroizing::new(format!("Bearer {access_token}"));
    let mut header =
        HeaderValue::from_str(bearer.as_str()).map_err(|_| AuthError::AccessTokenInvalid)?;
    header.set_sensitive(true);
    Ok(header)
}

fn valid_access_token(token: &str) -> bool {
    (MIN_ACCESS_TOKEN_BYTES..=MAX_ACCESS_TOKEN_BYTES).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-'))
}

fn valid_refresh_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_REFRESH_TOKEN_BYTES
        && token.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_subject(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SUBJECT_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
}

fn valid_model_alias(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_MODEL_ALIAS_BYTES
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.' | b'_')
        })
}

fn reject_alias_when_denied(response: &AccessResponse) -> Result<(), AuthError> {
    if response.model_alias.is_some() {
        return Err(AuthError::AccessResponseMalformed);
    }
    Ok(())
}

fn parse_json_object<T: DeserializeOwned>(bytes: &[u8], error: AuthError) -> Result<T, AuthError> {
    // A derived struct also deserializes from a positional sequence. Require a
    // JSON object by shape, then let typed serde reject duplicate known fields
    // instead of materializing a Value map that would silently keep the last.
    if bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return Err(error);
    }
    serde_json::from_slice(bytes).map_err(|_| error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: u64,
    refresh_token: String,
    id_token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JwsHeader {
    alg: String,
    typ: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdClaims {
    iss: String,
    aud: String,
    sub: String,
    sid: String,
    nonce: String,
    exp: u64,
    iat: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessResponse {
    account_id: String,
    status: String,
    text_policy_version: u32,
    #[serde(default)]
    model_alias: Option<String>,
}

fn verify_id_token(
    inner: &AuthInner,
    expected_nonce: &str,
    token: &str,
) -> Result<IdClaims, AuthError> {
    if token.is_empty() || token.len() > MAX_ID_TOKEN_BYTES {
        return Err(AuthError::IdTokenMalformed);
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(AuthError::IdTokenMalformed);
    }
    let header_bytes = URL_SAFE_NO_PAD
        .decode(parts[0])
        .map_err(|_| AuthError::IdTokenMalformed)?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| AuthError::IdTokenMalformed)?;
    let signature = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| AuthError::IdTokenMalformed)?;
    if header_bytes.len() > 2048 || payload_bytes.len() > 2048 || signature.len() != 64 {
        return Err(AuthError::IdTokenMalformed);
    }
    let header: JwsHeader = parse_json_object(&header_bytes, AuthError::IdTokenMalformed)?;
    if header.alg != "EdDSA" || header.typ != "JWT" {
        return Err(AuthError::IdTokenMalformed);
    }
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let public_key = UnparsedPublicKey::new(&ED25519, &inner.verifying_key[..]);
    public_key
        .verify(signing_input.as_bytes(), &signature)
        .map_err(|_| AuthError::IdTokenSignature)?;

    let claims: IdClaims = parse_json_object(&payload_bytes, AuthError::IdTokenClaims)?;
    if claims.iss != inner.issuer
        || claims.aud != inner.client_id
        || !constant_time_eq(&claims.nonce, expected_nonce)
        || !valid_subject(&claims.sub)
        || !valid_subject(&claims.sid)
    {
        return Err(AuthError::IdTokenClaims);
    }
    let now = unix_now()?;
    if claims.exp <= now
        || claims.iat > now.saturating_add(CLOCK_SKEW_SECS)
        || claims.exp <= claims.iat
        || claims.exp - claims.iat > MAX_ID_TOKEN_LIFETIME_SECS
        || claims.exp - now > MAX_ID_TOKEN_LIFETIME_SECS
    {
        return Err(AuthError::IdTokenClaims);
    }
    Ok(claims)
}

fn unix_now() -> Result<u64, AuthError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| AuthError::Internal)
}

fn write_page(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Pragma: no-cache\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; frame-ancestors 'none'; base-uri 'none'\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests;
