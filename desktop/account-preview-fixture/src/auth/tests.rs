use super::*;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::blocking::Client;
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use ring::signature::Ed25519KeyPair;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

use crate::session::secret_service::SecretServiceBackend;
use crate::session::{CredentialLookup, Retention, SessionVault, StoredSession};

mod issuer_binding;
mod preview_integration;
use issuer_binding::{FixtureAccount, InferenceSession};

const SEED: [u8; 32] = [7u8; 32];
const OTHER_SEED: [u8; 32] = [9u8; 32];
const CLIENT_ID: &str = "kelp-preview-native";
const ACCOUNT_ID: &str = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
const SUBJECT: &str = "subject-123";
const SESSION_ID: &str = "session-abc";
const MODEL_ALIAS: &str = "kelp-preview-text-1";
const TEXT_POLICY_VERSION: u32 = 3;

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn test_client() -> Client {
    Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn make_auth(issuer: &SyntheticIssuer) -> SyntheticAuth {
    SyntheticAuth::new(issuer.base.clone(), CLIENT_ID, SEED).unwrap()
}

fn expect_err<T>(result: Result<T, AuthError>) -> AuthError {
    match result {
        Ok(_) => panic!("expected an auth error"),
        Err(error) => error,
    }
}

// ---------------------------------------------------------------------------
// Small HTTP peer used by the synthetic issuer and by the test browser.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TestRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl TestRequest {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    fn query(&self) -> &str {
        self.target.split_once('?').map(|(_, q)| q).unwrap_or("")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn read_request(stream: &mut TcpStream) -> Option<TestRequest> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut buf = Vec::new();
    let mut scratch = [0u8; 2048];
    let header_end = loop {
        if let Some(end) = find_header_end(&buf) {
            break end;
        }
        if buf.len() > 32 * 1024 {
            return None;
        }
        let read = stream.read(&mut scratch).ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&scratch[..read]);
    };

    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    let parsed = request.parse(&buf[..header_end + 4]).ok()?;
    if !parsed.is_complete() {
        return None;
    }
    let method = request.method?.to_string();
    let target = request.path?.to_string();
    let mut header_pairs = Vec::new();
    for header in request.headers {
        header_pairs.push((
            header.name.to_ascii_lowercase(),
            String::from_utf8(header.value.to_vec()).ok()?,
        ));
    }
    let content_length = header_pairs
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut scratch).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&scratch[..read]);
        if body.len() > 32 * 1024 {
            return None;
        }
    }
    Some(TestRequest {
        method,
        target,
        headers: header_pairs,
        body,
    })
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, String)],
    body: &[u8],
) {
    let mut output = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        output.push_str(name);
        output.push_str(": ");
        output.push_str(value);
        output.push_str("\r\n");
    }
    output.push_str("\r\n");
    let _ = stream.write_all(output.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn percent_decode(input: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                    out.push(high * 16 + low);
                    index += 3;
                } else {
                    out.push(b'%');
                    index += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn form_decode(body: &[u8]) -> HashMap<String, String> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

fn callback_port(location: &Url) -> u16 {
    location.port().expect("callback URL has a port")
}

fn host_for(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

fn send_request(
    port: u16,
    method: &str,
    target: &str,
    host: Option<&str>,
    extra_headers: &[(&str, String)],
    body: &[u8],
) -> String {
    let mut stream = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(stream) => stream,
        Err(error) => return format!("<connect-error: {error}>"),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut request = format!("{method} {target} HTTP/1.1\r\n");
    if let Some(host) = host {
        request.push_str(&format!("Host: {host}\r\n"));
    }
    request.push_str("Connection: close\r\n");
    for (name, value) in extra_headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    if !body.is_empty() {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    let mut wire = request.into_bytes();
    wire.extend_from_slice(body);
    let _ = stream.write_all(&wire);
    let _ = stream.flush();
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    String::from_utf8_lossy(&response).into_owned()
}

fn send_callback(location: &Url) -> String {
    let port = callback_port(location);
    let target = match location.query() {
        Some(query) => format!("{}?{query}", location.path()),
        None => location.path().to_string(),
    };
    send_request(port, "GET", &target, Some(&host_for(port)), &[], b"")
}

fn response_status(response: &str) -> u16 {
    response
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or(0)
}

fn response_body(response: &str) -> &str {
    response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("")
}

// ---------------------------------------------------------------------------
// Synthetic issuer and access service.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenMode {
    Good,
    Redirect,
    Malformed,
    WrongType,
    ExtraField,
    Oversized,
    AccessEqualsId,
    ShortAccess,
    BadAccess,
    WrongContentType,
    Positional,
    DuplicateField,
    ExpiryOneSecond,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccessMode {
    Status,
    Malformed,
    Redirect,
    Unauthorized,
    WrongContentType,
    ExtraField,
    Oversized,
    Positional,
    DuplicateField,
}

#[derive(Clone, PartialEq, Eq)]
struct IdTokenOptions {
    seed: [u8; 32],
    iss: Option<String>,
    aud: Option<String>,
    nonce: Option<String>,
    sub: Option<String>,
    sid: Option<String>,
    exp: Option<u64>,
    iat: Option<u64>,
    omit: Vec<&'static str>,
    alg: String,
    raw: Option<String>,
    positional_header: bool,
    positional_claims: bool,
    duplicate_header: bool,
    duplicate_claims: bool,
}

impl Default for IdTokenOptions {
    fn default() -> Self {
        Self {
            seed: SEED,
            iss: None,
            aud: None,
            nonce: None,
            sub: None,
            sid: None,
            exp: None,
            iat: None,
            omit: Vec::new(),
            alg: "EdDSA".to_string(),
            raw: None,
            positional_header: false,
            positional_claims: false,
            duplicate_header: false,
            duplicate_claims: false,
        }
    }
}

#[derive(Clone, Debug)]
struct AccessOptions {
    status: &'static str,
    include_alias: bool,
    account_id: String,
    text_policy_version: u32,
    mode: AccessMode,
}

impl Default for AccessOptions {
    fn default() -> Self {
        Self {
            status: "ready",
            include_alias: true,
            account_id: ACCOUNT_ID.to_string(),
            text_policy_version: TEXT_POLICY_VERSION,
            mode: AccessMode::Status,
        }
    }
}

struct CodeRecord {
    client_id: String,
    redirect_uri: String,
    nonce: String,
    challenge: String,
}

struct ServerState {
    issuer: String,
    client_id: String,
    codes: HashMap<String, CodeRecord>,
    next: u64,
    access_token: Option<String>,
    inference_account: Option<FixtureAccount>,
    inference_session: Option<InferenceSession>,
    id_options: IdTokenOptions,
    token_mode: TokenMode,
    access_options: AccessOptions,
    authorize_queries: Vec<HashMap<String, String>>,
    token_requests: Vec<TestRequest>,
    access_requests: Vec<TestRequest>,
    redirect_followed: bool,
}

struct SyntheticIssuer {
    base: Url,
    shared: Arc<Mutex<ServerState>>,
    shutdown: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl SyntheticIssuer {
    fn new() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let issuer = base.as_str().trim_end_matches('/').to_string();
        let shared = Arc::new(Mutex::new(ServerState {
            issuer: issuer.clone(),
            client_id: CLIENT_ID.to_string(),
            codes: HashMap::new(),
            next: 1,
            access_token: None,
            inference_account: None,
            inference_session: None,
            id_options: IdTokenOptions::default(),
            token_mode: TokenMode::Good,
            access_options: AccessOptions::default(),
            authorize_queries: Vec::new(),
            token_requests: Vec::new(),
            access_requests: Vec::new(),
            redirect_followed: false,
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shared = Arc::clone(&shared);
        let thread_shutdown = Arc::clone(&shutdown);
        let join = thread::spawn(move || serve(listener, thread_shared, thread_shutdown));
        Self {
            base,
            shared,
            shutdown,
            join: Some(join),
        }
    }

    fn set_token_mode(&self, mode: TokenMode) {
        self.shared.lock().unwrap().token_mode = mode;
    }

    fn set_id_options(&self, options: IdTokenOptions) {
        self.shared.lock().unwrap().id_options = options;
    }

    fn set_access_mode(&self, mode: AccessMode) {
        self.shared.lock().unwrap().access_options.mode = mode;
    }

    fn set_access_status(&self, status: &'static str, include_alias: bool) {
        let mut state = self.shared.lock().unwrap();
        state.access_options.status = status;
        state.access_options.include_alias = include_alias;
        state.access_options.mode = AccessMode::Status;
    }

    fn set_account_id(&self, account_id: &str) {
        self.shared.lock().unwrap().access_options.account_id = account_id.to_string();
    }

    fn authorize_queries(&self) -> Vec<HashMap<String, String>> {
        self.shared.lock().unwrap().authorize_queries.clone()
    }

    fn token_requests(&self) -> Vec<TestRequest> {
        self.shared.lock().unwrap().token_requests.clone()
    }

    fn access_requests(&self) -> Vec<TestRequest> {
        self.shared.lock().unwrap().access_requests.clone()
    }

    fn redirect_followed(&self) -> bool {
        self.shared.lock().unwrap().redirect_followed
    }
}

impl Drop for SyntheticIssuer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn serve(listener: TcpListener, shared: Arc<Mutex<ServerState>>, shutdown: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                handle_connection(&mut stream, &shared);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
}

fn handle_connection(stream: &mut TcpStream, shared: &Arc<Mutex<ServerState>>) {
    let Some(request) = read_request(stream) else {
        return;
    };
    let (method, path) = (request.method.as_str(), request.path());
    match (method, path) {
        ("GET", "/authorize") => handle_authorize(stream, shared, &request),
        ("POST", "/token") => handle_token(stream, shared, &request),
        ("GET", "/desktop/v1/access") => handle_access(stream, shared, &request),
        ("GET", "/must-not-follow") => {
            shared.lock().unwrap().redirect_followed = true;
            write_response(stream, 200, "OK", &[], b"redirect followed");
        }
        _ => write_response(stream, 404, "Not Found", &[], b"not found"),
    }
}

fn handle_authorize(
    stream: &mut TcpStream,
    shared: &Arc<Mutex<ServerState>>,
    request: &TestRequest,
) {
    let query: HashMap<String, String> = request
        .query()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (percent_decode(key), percent_decode(value)))
        .collect();
    if query.get("response_type").map(String::as_str) != Some("code")
        || query.get("client_id").map(String::as_str) != Some(CLIENT_ID)
        || !query.contains_key("redirect_uri")
        || !query.contains_key("state")
        || !query.contains_key("nonce")
        || !query.contains_key("code_challenge")
    {
        write_response(stream, 400, "Bad Request", &[], b"bad authorize request");
        return;
    }
    let mut state = shared.lock().unwrap();
    let number = state.next;
    state.next += 1;
    let code = format!("code-{number:016x}");
    state.authorize_queries.push(query.clone());
    state.codes.insert(
        code.clone(),
        CodeRecord {
            client_id: query["client_id"].clone(),
            redirect_uri: query["redirect_uri"].clone(),
            nonce: query["nonce"].clone(),
            challenge: query["code_challenge"].clone(),
        },
    );
    let location = format!(
        "{}?code={}&state={}",
        query["redirect_uri"], code, query["state"]
    );
    drop(state);
    write_response(
        stream,
        302,
        "Found",
        &[
            ("Location", location),
            ("Cache-Control", "no-store".to_string()),
        ],
        b"",
    );
}

fn handle_token(stream: &mut TcpStream, shared: &Arc<Mutex<ServerState>>, request: &TestRequest) {
    let form = form_decode(&request.body);
    let mut state = shared.lock().unwrap();
    state.token_requests.push(request.clone());

    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        drop(state);
        write_response(stream, 400, "Bad Request", &[], b"bad grant");
        return;
    }
    let Some(code) = form.get("code") else {
        drop(state);
        write_response(stream, 400, "Bad Request", &[], b"missing code");
        return;
    };
    let Some(record) = state.codes.remove(code) else {
        drop(state);
        write_response(stream, 400, "Bad Request", &[], b"unknown code");
        return;
    };
    let number = state.next;
    let token_mode = state.token_mode;
    let id_options = state.id_options.clone();
    let issuer = state.issuer.clone();
    let client_id = state.client_id.clone();
    let account = state.inference_account;
    drop(state);

    if record.client_id != form.get("client_id").map(String::as_str).unwrap_or("")
        || record.redirect_uri != form.get("redirect_uri").map(String::as_str).unwrap_or("")
    {
        write_response(stream, 400, "Bad Request", &[], b"binding mismatch");
        return;
    }
    let verifier = form.get("code_verifier").map(String::as_str).unwrap_or("");
    let challenge = b64(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
    if challenge != record.challenge {
        write_response(stream, 400, "Bad Request", &[], b"pkce mismatch");
        return;
    }

    let id_token = build_id_token(&id_options, &issuer, &client_id, account, &record);
    let expires_in = if token_mode == TokenMode::ExpiryOneSecond {
        1
    } else {
        300
    };
    // Fault-injection responses must not provision or replace a live binding.
    let mut inference_session = None;
    if let Some(account) = account.filter(|_| {
        matches!(token_mode, TokenMode::Good | TokenMode::ExpiryOneSecond)
            && id_options == IdTokenOptions::default()
    }) {
        match InferenceSession::issue(&issuer, account, Duration::from_secs(expires_in)) {
            Ok(session) => inference_session = Some(session),
            Err(_) => {
                write_response(
                    stream,
                    500,
                    "Internal Server Error",
                    &[],
                    b"issuance failed",
                );
                return;
            }
        }
    }
    let access_token = if let Some(session) = &inference_session {
        session.access_token().to_owned()
    } else if token_mode == TokenMode::AccessEqualsId {
        id_token.clone()
    } else if token_mode == TokenMode::ShortAccess {
        "short".to_string()
    } else if token_mode == TokenMode::BadAccess {
        "access token with spaces".to_string()
    } else {
        format!("access-token-{number:016x}")
    };
    let refresh_token = format!("refresh-token-{number:016x}");
    {
        let mut state = shared.lock().unwrap();
        state.next += 1;
        if let Some(session) = inference_session {
            // Publish the single current inference session and bearer together.
            state.access_token = Some(access_token.clone());
            state.inference_session = Some(session);
        } else if account.is_none() {
            // Keep legacy token-mode behavior for issuers without inference.
            state.access_token = Some(access_token.clone());
        }
    }

    let body = match token_mode {
        TokenMode::Malformed => {
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json".to_string())],
                b"{\"access_token\":",
            );
            return;
        }
        TokenMode::Oversized => {
            let body = format!("{{\"padding\":\"{}\"}}", "a".repeat(9000));
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json".to_string())],
                body.as_bytes(),
            );
            return;
        }
        TokenMode::Redirect => {
            write_response(
                stream,
                302,
                "Found",
                &[(
                    LOCATION.as_str(),
                    format!("{issuer}/must-not-follow"),
                )],
                b"",
            );
            return;
        }
        TokenMode::Positional => {
            let token_type = "Bearer";
            serde_json::to_vec(&json!([
                access_token,
                token_type,
                expires_in,
                refresh_token,
                id_token
            ]))
            .unwrap()
        }
        TokenMode::DuplicateField => format!(
            "{{\"access_token\":\"{access_token}\",\"token_type\":\"Bearer\",\"expires_in\":{expires_in},\"access_token\":\"{access_token}\",\"refresh_token\":\"{refresh_token}\",\"id_token\":\"{id_token}\"}}"
        )
        .into_bytes(),
        _ => {
            let mut object = Map::new();
            object.insert("access_token".to_string(), Value::String(access_token));
            object.insert(
                "token_type".to_string(),
                Value::String(
                    if token_mode == TokenMode::WrongType {
                        "bearer"
                    } else {
                        "Bearer"
                    }
                    .to_string(),
                ),
            );
            object.insert("expires_in".to_string(), json!(expires_in));
            object.insert("refresh_token".to_string(), Value::String(refresh_token));
            object.insert("id_token".to_string(), Value::String(id_token));
            if token_mode == TokenMode::ExtraField {
                object.insert("scope".to_string(), json!("openid"));
            }
            serde_json::to_vec(&Value::Object(object)).unwrap()
        }
    };
    let content_type = if token_mode == TokenMode::WrongContentType {
        "text/plain"
    } else {
        "application/json"
    };
    write_response(
        stream,
        200,
        "OK",
        &[("Content-Type", content_type.to_string())],
        &body,
    );
}

fn handle_access(stream: &mut TcpStream, shared: &Arc<Mutex<ServerState>>, request: &TestRequest) {
    let mut state = shared.lock().unwrap();
    state.access_requests.push(request.clone());
    let expected = state
        .access_token
        .as_ref()
        .map(|token| format!("Bearer {token}"));
    let options = state.access_options.clone();
    let issuer = state.issuer.clone();
    drop(state);
    if !request.query().is_empty() {
        write_response(stream, 400, "Bad Request", &[], b"query not allowed");
        return;
    }
    if expected.is_none() || expected.as_deref() != request.header("authorization") {
        write_response(stream, 401, "Unauthorized", &[], b"invalid token");
        return;
    }
    match options.mode {
        AccessMode::Malformed => {
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json".to_string())],
                b"not json",
            );
        }
        AccessMode::WrongContentType => {
            let body = access_body(&options);
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "text/plain".to_string())],
                &body,
            );
        }
        AccessMode::Redirect => {
            write_response(
                stream,
                302,
                "Found",
                &[(LOCATION.as_str(), format!("{issuer}/must-not-follow"))],
                b"",
            );
        }
        AccessMode::Unauthorized => {
            write_response(stream, 401, "Unauthorized", &[], b"invalid token");
        }
        AccessMode::Oversized => {
            let body = format!("{{\"padding\":\"{}\"}}", "a".repeat(9000));
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json".to_string())],
                body.as_bytes(),
            );
        }
        AccessMode::Positional => {
            let body = serde_json::to_vec(&json!([
                options.account_id.clone(),
                options.status,
                options.text_policy_version,
                MODEL_ALIAS
            ]))
            .unwrap();
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json".to_string())],
                &body,
            );
        }
        AccessMode::DuplicateField => {
            let body = format!(
                "{{\"account_id\":\"{}\",\"status\":\"preview_not_enabled\",\"status\":\"ready\",\"text_policy_version\":{},\"model_alias\":\"{}\"}}",
                options.account_id, options.text_policy_version, MODEL_ALIAS
            )
            .into_bytes();
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json".to_string())],
                &body,
            );
        }
        AccessMode::Status | AccessMode::ExtraField => {
            let mut body = String::from_utf8(access_body(&options)).unwrap();
            if options.mode == AccessMode::ExtraField {
                body = body.replace('}', ",\"tenant_id\":\"other\"}");
            }
            write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json".to_string())],
                body.as_bytes(),
            );
        }
    }
}

fn access_body(options: &AccessOptions) -> Vec<u8> {
    let mut object = Map::new();
    object.insert(
        "account_id".to_string(),
        Value::String(options.account_id.clone()),
    );
    object.insert(
        "status".to_string(),
        Value::String(options.status.to_string()),
    );
    object.insert(
        "text_policy_version".to_string(),
        json!(options.text_policy_version),
    );
    if options.include_alias {
        object.insert(
            "model_alias".to_string(),
            Value::String(MODEL_ALIAS.to_string()),
        );
    }
    serde_json::to_vec(&Value::Object(object)).unwrap()
}

fn build_id_token(
    options: &IdTokenOptions,
    issuer: &str,
    client_id: &str,
    account: Option<FixtureAccount>,
    record: &CodeRecord,
) -> String {
    if let Some(raw) = &options.raw {
        return raw.clone();
    }
    let now = unix_now();
    let iss = options.iss.as_deref().unwrap_or(issuer);
    let aud = options.aud.as_deref().unwrap_or(client_id);
    let sub = options
        .sub
        .as_deref()
        .unwrap_or_else(|| account.map_or(SUBJECT, FixtureAccount::subject));
    let sid = options
        .sid
        .as_deref()
        .unwrap_or_else(|| account.map_or(SESSION_ID, FixtureAccount::session_id));
    let nonce = options
        .nonce
        .clone()
        .unwrap_or_else(|| record.nonce.clone());
    let iat = options.iat.unwrap_or(now);
    let exp = options.exp.unwrap_or(now + 300);
    let header = if options.positional_header {
        json!([options.alg.clone(), "JWT"])
    } else {
        json!({ "alg": options.alg, "typ": "JWT" })
    };
    let header_bytes = if options.duplicate_header {
        br#"{"alg":"HS256","alg":"EdDSA","typ":"JWT"}"#.to_vec()
    } else {
        serde_json::to_vec(&header).unwrap()
    };
    let claims_bytes = if options.duplicate_claims {
        format!(
            "{{\"iss\":\"{iss}\",\"aud\":\"{aud}\",\"sub\":\"other-subject\",\"sub\":\"{sub}\",\"sid\":\"{sid}\",\"nonce\":\"{nonce}\",\"exp\":{exp},\"iat\":{iat}}}"
        )
        .into_bytes()
    } else if options.positional_claims {
        serde_json::to_vec(&json!([iss, aud, sub, sid, nonce, exp, iat])).unwrap()
    } else {
        let mut claims = Map::new();
        if !options.omit.contains(&"iss") {
            claims.insert("iss".to_string(), Value::String(iss.to_owned()));
        }
        if !options.omit.contains(&"aud") {
            claims.insert("aud".to_string(), Value::String(aud.to_owned()));
        }
        if !options.omit.contains(&"sub") {
            claims.insert("sub".to_string(), Value::String(sub.to_owned()));
        }
        if !options.omit.contains(&"sid") {
            claims.insert("sid".to_string(), Value::String(sid.to_owned()));
        }
        if !options.omit.contains(&"nonce") {
            claims.insert("nonce".to_string(), Value::String(nonce));
        }
        if !options.omit.contains(&"iat") {
            claims.insert("iat".to_string(), json!(iat));
        }
        if !options.omit.contains(&"exp") {
            claims.insert("exp".to_string(), json!(exp));
        }
        serde_json::to_vec(&Value::Object(claims)).unwrap()
    };
    let header_part = b64(&header_bytes);
    let payload_part = b64(&claims_bytes);
    let signing_input = format!("{header_part}.{payload_part}");
    let keypair = Ed25519KeyPair::from_seed_unchecked(&options.seed).unwrap();
    let signature = keypair.sign(signing_input.as_bytes());
    format!("{signing_input}.{}", b64(signature.as_ref()))
}

// ---------------------------------------------------------------------------
// Flow helpers.
// ---------------------------------------------------------------------------

struct AuthorizeOutcome {
    location: Url,
    code: String,
    state: String,
    redirect_uri: String,
}

fn authorize(attempt: &BrowserAttempt) -> AuthorizeOutcome {
    let response = test_client()
        .get(attempt.authorization_url().clone())
        .send()
        .unwrap();
    assert_eq!(response.status().as_u16(), 302);
    let location = Url::parse(
        response
            .headers()
            .get(LOCATION)
            .expect("redirect location")
            .to_str()
            .unwrap(),
    )
    .unwrap();
    let pairs: HashMap<String, String> = location.query_pairs().into_owned().collect();
    let auth_pairs: HashMap<String, String> = attempt
        .authorization_url()
        .query_pairs()
        .into_owned()
        .collect();
    AuthorizeOutcome {
        code: pairs["code"].clone(),
        state: pairs["state"].clone(),
        redirect_uri: auth_pairs["redirect_uri"].clone(),
        location,
    }
}

fn begin_flow(issuer: &SyntheticIssuer) -> (SyntheticAuth, BrowserAttempt, AuthorizeOutcome) {
    let auth = make_auth(issuer);
    let attempt = auth.begin().unwrap();
    let outcome = authorize(&attempt);
    (auth, attempt, outcome)
}

fn run_with_browser<T, F>(
    auth: &SyntheticAuth,
    attempt: BrowserAttempt,
    browser: F,
) -> (Result<TokenBundle, AuthError>, T)
where
    T: Send,
    F: FnOnce() -> T + Send,
{
    thread::scope(|scope| {
        let handle = scope.spawn(browser);
        let result = attempt.finish(
            auth,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        let output = handle.join().unwrap();
        (result, output)
    })
}

fn signed_in(issuer: &SyntheticIssuer) -> (SyntheticAuth, TokenBundle) {
    let (auth, attempt, outcome) = begin_flow(issuer);
    let location = outcome.location.clone();
    let (result, _) = run_with_browser(&auth, attempt, move || send_callback(&location));
    (auth, result.unwrap())
}

fn token_mode_result(mode: TokenMode) -> (AuthError, String) {
    let issuer = SyntheticIssuer::new();
    issuer.set_token_mode(mode);
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let location = outcome.location.clone();
    let (result, page) = run_with_browser(&auth, attempt, move || send_callback(&location));
    (expect_err(result), page)
}

fn id_options_result(options: IdTokenOptions) -> AuthError {
    let issuer = SyntheticIssuer::new();
    issuer.set_id_options(options);
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let location = outcome.location.clone();
    let (result, _) = run_with_browser(&auth, attempt, move || send_callback(&location));
    expect_err(result)
}

// ---------------------------------------------------------------------------
// Constructor and attempt contract.
// ---------------------------------------------------------------------------

#[test]
fn issuer_must_be_exact_explicit_loopback_http_origin() {
    for good in ["http://127.0.0.1:43210", "http://127.0.0.1:43210/"] {
        let url = Url::parse(good).unwrap();
        assert!(
            SyntheticAuth::new(url, CLIENT_ID, SEED).is_ok(),
            "{good} should be accepted"
        );
    }
    for bad in [
        "http://127.0.0.1",
        "http://127.0.0.1:0",
        "https://127.0.0.1:43210",
        "http://localhost:43210",
        "http://[::1]:43210",
        "http://127.0.0.1:43210/path",
        "http://127.0.0.1:43210//",
        "http://127.0.0.1:43210?query=1",
        "http://127.0.0.1:43210#fragment",
        "http://user@127.0.0.1:43210",
    ] {
        let url = Url::parse(bad).unwrap();
        assert_eq!(
            expect_err(SyntheticAuth::new(url, CLIENT_ID, SEED)),
            AuthError::InvalidIssuer,
            "{bad} should be rejected"
        );
    }
}

#[test]
fn client_id_must_be_bounded_visible_ascii() {
    let url = Url::parse("http://127.0.0.1:43210").unwrap();
    for bad in ["", "with space", "line\nbreak", "é"] {
        assert_eq!(
            expect_err(SyntheticAuth::new(url.clone(), bad, SEED)),
            AuthError::InvalidClientId
        );
    }
    assert!(SyntheticAuth::new(url, &"a".repeat(129), SEED).is_err());
    assert!(SyntheticAuth::new(
        Url::parse("http://127.0.0.1:43210").unwrap(),
        &"a".repeat(128),
        SEED
    )
    .is_ok());
}

#[test]
fn begin_builds_exact_loopback_authorize_request() {
    let issuer = SyntheticIssuer::new();
    let auth = make_auth(&issuer);
    let attempt = auth.begin().unwrap();
    let url = attempt.authorization_url();
    assert_eq!(url.scheme(), "http");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert_eq!(url.port(), issuer.base.port());
    assert_eq!(url.path(), "/authorize");
    assert!(url.fragment().is_none());
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    assert_eq!(pairs.len(), 8);
    let map: HashMap<String, String> = pairs.into_iter().collect();
    assert_eq!(map["response_type"], "code");
    assert_eq!(map["client_id"], CLIENT_ID);
    assert_eq!(map["scope"], "openid");
    assert_eq!(map["code_challenge_method"], "S256");
    for key in ["state", "nonce", "code_challenge"] {
        assert_eq!(
            map[key].len(),
            43,
            "{key} must be 32 random bytes as base64url"
        );
        assert!(map[key]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'));
    }
    assert!(!map.contains_key("code_verifier"));

    let redirect = Url::parse(&map["redirect_uri"]).unwrap();
    assert_eq!(redirect.scheme(), "http");
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    assert_ne!(redirect.port(), Some(0));
    assert_eq!(redirect.path(), "/oauth/callback");
    assert!(redirect.query().is_none());
}

#[test]
fn callback_listener_disables_reuseaddr_and_stays_private() {
    let listener = bind_loopback_listener().expect("bound loopback listener");
    let address = listener.local_addr().expect("local address");
    assert!(address.ip().is_loopback());
    assert_ne!(address.port(), 0);

    let fd = listener.as_raw_fd();
    let mut reuse: libc::c_int = -1;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: fd is a live listener and the option buffer is a valid c_int.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            &mut reuse as *mut _ as *mut libc::c_void,
            &mut length,
        )
    };
    assert_eq!(result, 0);
    assert_eq!(reuse, 0, "SO_REUSEADDR must remain disabled");

    // SAFETY: fcntl only reads descriptor/status flags for a live fd.
    let descriptor_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert_ne!(descriptor_flags, -1);
    assert_ne!(descriptor_flags & libc::FD_CLOEXEC, 0);
    // SAFETY: fcntl only reads descriptor/status flags for a live fd.
    let status_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert_ne!(status_flags, -1);
    assert_ne!(status_flags & libc::O_NONBLOCK, 0);
}

#[test]
fn only_one_attempt_is_active_at_a_time() {
    let issuer = SyntheticIssuer::new();
    let auth = make_auth(&issuer);
    let first = auth.begin().unwrap();
    assert_eq!(expect_err(auth.begin()), AuthError::AttemptInProgress);
    drop(first);
    assert!(auth.begin().is_ok());
}

#[test]
fn finish_rejects_attempt_from_another_auth() {
    let issuer = SyntheticIssuer::new();
    let auth = make_auth(&issuer);
    let other = make_auth(&issuer);
    let attempt = auth.begin().unwrap();
    assert_eq!(
        expect_err(attempt.finish(
            &other,
            Instant::now() + Duration::from_secs(1),
            &AtomicBool::new(false)
        )),
        AuthError::AuthMismatch
    );
}

#[test]
fn cancel_before_callback_is_immediate() {
    let issuer = SyntheticIssuer::new();
    let auth = make_auth(&issuer);
    let attempt = auth.begin().unwrap();
    let cancelled = AtomicBool::new(true);
    let start = Instant::now();
    assert_eq!(
        expect_err(attempt.finish(&auth, Instant::now() + Duration::from_secs(5), &cancelled)),
        AuthError::Cancelled
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn deadline_without_callback_is_bounded() {
    let issuer = SyntheticIssuer::new();
    let auth = make_auth(&issuer);
    let attempt = auth.begin().unwrap();
    let start = Instant::now();
    assert_eq!(
        expect_err(attempt.finish(
            &auth,
            Instant::now() + Duration::from_millis(60),
            &AtomicBool::new(false)
        )),
        AuthError::DeadlineExceeded
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(
        auth.begin().is_ok(),
        "a failed finish must release the attempt slot"
    );
}

fn redirect_port(attempt: &BrowserAttempt) -> u16 {
    let pairs: HashMap<String, String> = attempt
        .authorization_url()
        .query_pairs()
        .into_owned()
        .collect();
    Url::parse(&pairs["redirect_uri"]).unwrap().port().unwrap()
}

#[test]
fn overall_deadline_covers_an_idle_callback_connection() {
    let issuer = SyntheticIssuer::new();
    let auth = make_auth(&issuer);
    let attempt = auth.begin().unwrap();
    let port = redirect_port(&attempt);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let client = thread::spawn(move || {
        let _stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        ready_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(300));
    });
    ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let start = Instant::now();
    assert_eq!(
        expect_err(attempt.finish(
            &auth,
            Instant::now() + Duration::from_millis(80),
            &AtomicBool::new(false)
        )),
        AuthError::DeadlineExceeded
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    client.join().unwrap();
}

// ---------------------------------------------------------------------------
// Real TCP happy paths.
// ---------------------------------------------------------------------------

#[test]
fn browser_round_trip_returns_ready_access() {
    let issuer = SyntheticIssuer::new();
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let location = outcome.location.clone();
    let (result, page) = run_with_browser(&auth, attempt, move || send_callback(&location));
    let tokens = result.unwrap();
    assert_eq!(tokens.subject(), SUBJECT);
    assert_eq!(tokens.session_id(), SESSION_ID);
    assert!(tokens.refresh_token().starts_with("refresh-token-"));

    assert_eq!(response_status(&page), 200);
    let lower = page.to_ascii_lowercase();
    assert!(lower.contains("cache-control: no-store"));
    assert!(lower.contains("referrer-policy: no-referrer"));
    assert!(lower.contains("content-type: text/html"));
    let body = response_body(&page);
    assert!(body.contains("Sign-in complete. You can return to Kelp."));
    assert!(!body.contains(&outcome.code));
    assert!(!body.contains(&outcome.state));
    assert!(!lower.contains("<script"));
    assert!(!body.contains("href="));

    let queries = issuer.authorize_queries();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0]["client_id"], CLIENT_ID);
    assert_eq!(queries[0]["redirect_uri"], outcome.redirect_uri);
    assert_eq!(queries[0]["state"], outcome.state);
    assert_eq!(queries[0]["code_challenge_method"], "S256");

    let token_requests = issuer.token_requests();
    assert_eq!(token_requests.len(), 1);
    let form = form_decode(&token_requests[0].body);
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], outcome.code);
    assert_eq!(form["client_id"], CLIENT_ID);
    assert_eq!(form["redirect_uri"], outcome.redirect_uri);
    assert_eq!(form["code_verifier"].len(), 43);
    assert!(token_requests[0].header("authorization").is_none());
    assert!(token_requests[0]
        .header("content-type")
        .unwrap_or("")
        .starts_with("application/x-www-form-urlencoded"));

    let access = auth.access(&tokens).unwrap();
    match access {
        PreviewAccess::Ready {
            account_id,
            text_policy_version,
            model_alias,
        } => {
            assert_eq!(account_id.as_str(), ACCOUNT_ID);
            assert_eq!(text_policy_version, TEXT_POLICY_VERSION);
            assert_eq!(model_alias, MODEL_ALIAS);
        }
        other => panic!("expected ready access, got {other:?}"),
    }

    let access_requests = issuer.access_requests();
    assert_eq!(access_requests.len(), 1);
    assert_eq!(access_requests[0].method, "GET");
    assert_eq!(access_requests[0].target, "/desktop/v1/access");
    assert_eq!(
        access_requests[0]
            .headers
            .iter()
            .filter(|(name, _)| name == "authorization")
            .count(),
        1
    );
    assert!(access_requests[0].header("cookie").is_none());
    assert!(access_requests[0]
        .header("authorization")
        .unwrap()
        .starts_with("Bearer "));
    assert!(!issuer.redirect_followed());
}

#[test]
fn bearer_header_is_marked_sensitive_and_does_not_debug_leak() {
    let token = "access-token-0123456789abcdef";
    let header = bearer_header(token).expect("valid bearer header");
    assert!(header.is_sensitive());
    assert!(header
        .to_str()
        .expect("visible header")
        .starts_with("Bearer "));
    let debug = format!("{header:?}");
    assert_eq!(debug, "Sensitive");
    assert!(!debug.contains(token));
}

#[test]
fn access_refuses_foreign_token_bundle_before_io() {
    let issuer = SyntheticIssuer::new();
    let (auth, tokens) = signed_in(&issuer);
    let other = make_auth(&issuer);
    let before = issuer.access_requests().len();
    assert_eq!(before, 0);

    assert_eq!(expect_err(other.access(&tokens)), AuthError::AuthMismatch);
    assert_eq!(
        issuer.access_requests().len(),
        before,
        "a same-origin foreign bundle must be refused before any access I/O"
    );

    let foreign_issuer = SyntheticIssuer::new();
    let foreign = make_auth(&foreign_issuer);
    assert_eq!(expect_err(foreign.access(&tokens)), AuthError::AuthMismatch);
    assert_eq!(
        foreign_issuer.access_requests().len(),
        0,
        "a different issuer must receive no access request"
    );

    // A clone of SyntheticAuth shares the originating binding, so the
    // original (non-cloneable) TokenBundle remains usable.
    let auth_clone = auth.clone();
    assert!(matches!(
        auth_clone.access(&tokens).unwrap(),
        PreviewAccess::Ready { .. }
    ));
    assert_eq!(issuer.access_requests().len(), before + 1);
}

#[test]
fn access_refuses_expired_bundle_before_io() {
    let issuer = SyntheticIssuer::new();
    issuer.set_token_mode(TokenMode::ExpiryOneSecond);
    let (auth, tokens) = signed_in(&issuer);
    thread::sleep(Duration::from_millis(1_100));
    let before = issuer.access_requests().len();

    assert_eq!(
        expect_err(auth.access(&tokens)),
        AuthError::AccessTokenExpired
    );
    assert_eq!(
        issuer.access_requests().len(),
        before,
        "an expired bundle must be refused before any access I/O"
    );
}

#[test]
fn ungranted_account_reports_preview_not_enabled() {
    let issuer = SyntheticIssuer::new();
    issuer.set_access_status("preview_not_enabled", false);
    let (auth, tokens) = signed_in(&issuer);
    match auth.access(&tokens).unwrap() {
        PreviewAccess::PreviewNotEnabled {
            account_id,
            text_policy_version,
        } => {
            assert_eq!(account_id.as_str(), ACCOUNT_ID);
            assert_eq!(text_policy_version, TEXT_POLICY_VERSION);
        }
        other => panic!("expected preview_not_enabled, got {other:?}"),
    }
}

#[test]
fn access_covers_all_frozen_statuses() {
    let issuer = SyntheticIssuer::new();
    let (auth, tokens) = signed_in(&issuer);

    match auth.access(&tokens).unwrap() {
        PreviewAccess::Ready { .. } => {}
        other => panic!("expected ready, got {other:?}"),
    }

    for (status, check) in [
        (
            "preview_not_enabled",
            (|access: PreviewAccess| matches!(access, PreviewAccess::PreviewNotEnabled { .. }))
                as fn(PreviewAccess) -> bool,
        ),
        (
            "preview_expired",
            (|access: PreviewAccess| matches!(access, PreviewAccess::PreviewExpired { .. }))
                as fn(PreviewAccess) -> bool,
        ),
        (
            "consent_required",
            (|access: PreviewAccess| matches!(access, PreviewAccess::ConsentRequired { .. }))
                as fn(PreviewAccess) -> bool,
        ),
        (
            "service_paused",
            (|access: PreviewAccess| matches!(access, PreviewAccess::ServicePaused { .. }))
                as fn(PreviewAccess) -> bool,
        ),
    ] {
        issuer.set_access_status(status, false);
        let access = auth.access(&tokens).unwrap();
        assert!(check(access), "{status} mapped incorrectly");
    }
}

// ---------------------------------------------------------------------------
// Callback rejection: stray traffic must not consume the valid attempt.
// ---------------------------------------------------------------------------

#[test]
fn wrong_state_is_rejected_then_correct_state_succeeds() {
    let issuer = SyntheticIssuer::new();
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let port = callback_port(&outcome.location);
    let host = host_for(port);
    let bad_target = format!("/oauth/callback?code={}&state=wrong-state", outcome.code);
    let location = outcome.location.clone();
    let (result, (bad, good)) = thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let bad = send_request(port, "GET", &bad_target, Some(&host), &[], b"");
            let good = send_callback(&location);
            (bad, good)
        });
        let result = attempt.finish(
            &auth,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        (result, handle.join().unwrap())
    });
    assert_eq!(response_status(&bad), 400);
    assert!(!response_body(&bad).contains("wrong-state"));
    assert_eq!(response_status(&good), 200);
    assert!(result.is_ok());
    assert_eq!(issuer.authorize_queries().len(), 1);
    assert_eq!(issuer.token_requests().len(), 1);
}

#[test]
fn duplicate_callback_parameters_do_not_consume_the_attempt() {
    let issuer = SyntheticIssuer::new();
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let port = callback_port(&outcome.location);
    let host = host_for(port);
    let bad_target = format!(
        "/oauth/callback?code={code}&code={code}&state={state}",
        code = outcome.code,
        state = outcome.state
    );
    let location = outcome.location.clone();
    let (result, (bad, good)) = thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let bad = send_request(port, "GET", &bad_target, Some(&host), &[], b"");
            let good = send_callback(&location);
            (bad, good)
        });
        let result = attempt.finish(
            &auth,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        (result, handle.join().unwrap())
    });
    assert_eq!(response_status(&bad), 400);
    assert_eq!(response_status(&good), 200);
    assert!(result.is_ok());
}

#[test]
fn wrong_or_missing_host_does_not_consume_the_attempt() {
    let issuer = SyntheticIssuer::new();
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let port = callback_port(&outcome.location);
    let target = match outcome.location.query() {
        Some(query) => format!("{}?{query}", outcome.location.path()),
        None => outcome.location.path().to_string(),
    };
    let target_for_bad_host = target.clone();
    let target_for_missing_host = target.clone();
    let location = outcome.location.clone();
    let (result, (bad_host, missing_host, good)) = thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let bad_host = send_request(
                port,
                "GET",
                &target_for_bad_host,
                Some("evil.example:1234"),
                &[],
                b"",
            );
            let missing_host = send_request(port, "GET", &target_for_missing_host, None, &[], b"");
            let good = send_callback(&location);
            (bad_host, missing_host, good)
        });
        let result = attempt.finish(
            &auth,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        (result, handle.join().unwrap())
    });
    assert_eq!(response_status(&bad_host), 400);
    assert_eq!(response_status(&missing_host), 400);
    assert_eq!(response_status(&good), 200);
    assert!(result.is_ok());
}

#[test]
fn wrong_path_and_method_do_not_consume_the_attempt() {
    let issuer = SyntheticIssuer::new();
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let port = callback_port(&outcome.location);
    let host = host_for(port);
    let target = match outcome.location.query() {
        Some(query) => format!("{}?{query}", outcome.location.path()),
        None => outcome.location.path().to_string(),
    };
    let post_target = target.clone();
    let location = outcome.location.clone();
    let (result, (favicon, post, good)) = thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let favicon = send_request(port, "GET", "/favicon.ico", Some(&host), &[], b"");
            let post = send_request(port, "POST", &post_target, Some(&host), &[], b"");
            let good = send_callback(&location);
            (favicon, post, good)
        });
        let result = attempt.finish(
            &auth,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        (result, handle.join().unwrap())
    });
    assert_eq!(response_status(&favicon), 404);
    assert_eq!(response_status(&post), 405);
    assert_eq!(response_status(&good), 200);
    assert!(result.is_ok());
}

#[test]
fn callback_body_is_rejected_without_consuming_the_attempt() {
    let issuer = SyntheticIssuer::new();
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let port = callback_port(&outcome.location);
    let host = host_for(port);
    let target = match outcome.location.query() {
        Some(query) => format!("{}?{query}", outcome.location.path()),
        None => outcome.location.path().to_string(),
    };
    let body_target = target.clone();
    let location = outcome.location.clone();
    let (result, (bad, good)) = thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let bad = send_request(port, "GET", &body_target, Some(&host), &[], b"evil");
            let good = send_callback(&location);
            (bad, good)
        });
        let result = attempt.finish(
            &auth,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        (result, handle.join().unwrap())
    });
    assert_eq!(response_status(&bad), 400);
    assert_eq!(response_status(&good), 200);
    assert!(result.is_ok());
}

#[test]
fn oversized_callback_header_is_rejected_without_consuming_the_attempt() {
    let issuer = SyntheticIssuer::new();
    let (auth, attempt, outcome) = begin_flow(&issuer);
    let port = callback_port(&outcome.location);
    let host = host_for(port);
    let target = match outcome.location.query() {
        Some(query) => format!("{}?{query}", outcome.location.path()),
        None => outcome.location.path().to_string(),
    };
    let huge = "a".repeat(9000);
    let huge_target = target.clone();
    let location = outcome.location.clone();
    let (result, (bad, good)) = thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let bad = send_request(
                port,
                "GET",
                &huge_target,
                Some(&host),
                &[("X-Fill", huge)],
                b"",
            );
            let good = send_callback(&location);
            (bad, good)
        });
        let result = attempt.finish(
            &auth,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        (result, handle.join().unwrap())
    });
    assert_eq!(response_status(&bad), 431);
    assert_eq!(response_status(&good), 200);
    assert!(result.is_ok());
}

// ---------------------------------------------------------------------------
// Strict token response and ID token verification.
// ---------------------------------------------------------------------------

#[test]
fn strict_token_response_rejections() {
    for (mode, expected) in [
        (TokenMode::Redirect, AuthError::TokenStatus(302)),
        (TokenMode::Malformed, AuthError::TokenResponseMalformed),
        (TokenMode::WrongType, AuthError::TokenResponseMalformed),
        (TokenMode::ExtraField, AuthError::TokenResponseMalformed),
        (TokenMode::Oversized, AuthError::TokenResponseOversized),
        (TokenMode::AccessEqualsId, AuthError::AccessTokenIsIdToken),
        (TokenMode::ShortAccess, AuthError::TokenResponseMalformed),
        (TokenMode::BadAccess, AuthError::TokenResponseMalformed),
        (
            TokenMode::WrongContentType,
            AuthError::TokenResponseMalformed,
        ),
        (TokenMode::Positional, AuthError::TokenResponseMalformed),
        (TokenMode::DuplicateField, AuthError::TokenResponseMalformed),
    ] {
        let (error, page) = token_mode_result(mode);
        assert_eq!(error, expected, "unexpected error for {mode:?}");
        assert_eq!(
            response_status(&page),
            400,
            "browser must see a fixed failure page for {mode:?}"
        );
        assert!(!response_body(&page).contains("access-token"));
    }
}

#[test]
fn duplicate_known_fields_are_rejected_in_all_four_json_objects() {
    let (token_error, _) = token_mode_result(TokenMode::DuplicateField);
    assert_eq!(token_error, AuthError::TokenResponseMalformed);

    let header_error = id_options_result(IdTokenOptions {
        duplicate_header: true,
        ..IdTokenOptions::default()
    });
    assert_eq!(header_error, AuthError::IdTokenMalformed);

    let claims_error = id_options_result(IdTokenOptions {
        duplicate_claims: true,
        ..IdTokenOptions::default()
    });
    assert_eq!(claims_error, AuthError::IdTokenClaims);

    let issuer = SyntheticIssuer::new();
    let (auth, tokens) = signed_in(&issuer);
    issuer.set_access_mode(AccessMode::DuplicateField);
    assert_eq!(
        expect_err(auth.access(&tokens)),
        AuthError::AccessResponseMalformed
    );
}

#[test]
fn id_token_verification_rejections() {
    let now = unix_now();
    let wrong_signature = IdTokenOptions {
        seed: OTHER_SEED,
        ..IdTokenOptions::default()
    };
    let wrong_issuer = IdTokenOptions {
        iss: Some("http://127.0.0.1:9".to_string()),
        ..IdTokenOptions::default()
    };
    let wrong_audience = IdTokenOptions {
        aud: Some("another-client".to_string()),
        ..IdTokenOptions::default()
    };
    let wrong_nonce = IdTokenOptions {
        nonce: Some("not-the-attempt-nonce".to_string()),
        ..IdTokenOptions::default()
    };
    let expired = IdTokenOptions {
        iat: Some(now.saturating_sub(600)),
        exp: Some(now.saturating_sub(5)),
        ..IdTokenOptions::default()
    };
    let missing_sid = IdTokenOptions {
        omit: vec!["sid"],
        ..IdTokenOptions::default()
    };
    let missing_sub = IdTokenOptions {
        omit: vec!["sub"],
        ..IdTokenOptions::default()
    };
    let malformed = IdTokenOptions {
        raw: Some("not.a.jwt".to_string()),
        ..IdTokenOptions::default()
    };
    let wrong_alg = IdTokenOptions {
        alg: "HS256".to_string(),
        ..IdTokenOptions::default()
    };
    let positional_header = IdTokenOptions {
        positional_header: true,
        ..IdTokenOptions::default()
    };
    let positional_claims = IdTokenOptions {
        positional_claims: true,
        ..IdTokenOptions::default()
    };
    let duplicate_header = IdTokenOptions {
        duplicate_header: true,
        ..IdTokenOptions::default()
    };
    let duplicate_claims = IdTokenOptions {
        duplicate_claims: true,
        ..IdTokenOptions::default()
    };

    for (name, options, expected) in [
        ("signature", wrong_signature, AuthError::IdTokenSignature),
        ("issuer", wrong_issuer, AuthError::IdTokenClaims),
        ("audience", wrong_audience, AuthError::IdTokenClaims),
        ("nonce", wrong_nonce, AuthError::IdTokenClaims),
        ("expiry", expired, AuthError::IdTokenClaims),
        ("missing sid", missing_sid, AuthError::IdTokenClaims),
        ("missing sub", missing_sub, AuthError::IdTokenClaims),
        ("malformed", malformed, AuthError::IdTokenMalformed),
        ("algorithm", wrong_alg, AuthError::IdTokenMalformed),
        (
            "positional header",
            positional_header,
            AuthError::IdTokenMalformed,
        ),
        (
            "positional claims",
            positional_claims,
            AuthError::IdTokenClaims,
        ),
        (
            "duplicate header",
            duplicate_header,
            AuthError::IdTokenMalformed,
        ),
        (
            "duplicate claims",
            duplicate_claims,
            AuthError::IdTokenClaims,
        ),
    ] {
        assert_eq!(id_options_result(options), expected, "{name} case");
    }
}

// ---------------------------------------------------------------------------
// Strict access response.
// ---------------------------------------------------------------------------

#[test]
fn access_rejects_http_and_body_problems() {
    let issuer = SyntheticIssuer::new();
    let (auth, tokens) = signed_in(&issuer);
    for (mode, expected) in [
        (AccessMode::Redirect, AuthError::AccessStatus(302)),
        (AccessMode::Unauthorized, AuthError::AccessStatus(401)),
        (AccessMode::Malformed, AuthError::AccessResponseMalformed),
        (
            AccessMode::WrongContentType,
            AuthError::AccessResponseMalformed,
        ),
        (AccessMode::ExtraField, AuthError::AccessResponseMalformed),
        (AccessMode::Oversized, AuthError::AccessResponseOversized),
        (AccessMode::Positional, AuthError::AccessResponseMalformed),
        (
            AccessMode::DuplicateField,
            AuthError::AccessResponseMalformed,
        ),
    ] {
        issuer.set_access_mode(mode);
        assert_eq!(expect_err(auth.access(&tokens)), expected, "{mode:?}");
    }
    assert!(!issuer.redirect_followed());
}

#[test]
fn access_rejects_noncanonical_account_ids_and_aliases_when_denied() {
    let issuer = SyntheticIssuer::new();
    let (auth, tokens) = signed_in(&issuer);

    issuer.set_account_id("3F2504E0-4F89-41D3-9A0C-0305E82C3301");
    assert_eq!(
        expect_err(auth.access(&tokens)),
        AuthError::AccessResponseMalformed
    );
    issuer.set_account_id("../../etc/passwd");
    assert_eq!(
        expect_err(auth.access(&tokens)),
        AuthError::AccessResponseMalformed
    );
    issuer.set_account_id(ACCOUNT_ID);

    issuer.set_access_status("preview_not_enabled", true);
    assert_eq!(
        expect_err(auth.access(&tokens)),
        AuthError::AccessResponseMalformed
    );

    issuer.set_access_status("ready", false);
    assert_eq!(
        expect_err(auth.access(&tokens)),
        AuthError::AccessResponseMalformed
    );
}

#[test]
fn token_bundle_has_no_clone_debug_or_serialize_impl() {
    trait NotDebug {
        fn is_debug() -> bool {
            false
        }
    }
    impl<T> NotDebug for DebugProbe<T> {}
    struct DebugProbe<T>(std::marker::PhantomData<T>);
    impl<T: std::fmt::Debug> DebugProbe<T> {
        fn is_debug() -> bool {
            true
        }
    }

    trait NotClone {
        fn is_clone() -> bool {
            false
        }
    }
    impl<T> NotClone for CloneProbe<T> {}
    struct CloneProbe<T>(std::marker::PhantomData<T>);
    impl<T: Clone> CloneProbe<T> {
        fn is_clone() -> bool {
            true
        }
    }

    trait NotSerialize {
        fn is_serialize() -> bool {
            false
        }
    }
    impl<T> NotSerialize for SerializeProbe<T> {}
    struct SerializeProbe<T>(std::marker::PhantomData<T>);
    impl<T: serde::Serialize> SerializeProbe<T> {
        fn is_serialize() -> bool {
            true
        }
    }

    assert!(!CloneProbe::<TokenBundle>::is_clone());
    assert!(CloneProbe::<u8>::is_clone());
    assert!(!DebugProbe::<TokenBundle>::is_debug());
    assert!(DebugProbe::<u8>::is_debug());
    assert!(!SerializeProbe::<TokenBundle>::is_serialize());
    assert!(SerializeProbe::<u8>::is_serialize());
}

// ---------------------------------------------------------------------------
// Parent-owned isolated browser proof. Never runs unless explicitly selected.
// ---------------------------------------------------------------------------

const PRIVATE_HOME: &str = "/work/home";
const PRIVATE_RUNTIME_DIR: &str = "/work/run";
const PRIVATE_KEYRING_CONTROL: &str = "/work/keyring";
const PRIVATE_BUS_PREFIX: &str = "unix:path=/work/run/";
const FIXED_CHROMIUM: &str = "/usr/bin/chromium";
const READY_PROFILE: &str = "/work/browser-auth-ready";
const DENIED_PROFILE: &str = "/work/browser-auth-denied";

fn opaque_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn assert_opaque_match(actual: &str, expected: &str, label: &str) {
    assert!(opaque_eq(actual, expected), "opaque {label} mismatch");
}

fn private_context_problem() -> Option<&'static str> {
    let lookup = |key: &str| std::env::var(key).ok();
    if lookup("KELP_PREVIEW_PRIVATE_NS").as_deref() != Some("1") {
        return Some("KELP_PREVIEW_PRIVATE_NS is not the explicit parent selection");
    }
    if lookup("HOME").as_deref() != Some(PRIVATE_HOME) {
        return Some("HOME is not the disposable /work/home");
    }
    if lookup("XDG_RUNTIME_DIR").as_deref() != Some(PRIVATE_RUNTIME_DIR) {
        return Some("XDG_RUNTIME_DIR is not the disposable /work/run");
    }
    if lookup("GNOME_KEYRING_CONTROL").as_deref() != Some(PRIVATE_KEYRING_CONTROL) {
        return Some("GNOME_KEYRING_CONTROL is not the disposable /work/keyring");
    }
    match lookup("DBUS_SESSION_BUS_ADDRESS") {
        Some(address) if address.starts_with(PRIVATE_BUS_PREFIX) => {}
        Some(_) => return Some("DBUS_SESSION_BUS_ADDRESS is not the disposable bus"),
        None => return Some("DBUS_SESSION_BUS_ADDRESS is not set"),
    }
    if std::env::var_os("DISPLAY").is_some() {
        return Some("DISPLAY must not reach the host display");
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return Some("WAYLAND_DISPLAY must not reach the host display");
    }
    if !Path::new("/work").is_dir() {
        return Some("/work disposable root is missing");
    }
    if !Path::new(PRIVATE_HOME).is_dir() {
        return Some("/work/home disposable HOME is missing");
    }
    if !Path::new(PRIVATE_RUNTIME_DIR).is_dir() {
        return Some("/work/run disposable runtime is missing");
    }
    if Path::new("/home").exists() {
        return Some("host /home must not be mounted");
    }
    if !Path::new(FIXED_CHROMIUM).is_file() {
        return Some("fixed /usr/bin/chromium is missing");
    }
    None
}

fn run_browser_flow(
    issuer: &SyntheticIssuer,
    profile: &'static str,
) -> (SyntheticAuth, TokenBundle, PreviewAccess) {
    let auth = make_auth(issuer);
    let attempt = auth.begin().expect("begin browser attempt");
    let url = attempt.authorization_url().to_string();
    let mut child = Command::new(FIXED_CHROMIUM)
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
        ])
        .arg(format!("--user-data-dir={profile}"))
        .arg("--dump-dom")
        .arg(&url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("fixed /usr/bin/chromium must launch");
    match attempt.finish(
        &auth,
        Instant::now() + Duration::from_secs(30),
        &AtomicBool::new(false),
    ) {
        Ok(tokens) => {
            let output = child.wait_with_output().expect("browser must exit");
            assert!(output.status.success(), "private browser failed");
            let dom = String::from_utf8_lossy(&output.stdout);
            assert!(
                dom.contains("Sign-in complete. You can return to Kelp."),
                "unexpected browser DOM"
            );
            let access = auth.access(&tokens).expect("access after browser sign-in");
            (auth, tokens, access)
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("isolated browser sign-in failed: {error:?}");
        }
    }
}

#[test]
#[ignore = "parent-owned isolated Chromium; requires HOME=/work/home, XDG_RUNTIME_DIR=/work/run, GNOME_KEYRING_CONTROL=/work/keyring, DBus unix:path=/work/run/..., no /home, no DISPLAY/WAYLAND_DISPLAY"]
fn ignored_isolated_chromium_round_trip() {
    if let Some(problem) = private_context_problem() {
        panic!("refusing to launch a browser outside the parent-owned private context: {problem}");
    }

    let ready_issuer = SyntheticIssuer::new();
    ready_issuer.set_access_status("ready", true);
    let (_, ready_tokens, ready_access) = run_browser_flow(&ready_issuer, READY_PROFILE);
    assert!(matches!(&ready_access, PreviewAccess::Ready { .. }));

    // One explicit Remember, after a clean tombstone, then verify from a fresh
    // vault without printing any credential.
    let mut cleanup = SessionVault::new(SecretServiceBackend::new());
    cleanup
        .sign_out()
        .expect("start the disposable keyring from a tombstone");
    let stored = StoredSession::new(
        ready_tokens.subject(),
        ready_tokens.session_id(),
        ready_tokens.refresh_token(),
    )
    .expect("validated bundle maps to bounded opaque session fields");
    let mut remember = SessionVault::new(SecretServiceBackend::new());
    remember
        .remember(stored)
        .expect("one explicit Remember into the disposable keyring");
    assert_eq!(remember.retention(), Some(Retention::Remember));

    let mut fresh = SessionVault::new(SecretServiceBackend::new());
    match fresh.load().expect("fresh vault load") {
        CredentialLookup::Credential(loaded) => {
            assert_opaque_match(loaded.subject(), ready_tokens.subject(), "subject");
            assert_opaque_match(loaded.session_id(), ready_tokens.session_id(), "session id");
            assert_opaque_match(
                loaded.refresh_token(),
                ready_tokens.refresh_token(),
                "refresh credential",
            );
        }
        _ => panic!("expected the remembered opaque credential"),
    }

    // A RunOnly authorized path must not replace the remembered item.
    let alternate = StoredSession::new(
        "runonly-subject",
        "runonly-session",
        "runonly-refresh-token",
    )
    .expect("valid run-only session");
    let mut run_only = SessionVault::new(SecretServiceBackend::new());
    run_only.run_only(alternate);
    assert_eq!(run_only.retention(), Some(Retention::RunOnly));

    let mut after_run_only = SessionVault::new(SecretServiceBackend::new());
    match after_run_only.load().expect("load after run-only") {
        CredentialLookup::Credential(loaded) => {
            assert_opaque_match(loaded.subject(), ready_tokens.subject(), "subject");
            assert_opaque_match(loaded.session_id(), ready_tokens.session_id(), "session id");
            assert_opaque_match(
                loaded.refresh_token(),
                ready_tokens.refresh_token(),
                "refresh credential",
            );
        }
        _ => panic!("run-only must not replace the remembered credential"),
    }
    // The fresh load above still returns the remembered record immediately
    // before sign-out.

    let mut sign_out = SessionVault::new(SecretServiceBackend::new());
    sign_out
        .sign_out()
        .expect("tombstone before the denied flow");
    let mut signed_out = SessionVault::new(SecretServiceBackend::new());
    assert!(matches!(
        signed_out.load().expect("load tombstone"),
        CredentialLookup::SignedOut
    ));

    // A separately-instanced denied flow must stay denied and must not write a
    // session or become ready.
    let denied_issuer = SyntheticIssuer::new();
    denied_issuer.set_access_status("preview_not_enabled", false);
    let (_, denied_tokens, denied_access) = run_browser_flow(&denied_issuer, DENIED_PROFILE);
    assert!(matches!(
        &denied_access,
        PreviewAccess::PreviewNotEnabled { .. }
    ));
    assert!(!matches!(&denied_access, PreviewAccess::Ready { .. }));
    assert!(!denied_tokens.refresh_token().is_empty());

    // Denied + RunOnly must store the real denied bundle only in memory. It
    // must neither become ready nor persist over the tombstone.
    let denied_session = StoredSession::new(
        denied_tokens.subject(),
        denied_tokens.session_id(),
        denied_tokens.refresh_token(),
    )
    .expect("validated denied bundle maps to a run-only session");
    let mut denied_vault = SessionVault::new(SecretServiceBackend::new());
    denied_vault.run_only(denied_session);
    assert_eq!(denied_vault.retention(), Some(Retention::RunOnly));
    assert!(!matches!(&denied_access, PreviewAccess::Ready { .. }));

    let mut after_denied = SessionVault::new(SecretServiceBackend::new());
    assert!(matches!(
        after_denied.load().expect("load after denied flow"),
        CredentialLookup::SignedOut
    ));
}
