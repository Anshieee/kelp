//! Write-only provider credential store.
//!
//! The API key lives only in the OS keyring, reached through the installed
//! `/usr/bin/secret-tool` (libsecret). The only on-disk state is one owner-only
//! `0600` JSON metadata file under the Tauri app data dir holding the service
//! id, resolved base URL, and model. There is no key field in that file.
//!
//! Design invariants, enforced below and in the tests:
//!
//! * The key is passed to `secret-tool` on **stdin**, never in argv, never in an
//!   error, never logged, and never written to disk.
//! * `store`, `lookup`, and `clear` all carry the same even attribute list from
//!   [`keyring_attributes`] (`application`=`kelp`, `service`=`<id>`,
//!   `account`=`api-key`). `secret-tool` requires attribute/value pairs and exits
//!   2 on an odd token count, so the list is built in exactly one place.
//! * `secret-tool` stdout/stderr are drained in bounded threads. A tool that
//!   writes more than [`MAX_CAPTURE_BYTES`] cannot block the child or grow
//!   memory without bound, and no captured byte is ever surfaced in an error.
//! * Every invocation is bounded by [`DEFAULT_TIMEOUT`]. The child is reaped
//!   with `kill()` + `wait()` on expiry, so a wedged tool can neither leave a
//!   zombie nor block a Tauri command thread forever.
//! * `status()` never touches the keyring. `masked` is a fixed placeholder with
//!   no key material at all, so the serialized status is safe for the webview.
//! * Every failure is a fixed string; the raw key is never interpolated.
//!
//! The Tauri commands in this module are registered on the hosted and explicit
//! `local-dev` paths in `main.rs`. The bundled setup-shell path
//! (`setup_desktop::run`) manages the same state so Rust-owned admission can
//! read the keyring, but it does not register these commands: the webview never
//! gains a new credential surface.

use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

use serde::{Deserialize, Serialize};
use tauri::Manager;

const SECRET_TOOL_PATH: &str = "/usr/bin/secret-tool";
const METADATA_FILE: &str = "provider-key.json";
const LOOPBACK_IPV4: &str = "127.0.0.1";

const MAX_KEY_BYTES: usize = 1024;
const MAX_MODEL_BYTES: usize = 256;
const MAX_URL_BYTES: usize = 2048;
const MAX_CAPTURE_BYTES: usize = 4096;

/// Hard upper bound on one `secret-tool` invocation. A healthy libsecret call
/// returns in milliseconds; the bound exists so a wedged or suspended keyring
/// daemon cannot pin a Tauri command thread indefinitely.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Polling granularity while waiting for the child to exit. Small enough that
/// the timeout is honoured closely, large enough to stay cheap.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Fixed, non-secret hint. It contains no key material of any kind.
const MASKED_HINT: &str = "****";

const ERR_SERVICE: &str = "unsupported provider service";
const ERR_KEY_EMPTY: &str = "provider key must not be empty";
const ERR_KEY_TOO_LONG: &str = "provider key is too long";
const ERR_KEY_CONTROL: &str = "provider key contains a control character";
const ERR_MODEL: &str = "invalid model";
const ERR_MODEL_TOO_LONG: &str = "model is too long";
const ERR_URL: &str = "invalid provider base URL";
const ERR_DATA_DIR: &str = "app data directory unavailable";
const ERR_METADATA: &str = "provider metadata unavailable";
const ERR_NOT_CONFIGURED: &str = "no provider credential configured";
const ERR_KEYRING_UNAVAILABLE: &str = "provider keyring tool unavailable";
const ERR_KEYRING_STORE: &str = "failed to store provider credential";
const ERR_KEYRING_LOAD: &str = "failed to read provider credential";
const ERR_KEYRING_CLEAR: &str = "failed to clear provider credential";
/// Fixed error for an invocation that exceeded its deadline. It deliberately
/// mentions neither the captured output nor the argv of the call.
const ERR_KEYRING_TIMEOUT: &str = "provider keyring tool timed out";

/// The one seam between this store and an OS keyring. Kept small so the unit
/// tests can exercise all state transitions without a keyring daemon.
pub(crate) trait Keyring: Send + Sync {
    fn store(&self, service: &str, key: &str) -> Result<(), String>;
    // Consumed only by `ProviderKeys::load_key_for_service`, which the
    // admission authority calls; the commands themselves never read the key.
    fn load(&self, service: &str) -> Result<Option<String>, String>;
    fn clear(&self, service: &str) -> Result<(), String>;
}

/// Drain a pipe to EOF, retaining at most [`MAX_CAPTURE_BYTES`] bytes and
/// reporting whether more was available. Retained bytes are discarded by the
/// caller; they never appear in an error.
fn capture_bounded<R: Read>(mut reader: R) -> (Vec<u8>, bool) {
    let mut kept = Vec::with_capacity(MAX_CAPTURE_BYTES);
    let mut truncated = false;
    let mut buf = [0u8; 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = MAX_CAPTURE_BYTES - kept.len();
                if room > 0 {
                    let take = room.min(n);
                    kept.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (kept, truncated)
}

/// Outcome of one bounded wait. `Timeout` and `Failed` both mean the child was
/// already killed and reaped before this value was produced.
enum ChildWait {
    Exited(ExitStatus),
    Timeout,
    Failed,
}

/// `secret-tool` adapter. The executable is fixed to `/usr/bin/secret-tool`
/// unless a path is injected (tests). A missing binary is a fixed error, never
/// a panic.
pub(crate) struct SecretTool {
    executable: PathBuf,
    /// Per-invocation deadline. Tests inject a short value.
    timeout: Duration,
}

impl Default for SecretTool {
    fn default() -> Self {
        Self {
            executable: PathBuf::from(SECRET_TOOL_PATH),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl SecretTool {
    #[cfg(test)]
    fn with_path(path: PathBuf) -> Self {
        Self {
            executable: path,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_path_and_timeout(path: PathBuf, timeout: Duration) -> Self {
        Self {
            executable: path,
            timeout,
        }
    }

    /// Wait for `child` until `deadline`, then reap it.
    ///
    /// `kill()` sends `SIGKILL`, which the child cannot ignore, and `wait()` is
    /// called unconditionally afterwards so the process is reaped here rather
    /// than lingering as a zombie under the Tauri process. The dead child closes
    /// the pipe write ends, so the drain threads in [`Self::invoke`] reach EOF
    /// and cannot block the caller past the deadline either.
    fn wait_bounded(&self, child: &mut Child, deadline: Instant) -> ChildWait {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return ChildWait::Exited(status),
                Ok(None) => {}
                Err(_) => {
                    // An unpollable child cannot be trusted to have exited;
                    // kill and reap it before reporting a fixed error.
                    let _ = child.kill();
                    let _ = child.wait();
                    return ChildWait::Failed;
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return ChildWait::Timeout;
            }
            thread::sleep(WAIT_POLL_INTERVAL);
        }
    }

    /// Run one `secret-tool` invocation. `stdin_key` is written to the child's
    /// stdin; it is never added to `args`. `failure` is the fixed error returned
    /// for a nonzero exit or a broken stdin. `missing-binary` has its own fixed
    /// error so callers can distinguish an uninstalled tool from a failed call.
    ///
    /// Every path that leaves this function has waited on the child: either it
    /// exited on its own or it was killed and reaped at the deadline. No caller
    /// can be left holding a zombie.
    fn invoke(
        &self,
        args: &[&str],
        stdin_key: Option<&str>,
        failure: &'static str,
    ) -> Result<(Vec<u8>, bool), &'static str> {
        let mut command = Command::new(&self.executable);
        command
            .args(args)
            .stdin(if stdin_key.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn().map_err(|_| ERR_KEYRING_UNAVAILABLE)?;
        let deadline = Instant::now() + self.timeout;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // Drain concurrently: a tool that writes a lot cannot deadlock on a
        // full pipe while we wait, and retained output stays bounded.
        let out_thread = thread::spawn(move || match stdout {
            Some(pipe) => capture_bounded(pipe),
            None => (Vec::new(), false),
        });
        let err_thread = thread::spawn(move || match stderr {
            Some(pipe) => capture_bounded(pipe),
            None => (Vec::new(), false),
        });

        let mut stdin_failed = false;
        if let Some(key) = stdin_key {
            stdin_failed = match child.stdin.take() {
                Some(mut pipe) => {
                    let result = pipe.write_all(key.as_bytes());
                    // Close before waiting so the child observes EOF.
                    drop(pipe);
                    result.is_err()
                }
                None => true,
            };
        }

        // Bounded wait. On expiry this kills and reaps the child, which also
        // closes the pipes so the two drain threads below finish promptly.
        let outcome = self.wait_bounded(&mut child, deadline);
        let stdout_result = out_thread.join().unwrap_or((Vec::new(), true));
        let _ = err_thread.join();

        if stdin_failed {
            return Err(failure);
        }
        match outcome {
            // A nonzero exit is always a fixed error for the operation. In
            // particular a `lookup` miss (secret-tool exits 1) fails closed
            // instead of silently pretending the key is absent.
            ChildWait::Exited(status) if status.success() => Ok(stdout_result),
            ChildWait::Exited(_) => Err(failure),
            ChildWait::Timeout => Err(ERR_KEYRING_TIMEOUT),
            ChildWait::Failed => Err(ERR_KEYRING_UNAVAILABLE),
        }
    }
}

/// Number of attribute/value pairs that identify one keyring entry. The token
/// list below is always twice this, so it can never be odd.
const KEYRING_ATTRIBUTE_PAIRS: usize = 3;

/// The label option `store` sets for the entry's desktop description. It is not
/// an attribute: it must precede the attribute list so the pairs stay aligned.
const STORE_LABEL_ARG: &str = "--label=Kelp";

/// The exact attribute tokens every keyring invocation carries.
///
/// `secret-tool` takes a flat `attribute value` sequence and exits 2 with
/// "must specify attributes and values in pairs" when the count is odd. One
/// helper feeds `store`, `lookup`, and `clear`, so the three operations cannot
/// drift into different lists: the (already validated) service id appears
/// exactly once, as the value of `service`, and no key material is ever a token.
fn keyring_attributes(service: &str) -> [&str; 2 * KEYRING_ATTRIBUTE_PAIRS] {
    ["application", "kelp", "service", service, "account", "api-key"]
}

/// The three `secret-tool` subcommands. The verb and its argv construction live
/// together so no operation can build a list that bypasses
/// [`keyring_attributes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyringOp {
    Store,
    Lookup,
    Clear,
}

impl KeyringOp {
    fn verb(self) -> &'static str {
        match self {
            KeyringOp::Store => "store",
            KeyringOp::Lookup => "lookup",
            KeyringOp::Clear => "clear",
        }
    }

    /// Exact argv for `service`: the verb, `store`'s label option when
    /// applicable, then the shared even attribute list.
    fn argv(self, service: &str) -> Vec<&str> {
        let attributes = keyring_attributes(service);
        // One verb, at most one option, plus the attribute tokens.
        let mut argv = Vec::with_capacity(2 + attributes.len());
        argv.push(self.verb());
        if self == KeyringOp::Store {
            argv.push(STORE_LABEL_ARG);
        }
        argv.extend_from_slice(&attributes);
        argv
    }
}

impl Keyring for SecretTool {
    /// The key travels on stdin only; argv carries the shared attribute list and
    /// nothing derived from the key.
    fn store(&self, service: &str, key: &str) -> Result<(), String> {
        let args = KeyringOp::Store.argv(service);
        self.invoke(&args, Some(key), ERR_KEYRING_STORE)
            .map(|_| ())
            .map_err(str::to_string)
    }

    /// A successful lookup returns `Some(key)` with trailing newlines removed
    /// and the key revalidated. Every nonzero exit (including secret-tool's
    /// "not found" code 1) is a fixed error: absence fails closed rather than
    /// being reported as `None`, so no caller can mistake a missing keyring
    /// entry for a usable configuration.
    fn load(&self, service: &str) -> Result<Option<String>, String> {
        let args = KeyringOp::Lookup.argv(service);
        let (bytes, truncated) = self.invoke(&args, None, ERR_KEYRING_LOAD)?;
        if truncated || bytes.len() > MAX_KEY_BYTES {
            return Err(ERR_KEYRING_LOAD.to_string());
        }
        let mut text = String::from_utf8(bytes).map_err(|_| ERR_KEYRING_LOAD.to_string())?;
        while text.ends_with('\n') || text.ends_with('\r') {
            text.pop();
        }
        validate_key(&text).map_err(|_| ERR_KEYRING_LOAD.to_string())?;
        Ok(Some(text))
    }

    fn clear(&self, service: &str) -> Result<(), String> {
        let args = KeyringOp::Clear.argv(service);
        self.invoke(&args, None, ERR_KEYRING_CLEAR)
            .map(|_| ())
            .map_err(str::to_string)
    }
}

fn validate_service(service: &str) -> Result<(), &'static str> {
    if matches!(service, "openrouter" | "openai" | "ollama" | "custom") {
        Ok(())
    } else {
        Err(ERR_SERVICE)
    }
}

fn validate_key(key: &str) -> Result<(), &'static str> {
    if key.is_empty() {
        return Err(ERR_KEY_EMPTY);
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(ERR_KEY_TOO_LONG);
    }
    if key.chars().any(char::is_control) {
        return Err(ERR_KEY_CONTROL);
    }
    Ok(())
}

fn validate_model(model: &str) -> Result<(), &'static str> {
    if model.is_empty() {
        return Err(ERR_MODEL);
    }
    if model.len() > MAX_MODEL_BYTES {
        return Err(ERR_MODEL_TOO_LONG);
    }
    if model.chars().any(char::is_control) {
        return Err(ERR_MODEL);
    }
    Ok(())
}

fn default_base_url(service: &str) -> &'static str {
    match service {
        "openrouter" => "https://openrouter.ai/api/v1",
        "openai" => "https://api.openai.com/v1",
        "ollama" => "http://127.0.0.1:11434/v1",
        _ => "",
    }
}

/// Resolve and validate a base URL. An empty value for a preset selects its
/// fixed default. `custom` must supply one. Credentials, query, fragment,
/// control/whitespace, and unbounded length are refused for every service;
/// plain `http` is accepted only for the exact loopback IPv4 host.
fn validate_base_url(url: &str, service: &str) -> Result<String, &'static str> {
    if url.len() > MAX_URL_BYTES {
        return Err(ERR_URL);
    }
    if url.is_empty() {
        return if service == "custom" {
            Err(ERR_URL)
        } else {
            Ok(default_base_url(service).to_string())
        };
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ERR_URL);
    }
    if url.contains('?') || url.contains('#') {
        return Err(ERR_URL);
    }
    let (scheme, rest) = url.split_once("://").ok_or(ERR_URL)?;
    let is_https = if scheme.eq_ignore_ascii_case("https") {
        true
    } else if scheme.eq_ignore_ascii_case("http") {
        false
    } else {
        return Err(ERR_URL);
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.is_empty() || authority.contains('@') {
        return Err(ERR_URL);
    }
    if !is_https {
        let host = match authority.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
                host
            }
            _ => authority,
        };
        if host != LOOPBACK_IPV4 {
            return Err(ERR_URL);
        }
    }
    Ok(url.to_string())
}

/// The only persisted fields. There is deliberately no key member.
#[derive(Default, Serialize, Deserialize)]
struct ProviderKeyMetadata {
    service: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
}

/// Webview-safe view of the store. `masked` is a fixed placeholder; status
/// never reads the keyring and this struct has no field that could hold a key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProviderKeyStatus {
    pub(crate) configured: bool,
    pub(crate) service: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) base_url: Option<String>,
    pub(crate) masked: Option<String>,
}

/// The raw key handed from the keyring to the one supervisor config builder.
///
/// Deliberately not `Debug` and not `Display`: there is no formatting path that
/// can put the secret in a log line or an error. `exposing` is the single read
/// accessor, named so that its use is visible at the call site; its only caller
/// constructs the private fd-0 supervisor config frame.
#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
pub(crate) struct ProviderSecret(String);

#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
impl ProviderSecret {
    fn new(key: String) -> Self {
        Self(key)
    }

    pub(crate) fn exposing(&self) -> &str {
        &self.0
    }
}

/// The validated, non-secret parts of a configured provider plus its keyring
/// secret. Never `Debug`, never serialized, never returned to the webview.
#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
pub(crate) struct ProviderAccess {
    service: String,
    base_url: String,
    model: String,
    key: ProviderSecret,
}

#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
impl ProviderAccess {
    pub(crate) fn service(&self) -> &str {
        &self.service
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn provider_key(&self) -> &ProviderSecret {
        &self.key
    }
}

/// The ready adapter handed from admission to the guarded launcher. It carries
/// the concrete service/base URL/model and the keyring secret; it deliberately
/// implements neither `Debug` nor `Display`, so an accidental format cannot
/// disclose the key. Only `into_access` unwraps it for the supervisor builder.
#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
pub(crate) struct UserKeyAdapter {
    access: ProviderAccess,
}

#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
impl UserKeyAdapter {
    pub(crate) fn new(access: ProviderAccess) -> Self {
        Self { access }
    }

    pub(crate) fn service(&self) -> &str {
        self.access.service()
    }

    pub(crate) fn base_url(&self) -> &str {
        self.access.base_url()
    }

    pub(crate) fn model(&self) -> &str {
        self.access.model()
    }

    pub(crate) fn provider_key(&self) -> &ProviderSecret {
        self.access.provider_key()
    }

    pub(crate) fn into_access(self) -> ProviderAccess {
        self.access
    }
}

/// Metadata validated for admission. It carries no credential.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
pub(crate) struct ProviderMetadataView {
    pub(crate) service: String,
    pub(crate) base_url: String,
    pub(crate) model: String,
}

/// Metadata plus the keyring seam. Managed as Tauri state so commands can reach
/// it without ever handing the key back to the webview. Cloning shares the same
/// keyring and metadata path; it never copies or exposes the key.
#[derive(Clone)]
pub(crate) struct ProviderKeys {
    keyring: Arc<dyn Keyring>,
    metadata_path: Arc<PathBuf>,
}

impl ProviderKeys {
    pub(crate) fn new(keyring: Box<dyn Keyring>, metadata_path: PathBuf) -> Self {
        Self {
            keyring: Arc::from(keyring),
            metadata_path: Arc::new(metadata_path),
        }
    }

    /// Build the real state from the Tauri app data dir. A missing data dir is
    /// a fixed startup error, not a panic or a fallback to a world-readable
    /// location.
    pub(crate) fn for_app(app: &tauri::AppHandle) -> Result<Self, String> {
        let dir = app.path().app_data_dir().map_err(|_| ERR_DATA_DIR)?;
        Ok(Self::new(
            Box::new(SecretTool::default()),
            dir.join(METADATA_FILE),
        ))
    }

    fn read_metadata(&self) -> Result<ProviderKeyMetadata, &'static str> {
        match fs::read(self.metadata_path.as_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| ERR_METADATA),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok(ProviderKeyMetadata::default())
            }
            Err(_) => Err(ERR_METADATA),
        }
    }

    fn temp_metadata_path(&self) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let stem = self
            .metadata_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(METADATA_FILE);
        self.metadata_path
            .with_file_name(format!("{stem}.{}-{nanos}-{counter}.tmp", std::process::id()))
    }

    /// Atomically replace the metadata file, created `0600` from the start.
    fn write_metadata(&self, metadata: &ProviderKeyMetadata) -> Result<(), &'static str> {
        let bytes = serde_json::to_vec(metadata).map_err(|_| ERR_METADATA)?;
        let temp = self.temp_metadata_path();
        let result = (|| {
            if let Some(parent) = self.metadata_path.parent() {
                #[cfg(unix)]
                {
                    let mut builder = fs::DirBuilder::new();
                    builder.recursive(true).mode(0o700);
                    builder.create(parent).map_err(|_| ERR_METADATA)?;
                }
                #[cfg(not(unix))]
                fs::create_dir_all(parent).map_err(|_| ERR_METADATA)?;
            }
            {
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                let mut file = options.open(&temp).map_err(|_| ERR_METADATA)?;
                file.write_all(&bytes).map_err(|_| ERR_METADATA)?;
                file.flush().map_err(|_| ERR_METADATA)?;
            }
            #[cfg(unix)]
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))
                .map_err(|_| ERR_METADATA)?;
            fs::rename(&temp, self.metadata_path.as_path()).map_err(|_| ERR_METADATA)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    /// Metadata-only status. No keyring call, no key material in the result.
    pub(crate) fn status(&self) -> Result<ProviderKeyStatus, String> {
        let metadata = self.read_metadata()?;
        let configured = metadata.service.is_some();
        Ok(ProviderKeyStatus {
            configured,
            service: metadata.service,
            model: metadata.model,
            base_url: metadata.base_url,
            masked: if configured {
                Some(MASKED_HINT.to_string())
            } else {
                None
            },
        })
    }

    /// Validate, store the key in the keyring, then persist metadata. If
    /// metadata fails, the just-stored key is cleared best-effort so no orphan
    /// keyring entry is left behind.
    pub(crate) fn save(
        &self,
        service: &str,
        base_url: &str,
        model: &str,
        key: &str,
    ) -> Result<ProviderKeyStatus, String> {
        validate_service(service).map_err(str::to_string)?;
        validate_key(key).map_err(str::to_string)?;
        validate_model(model).map_err(str::to_string)?;
        let resolved_url = validate_base_url(base_url, service).map_err(str::to_string)?;

        self.keyring.store(service, key)?;
        let metadata = ProviderKeyMetadata {
            service: Some(service.to_string()),
            base_url: Some(resolved_url),
            model: Some(model.to_string()),
        };
        if let Err(error) = self.write_metadata(&metadata) {
            let _ = self.keyring.clear(service);
            return Err(error.to_string());
        }
        self.status()
    }

    /// Clear the keyring entry named by metadata, then remove the metadata
    /// file. Idempotent when nothing is configured. A failed clear keeps the
    /// metadata so the user can retry.
    pub(crate) fn forget(&self) -> Result<(), String> {
        let metadata = self.read_metadata()?;
        let Some(service) = metadata.service.as_deref() else {
            return Ok(());
        };
        self.keyring.clear(service)?;
        match fs::remove_file(self.metadata_path.as_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(ERR_METADATA.to_string()),
        }
    }

    /// Crate-visible admission input. Metadata is revalidated from disk so an
    /// unknown service, missing field, or malformed value fails closed before
    /// any keyring read or supervisor spawn. No key material is in the result.
    #[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
    pub(crate) fn admission_metadata(&self) -> Result<ProviderMetadataView, String> {
        let metadata = self.read_metadata()?;
        let service = metadata
            .service
            .ok_or_else(|| ERR_NOT_CONFIGURED.to_string())?;
        validate_service(&service).map_err(str::to_string)?;
        let base_url = metadata.base_url.ok_or_else(|| ERR_METADATA.to_string())?;
        let base_url = validate_base_url(&base_url, &service).map_err(str::to_string)?;
        let model = metadata.model.ok_or_else(|| ERR_METADATA.to_string())?;
        validate_model(&model).map_err(str::to_string)?;
        Ok(ProviderMetadataView {
            service,
            base_url,
            model,
        })
    }

    /// Keyring read for one already-validated service. Reading by the validated
    /// service (rather than re-reading metadata) keeps the credential bound to
    /// the same service the admission authority inspected.
    #[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
    fn load_key_for_service(&self, service: &str) -> Result<String, String> {
        validate_service(service).map_err(str::to_string)?;
        let key = self
            .keyring
            .load(service)?
            .ok_or_else(|| ERR_KEYRING_LOAD.to_string())?;
        validate_key(&key).map_err(|_| ERR_KEYRING_LOAD.to_string())?;
        Ok(key)
    }

    /// Crate-visible for Rust-owned admission only. No command exposes the key
    /// and nothing logs it. Absent or invalid metadata refuses before the
    /// keyring is read; an absent key or keyring failure is a fixed error.
    #[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
    pub(crate) fn load_key(&self) -> Result<String, String> {
        let metadata = self.admission_metadata()?;
        self.load_key_for_service(&metadata.service)
    }

    /// The complete admitted provider access. This is the only path that turns
    /// a keyring value into a secret wrapper; the public commands never call it.
    #[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
    pub(crate) fn load_admission_access(&self) -> Result<ProviderAccess, String> {
        let metadata = self.admission_metadata()?;
        let key = self.load_key_for_service(&metadata.service)?;
        Ok(ProviderAccess {
            service: metadata.service,
            base_url: metadata.base_url,
            model: metadata.model,
            key: ProviderSecret::new(key),
        })
    }
}

#[tauri::command]
pub(crate) fn provider_key_status(
    state: tauri::State<'_, ProviderKeys>,
) -> Result<ProviderKeyStatus, String> {
    state.status()
}

#[tauri::command]
pub(crate) fn provider_key_save(
    state: tauri::State<'_, ProviderKeys>,
    service: String,
    base_url: String,
    model: String,
    key: String,
) -> Result<ProviderKeyStatus, String> {
    state.save(&service, &base_url, &model, &key)
}

#[tauri::command]
pub(crate) fn provider_key_forget(state: tauri::State<'_, ProviderKeys>) -> Result<(), String> {
    state.forget()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::Mutex;

    const TEST_KEY: &str = "sk-test-51DEADBEEF-9f3c";

    #[derive(Clone, Default)]
    struct FakeKeyring {
        entries: Arc<Mutex<HashMap<String, String>>>,
    }

    impl FakeKeyring {
        fn snapshot(&self) -> HashMap<String, String> {
            self.entries.lock().expect("fake lock").clone()
        }
    }

    impl Keyring for FakeKeyring {
        fn store(&self, service: &str, key: &str) -> Result<(), String> {
            self.entries
                .lock()
                .expect("fake lock")
                .insert(service.to_string(), key.to_string());
            Ok(())
        }

        fn load(&self, service: &str) -> Result<Option<String>, String> {
            Ok(self
                .entries
                .lock()
                .expect("fake lock")
                .get(service)
                .cloned())
        }

        fn clear(&self, service: &str) -> Result<(), String> {
            self.entries.lock().expect("fake lock").remove(service);
            Ok(())
        }
    }

    struct FailingKeyring;

    impl Keyring for FailingKeyring {
        fn store(&self, _service: &str, _key: &str) -> Result<(), String> {
            Err(ERR_KEYRING_STORE.to_string())
        }

        fn load(&self, _service: &str) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn clear(&self, _service: &str) -> Result<(), String> {
            Ok(())
        }
    }

    struct FailingLoadKeyring;

    impl Keyring for FailingLoadKeyring {
        fn store(&self, _service: &str, _key: &str) -> Result<(), String> {
            Ok(())
        }

        fn load(&self, _service: &str) -> Result<Option<String>, String> {
            Err(ERR_KEYRING_LOAD.to_string())
        }

        fn clear(&self, _service: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kelp-provider-key-{tag}-{}-{nanos}-{counter}",
            std::process::id()
        ));
        #[cfg(unix)]
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("fixture dir");
        #[cfg(not(unix))]
        fs::create_dir_all(&path).expect("fixture dir");
        path
    }

    /// Install the fake tool's script. The bytes are written by a short-lived
    /// child `sh`, not by this process: the test binary runs every test on its
    /// own thread, and a write fd held here can be inherited by a concurrent
    /// `fork`/`posix_spawn` in another test. A following `exec` of this path
    /// then fails with `ETXTBSY` ("Text file busy"), which would surface as a
    /// spurious keyring failure. Writing from a child leaves no write fd in
    /// this process at all.
    fn write_script(path: &Path, script: &str) {
        let mut writer = Command::new("sh")
            .arg("-c")
            .arg(r#"cat > "$1""#)
            .arg("sh")
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn fake tool writer");
        writer
            .stdin
            .take()
            .expect("writer stdin")
            .write_all(script.as_bytes())
            .expect("write fake tool");
        assert!(
            writer.wait().expect("wait for fake tool writer").success(),
            "fake tool writer failed"
        );
    }

    /// A test-only `secret-tool` script. It records argv and its own pid, reads
    /// the key from stdin into an entry file, and can be made to fail with a
    /// marker file. A `hang` marker containing a number of seconds switches it
    /// into sleeping mode: it `exec`s `sleep` so the direct child of the caller
    /// *is* the long-running process, which is what a real wedged tool looks
    /// like from the outside and what `kill()` must reach.
    ///
    /// Like the installed `/usr/bin/secret-tool`, it rejects an odd attribute
    /// list with exit code 2 and the real tool's diagnostic. That is the guard
    /// which keeps a malformed argv from silently passing these tests again.
    fn write_fake_tool(path: &Path) {
        let script = r#"#!/bin/sh
DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
printf '%s\n' "$*" > "$DIR/last-argv"
printf '%s\n' "$$" > "$DIR/pid"
if [ -f "$DIR/hang" ]; then
    exec sleep "$(cat "$DIR/hang")"
fi
if [ -f "$DIR/fail" ]; then exit 9; fi
cmd="$1"
shift
attributes=0
previous=""
service=""
for arg in "$@"; do
    case "$arg" in
        --*) continue ;;
    esac
    if [ "$previous" = "service" ]; then
        service="$arg"
    fi
    previous="$arg"
    attributes=$((attributes + 1))
done
if [ $((attributes % 2)) -ne 0 ]; then
    printf '%s\n' "must specify attributes and values in pairs" >&2
    exit 2
fi
case "$cmd" in
    store)
        cat > "$DIR/entry-$service"
        exit 0
        ;;
    lookup)
        if [ -f "$DIR/entry-$service" ]; then
            cat "$DIR/entry-$service"
            printf '\n'
            exit 0
        fi
        exit 1
        ;;
    clear)
        rm -f "$DIR/entry-$service"
        exit 0
        ;;
    *)
        exit 9
        ;;
esac
"#;
        write_script(path, script);
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod fake tool");
    }

    #[test]
    fn fake_roundtrip_status_load_forget() {
        let dir = temp_dir("roundtrip");
        let ring = FakeKeyring::default();
        let store = ProviderKeys::new(Box::new(ring.clone()), dir.join(METADATA_FILE));

        store.save("openai", "", "gpt-4o", TEST_KEY).expect("save");
        let status = store.status().expect("status");
        assert!(status.configured);
        assert_eq!(status.service.as_deref(), Some("openai"));
        assert_eq!(status.model.as_deref(), Some("gpt-4o"));
        assert_eq!(status.base_url.as_deref(), Some("https://api.openai.com/v1"));
        assert_ne!(status.masked.as_deref(), Some(TEST_KEY));

        let serialized = serde_json::to_string(&status).expect("serialize status");
        assert!(!serialized.contains(TEST_KEY), "serialized status leaked key");
        assert!(!format!("{status:?}").contains(TEST_KEY), "debug status leaked key");

        assert_eq!(store.load_key().expect("load key"), TEST_KEY);
        assert_eq!(
            ring.snapshot().get("openai").map(String::as_str),
            Some(TEST_KEY)
        );

        store.forget().expect("forget");
        assert!(ring.snapshot().is_empty(), "keyring not cleared");
        assert!(!store.metadata_path.exists(), "metadata not removed");
        let after = store.status().expect("status after forget");
        assert!(!after.configured);
        assert!(after.masked.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_tool_fake_roundtrip_and_argv() {
        let dir = temp_dir("tool");
        let executable = dir.join("secret-tool");
        write_fake_tool(&executable);
        let ring = SecretTool::with_path(executable);

        ring.store("openrouter", TEST_KEY).expect("store");
        let argv = fs::read_to_string(dir.join("last-argv")).expect("recorded argv");
        assert_eq!(
            argv.trim_end(),
            "store --label=Kelp application kelp service openrouter account api-key"
        );
        assert!(!argv.contains(TEST_KEY), "key leaked into argv");
        let entry = fs::read_to_string(dir.join("entry-openrouter")).expect("entry file");
        assert_eq!(entry, TEST_KEY, "key was not delivered on stdin");

        assert_eq!(
            ring.load("openrouter").expect("lookup").as_deref(),
            Some(TEST_KEY)
        );
        assert_eq!(
            fs::read_to_string(dir.join("last-argv"))
                .expect("recorded lookup argv")
                .trim_end(),
            "lookup application kelp service openrouter account api-key"
        );
        ring.clear("openrouter").expect("clear");
        assert_eq!(
            fs::read_to_string(dir.join("last-argv"))
                .expect("recorded clear argv")
                .trim_end(),
            "clear application kelp service openrouter account api-key"
        );
        assert!(!dir.join("entry-openrouter").exists(), "entry not cleared");
        // A lookup miss is a nonzero exit and maps to the fixed error.
        assert_eq!(ring.load("openrouter").expect_err("lookup miss"), ERR_KEYRING_LOAD);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The pure helper must yield a flat, even, exactly-paired list for every
    /// operation: an odd list is what real `secret-tool` rejects with exit 2
    /// ("must specify attributes and values in pairs").
    #[test]
    fn keyring_attributes_are_even_and_exactly_paired_for_every_operation() {
        const SERVICE: &str = "openrouter";

        let attributes = keyring_attributes(SERVICE);
        assert_eq!(attributes.len(), 2 * KEYRING_ATTRIBUTE_PAIRS);
        assert_eq!(attributes.len() % 2, 0, "attribute list must be even");
        let pairs: Vec<(&str, &str)> = attributes.chunks_exact(2).map(|p| (p[0], p[1])).collect();
        assert_eq!(
            pairs,
            vec![
                ("application", "kelp"),
                ("service", SERVICE),
                ("account", "api-key"),
            ]
        );

        for op in [KeyringOp::Store, KeyringOp::Lookup, KeyringOp::Clear] {
            let argv = op.argv(SERVICE);
            // Everything after the verb (plus `store`'s label option) is the
            // attribute segment, and it must be the helper's exact output.
            let attribute_start = if op == KeyringOp::Store {
                assert_eq!(argv[1], STORE_LABEL_ARG);
                2
            } else {
                1
            };
            assert_eq!(argv[0], op.verb());
            assert_eq!(&argv[attribute_start..], &attributes[..], "{op:?}");
            let segment = &argv[attribute_start..];
            assert_eq!(segment.len() % 2, 0, "{op:?} attribute list must be even");
            for pair in segment.chunks_exact(2) {
                assert!(!pair[0].is_empty() && !pair[1].is_empty(), "{op:?} empty attribute");
            }
            // The service id appears exactly once, and only as a value.
            assert_eq!(
                segment.iter().filter(|token| **token == SERVICE).count(),
                1,
                "{op:?} must name the service exactly once"
            );
            assert_eq!(
                segment
                    .chunks_exact(2)
                    .filter(|pair| pair[0] == "service")
                    .count(),
                1,
                "{op:?} must have exactly one service attribute"
            );
            // No key material in argv, and no stray `provider` token from the
            // old malformed list.
            assert!(
                argv.iter().all(|token| !token.contains(TEST_KEY)),
                "{op:?} leaked the key into argv"
            );
            assert!(!argv.contains(&"provider"), "{op:?} kept the stray token");
        }
    }

    /// The fake tool must fail loudly on an odd attribute list, exactly like the
    /// installed `/usr/bin/secret-tool`, so the malformed argv cannot come back
    /// without turning this suite red.
    #[test]
    fn fake_tool_rejects_an_odd_attribute_list() {
        let dir = temp_dir("odd-attributes");
        let executable = dir.join("secret-tool");
        write_fake_tool(&executable);

        let ok = Command::new(&executable)
            .args(["lookup", "application", "kelp", "service", "openai", "account", "api-key"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run fake tool with even attributes");
        assert_eq!(ok.status.code(), Some(1), "even list must reach the lookup miss");

        // The pre-fix `provider service <service> account api-key` shape.
        let odd = Command::new(&executable)
            .args(["lookup", "provider", "service", "openai", "account", "api-key"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run fake tool with odd attributes");
        assert_eq!(odd.status.code(), Some(2), "odd list must be rejected");
        assert!(
            String::from_utf8_lossy(&odd.stderr).contains("must specify attributes and values in pairs"),
            "fake tool must report real secret-tool's diagnostic"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_tool_missing_binary_is_fixed_error() {
        let dir = temp_dir("missing");
        let ring = SecretTool::with_path(dir.join("no-such-secret-tool"));
        assert_eq!(
            ring.store("openai", TEST_KEY).expect_err("store"),
            ERR_KEYRING_UNAVAILABLE
        );
        assert_eq!(
            ring.load("openai").expect_err("lookup"),
            ERR_KEYRING_UNAVAILABLE
        );
        assert_eq!(
            ring.clear("openai").expect_err("clear"),
            ERR_KEYRING_UNAVAILABLE
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_tool_nonzero_exit_is_fixed_error() {
        let dir = temp_dir("nonzero");
        let executable = dir.join("secret-tool");
        write_fake_tool(&executable);
        fs::write(dir.join("fail"), b"1").expect("failure marker");
        let ring = SecretTool::with_path(executable);
        assert_eq!(
            ring.store("ollama", TEST_KEY).expect_err("store"),
            ERR_KEYRING_STORE
        );
        assert_eq!(ring.load("ollama").expect_err("lookup"), ERR_KEYRING_LOAD);
        assert_eq!(ring.clear("ollama").expect_err("clear"), ERR_KEYRING_CLEAR);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_tool_default_timeout_is_ten_seconds_and_injectable() {
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(SecretTool::default().timeout, DEFAULT_TIMEOUT);
        assert_eq!(
            SecretTool::with_path(PathBuf::from(SECRET_TOOL_PATH)).timeout,
            DEFAULT_TIMEOUT
        );
        let injected = SecretTool::with_path_and_timeout(
            PathBuf::from(SECRET_TOOL_PATH),
            Duration::from_millis(50),
        );
        assert!(injected.timeout < DEFAULT_TIMEOUT);
    }

    /// A wedged tool must not hold the calling thread past the deadline, must
    /// be killed and reaped, and must surface only the fixed timeout error.
    #[test]
    fn secret_tool_times_out_and_reaps_the_child() {
        // Small helper: the call must fail with the timeout error and stay
        // inside the deadline (the fake tool would otherwise sleep for 5s).
        fn bounded<T>(label: &str, call: impl FnOnce() -> Result<T, String>) -> String {
            let started = Instant::now();
            let error = match call() {
                Ok(_) => panic!("{label} unexpectedly succeeded"),
                Err(error) => error,
            };
            let elapsed = started.elapsed();
            assert_eq!(error, ERR_KEYRING_TIMEOUT, "{label}");
            assert!(
                elapsed < Duration::from_secs(3),
                "{label} was not bounded by the deadline: {elapsed:?}"
            );
            error
        }

        let dir = temp_dir("timeout");
        let executable = dir.join("secret-tool");
        write_fake_tool(&executable);
        // Five seconds of sleep, killed at a 150ms deadline.
        fs::write(dir.join("hang"), b"5\n").expect("hang marker");
        let ring = SecretTool::with_path_and_timeout(executable, Duration::from_millis(150));

        let store_error = bounded("store", || ring.store("openai", TEST_KEY));
        let load_error = bounded("load", || ring.load("openai").map(|_| ()));
        let clear_error = bounded("clear", || ring.clear("openai"));

        // The fixed error carries no key, argv, or captured output.
        for error in [store_error, load_error, clear_error] {
            assert!(!error.contains(TEST_KEY), "timeout error echoed the key");
            assert!(!error.contains("--label"), "timeout error echoed argv");
            assert!(!error.contains("service"), "timeout error echoed argv");
        }

        // The key only ever travelled on stdin, and the sleeping tool never
        // consumed it into an entry file.
        let argv = fs::read_to_string(dir.join("last-argv")).expect("recorded argv");
        assert!(!argv.contains(TEST_KEY), "key leaked into argv");
        assert!(
            !dir.join("entry-openai").exists(),
            "timed-out store must not leave an entry"
        );

        // Reaping evidence: `kill -0` succeeds for a live process *and* for a
        // zombie, so a failure proves the child was waited on, not leaked.
        let pid = fs::read_to_string(dir.join("pid")).expect("recorded pid");
        let pid = pid.trim();
        assert!(!pid.is_empty(), "fake tool recorded no pid");
        let probe = Command::new("sh")
            .arg("-c")
            .arg(format!("kill -0 {pid} 2>/dev/null"))
            .status()
            .expect("kill -0 probe");
        assert!(
            !probe.success(),
            "timed-out child {pid} still exists (zombie or running)"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_rejects_bad_inputs() {
        let dir = temp_dir("validation");
        let ring = FakeKeyring::default();
        let store = ProviderKeys::new(Box::new(ring.clone()), dir.join(METADATA_FILE));

        assert_eq!(store.save("OpenAI", "", "m", TEST_KEY).unwrap_err(), ERR_SERVICE);
        assert_eq!(store.save("evil", "", "m", TEST_KEY).unwrap_err(), ERR_SERVICE);
        assert_eq!(store.save("openai", "", "m", "").unwrap_err(), ERR_KEY_EMPTY);
        assert_eq!(
            store
                .save("openai", "", "m", &"x".repeat(MAX_KEY_BYTES + 1))
                .unwrap_err(),
            ERR_KEY_TOO_LONG
        );
        assert_eq!(
            store.save("openai", "", "m", "sk-abc\ndef").unwrap_err(),
            ERR_KEY_CONTROL
        );
        assert_eq!(store.save("openai", "", "", TEST_KEY).unwrap_err(), ERR_MODEL);
        assert_eq!(
            store
                .save("openai", "", &"m".repeat(MAX_MODEL_BYTES + 1), TEST_KEY)
                .unwrap_err(),
            ERR_MODEL_TOO_LONG
        );

        assert_eq!(store.save("custom", "", "m", TEST_KEY).unwrap_err(), ERR_URL);
        assert_eq!(
            store
                .save("custom", "http://example.com/v1", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("custom", "http://localhost:11434/v1", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("custom", "http://[::1]:11434/v1", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("custom", "https://user:pw@example.com/v1", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("custom", "https://example.com/v1?key=x", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("custom", "https://example.com/v1#frag", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("openai", "https://user@example.com/v1", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("openai", "https://example.com/v1?x=1", "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store.save("custom", "not-a-url", "m", TEST_KEY).unwrap_err(),
            ERR_URL
        );
        assert_eq!(
            store
                .save("custom", &format!("https://example.com/{}", "x".repeat(MAX_URL_BYTES)), "m", TEST_KEY)
                .unwrap_err(),
            ERR_URL
        );

        store
            .save("custom", "http://127.0.0.1:11434/v1", "m", TEST_KEY)
            .expect("loopback http custom");
        assert_eq!(
            store.status().unwrap().base_url.as_deref(),
            Some("http://127.0.0.1:11434/v1")
        );
        store
            .save("custom", "https://example.com/v1", "m", TEST_KEY)
            .expect("https custom");
        assert_eq!(
            store.status().unwrap().base_url.as_deref(),
            Some("https://example.com/v1")
        );

        let exact_key = "k".repeat(MAX_KEY_BYTES);
        store
            .save("ollama", "", "m", &exact_key)
            .expect("key length boundary");
        assert!(ring.snapshot().contains_key("ollama"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn metadata_is_owner_only_key_free_and_persistent() {
        let dir = temp_dir("metadata");
        let path = dir.join(METADATA_FILE);
        let ring = FakeKeyring::default();
        let first = ProviderKeys::new(Box::new(ring.clone()), path.clone());
        first
            .save(
                "openrouter",
                "https://openrouter.ai/api/v1",
                "deepseek/deepseek-chat",
                TEST_KEY,
            )
            .expect("save");

        let bytes = fs::read(&path).expect("metadata bytes");
        let text = String::from_utf8(bytes).expect("metadata utf8");
        assert!(!text.contains(TEST_KEY), "metadata contains key");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("metadata json");
        assert_eq!(parsed["service"], "openrouter");
        assert_eq!(parsed["base_url"], "https://openrouter.ai/api/v1");
        assert_eq!(parsed["model"], "deepseek/deepseek-chat");
        assert!(parsed.get("key").is_none());

        #[cfg(unix)]
        {
            let mode = fs::metadata(&path).expect("metadata stat").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "metadata must be owner-only");
        }

        // A fresh instance with an empty keyring still reports the same metadata.
        let second = ProviderKeys::new(Box::new(FakeKeyring::default()), path);
        let status = second.status().expect("status from new instance");
        assert!(status.configured);
        assert_eq!(status.service.as_deref(), Some("openrouter"));
        assert_eq!(status.model.as_deref(), Some("deepseek/deepseek-chat"));
        assert_eq!(
            status.base_url.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyring_failure_leaves_no_metadata() {
        let dir = temp_dir("failure");
        let path = dir.join(METADATA_FILE);
        let store = ProviderKeys::new(Box::new(FailingKeyring), path.clone());
        assert_eq!(
            store.save("openai", "", "gpt-4o", TEST_KEY).unwrap_err(),
            ERR_KEYRING_STORE
        );
        assert!(!path.exists(), "metadata written despite keyring failure");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_key_requires_configuration() {
        let dir = temp_dir("unconfigured");
        let store = ProviderKeys::new(Box::new(FakeKeyring::default()), dir.join(METADATA_FILE));
        assert_eq!(store.load_key().unwrap_err(), ERR_NOT_CONFIGURED);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_never_echo_key_material() {
        let dir = temp_dir("noecho");
        let ring = SecretTool::with_path(dir.join("missing-secret-tool"));
        let errors = [
            ring.store("openai", TEST_KEY).unwrap_err(),
            ring.load("openai").unwrap_err(),
            ring.clear("openai").unwrap_err(),
        ];
        for error in errors {
            assert!(!error.contains(TEST_KEY), "error echoed key");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn write_metadata(path: &Path, body: &str) {
        fs::write(path, body).expect("write metadata fixture");
    }

    #[test]
    fn admission_access_carries_validated_parts_and_one_wrapped_secret() {
        let dir = temp_dir("admission-access");
        let path = dir.join(METADATA_FILE);
        let ring = FakeKeyring::default();
        let store = ProviderKeys::new(Box::new(ring.clone()), path.clone());
        store.save("openai", "", "gpt-4o", TEST_KEY).expect("save");

        let access = store.load_admission_access().expect("admission access");
        assert_eq!(access.service(), "openai");
        assert_eq!(access.base_url(), "https://api.openai.com/v1");
        assert_eq!(access.model(), "gpt-4o");
        assert_eq!(access.provider_key().exposing(), TEST_KEY);
        let adapter = UserKeyAdapter::new(access);
        assert_eq!(adapter.provider_key().exposing(), TEST_KEY);
        let access = adapter.into_access();
        assert_eq!(access.provider_key().exposing(), TEST_KEY);
        assert_eq!(
            ring.snapshot().get("openai").map(String::as_str),
            Some(TEST_KEY)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn admission_access_refuses_unknown_or_malformed_metadata() {
        for (tag, body) in [
            ("unknown-service", r#"{"service":"bogus","base_url":"https://x/v1","model":"m"}"#),
            ("missing-service", r#"{"base_url":"https://x/v1","model":"m"}"#),
            ("missing-url", r#"{"service":"openai","model":"m"}"#),
            (
                "bad-url",
                r#"{"service":"openai","base_url":"http://example.test/v1","model":"m"}"#,
            ),
            ("missing-model", r#"{"service":"openai","base_url":"https://x/v1"}"#),
        ] {
            let dir = temp_dir(tag);
            let path = dir.join(METADATA_FILE);
            let store = ProviderKeys::new(Box::new(FakeKeyring::default()), path.clone());
            write_metadata(&path, body);
            let error = store.load_admission_access().err().expect("admission refusal");
            assert!(!error.contains(TEST_KEY), "{tag} echoed key");
            assert!(store.admission_metadata().is_err(), "{tag} metadata accepted");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn admission_access_refuses_absent_key_and_keyring_failure() {
        let dir = temp_dir("admission-key-errors");
        let path = dir.join(METADATA_FILE);
        let empty = ProviderKeys::new(Box::new(FakeKeyring::default()), path.clone());
        write_metadata(&path, r#"{"service":"openai","base_url":"https://x/v1","model":"m"}"#);
        assert_eq!(
            empty
                .load_admission_access()
                .err()
                .expect("absent key must refuse"),
            ERR_KEYRING_LOAD
        );

        let failing = ProviderKeys::new(Box::new(FailingLoadKeyring), path.clone());
        assert_eq!(
            failing
                .load_admission_access()
                .err()
                .expect("keyring error must refuse"),
            ERR_KEYRING_LOAD
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_keys_clones_share_the_keyring_without_copying_the_key() {
        let dir = temp_dir("shared-state");
        let path = dir.join(METADATA_FILE);
        let ring = FakeKeyring::default();
        let first = ProviderKeys::new(Box::new(ring.clone()), path);
        first.save("openai", "", "gpt-4o", TEST_KEY).expect("save");
        let clone = first.clone();
        assert_eq!(clone.load_admission_access().unwrap().provider_key().exposing(), TEST_KEY);
        clone.forget().expect("forget via clone");
        assert!(ring.snapshot().is_empty(), "cloned state did not share keyring");
        assert!(first.status().expect("status").base_url.is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
