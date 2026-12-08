//! Headless Linux supervisor for the KELP local sidecar (v1 channel).
//!
//! This module owns a child process exactly as described by
//! `docs/LOCAL_SUPERVISOR.md`: a trusted absolute Python interpreter is
//! launched with `-I -B -m chat.local_serve`, its fd 0 is one end of a private
//! `AF_UNIX`/`SOCK_STREAM` socketpair, and the parent writes one bounded config
//! frame and reads one bounded ready/error frame. Stdout and stderr are
//! discarded; the status frame is the only readiness signal.
//!
//! Secrets are passed only inside the config frame. They never appear on the
//! command line, in the child environment, or in an error/debug string. The
//! process environment is cleared and rebuilt from a fixed nonsecret allowlist
//! plus the required local state root.
//!
//! The ordinary profile serializes one plain `Vec<u8>` from serde-owned
//! values. The qualification profile instead borrows the exact v1 keys,
//! secrets, and nonce into one bounded, preallocated
//! [`zeroize::Zeroizing<Vec<u8>>`] so no owned plaintext intermediate exists
//! and the frame is wiped when its local drops after the handshake, on success
//! or error. This is a custody/ownership property only: it is not a claim
//! about kernel, C, or Python copies, core dumps, or swap.
//!
//! One additional profile exists behind the private `local-qualification`
//! opt-in (Linux x86-64 and `bundled-runtime` together): the gated
//! `Supervisor::spawn_qualification` keeps the same `env_clear`, the same
//! `-I -B -m chat.local_serve` arguments, the same fd-0 JSON v1 frame, and the
//! same bounded shutdown, and adds exactly one fixed, nonsecret marker
//! (`KELP_QUALIFICATION_TEXT_LIMITS=1`) that the Python fd-0 entry reads from
//! its own environment. That profile refuses, before any state directory or
//! child exists, unless its settings already carry the frozen model alias, the
//! canonical literal loopback endpoint, and a 64-byte lowercase hex provider
//! credential. Those are structural restrictions on the launch shape, not
//! evidence of entitlement, and the marker is never inferred from the alias or
//! forwarded from the supervisor's ambient environment. Unlike the ordinary
//! profile, the qualification profile never creates or repairs the state root:
//! the caller supplies the already descriptor-checked private leaf, and a
//! missing, non-directory, wrong-owner, or non-`0700` leaf is refused without
//! mutation.
//!
//! The module is compiled only for Linux tests in this stage; no desktop
//! entrypoint is bound to it.

use std::fmt;
use std::fs::{DirBuilder, File, Metadata};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::de::{self, Visitor};
use serde::Deserialize;
// The ordinary owned builder (and its serde test projection) is compiled out
// of the non-test qualification binary; the qualification frame borrows its
// values directly instead.
#[cfg(any(
    test,
    not(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))
))]
use serde_json::{Map, Value};

/// Frozen protocol version carried by both frame types.
pub const PROTOCOL_VERSION: u32 = 1;
/// Upper bound for the single config frame payload.
pub const CONFIG_MAX_BYTES: usize = 65_536;
/// Upper bound for one ready/error status frame payload.
pub const STATUS_MAX_BYTES: usize = 4_096;
/// Upper bound for one secret value.
pub const SECRET_MAX_BYTES: usize = 1_024;
/// Absolute handshake deadline shared by the config write and status read.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded wait for a cooperative child exit before `kill` + `wait`.
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

const LOOPBACK_HOST: &str = "127.0.0.1";
/// Owner-only mode for a state root the supervisor creates. Existing roots
/// must already have exactly this mode; the supervisor never chmods them.
const STATE_DIR_MODE: u32 = 0o700;
/// The frozen fd-0 entrypoint arguments. Both launch profiles use exactly this
/// list; the qualification profile changes only the environment marker.
const SIDECAR_ARGS: [&str; 4] = ["-I", "-B", "-m", "chat.local_serve"];

/// Which launch profile a supervisor spawn uses.
///
/// This is a module-private typed argument, never a public settings field, and
/// it is never inferred from the provider alias, the endpoint, or the ambient
/// environment. Callers select the ordinary profile through
/// [`Supervisor::spawn`] and the qualification profile only through the gated
/// `Supervisor::spawn_qualification`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchProfile {
    /// The ordinary Local sidecar: exactly the nonsecret allowlist.
    ///
    /// The non-test qualification-only binary compiles out every constructor
    /// for this variant; the typed value is kept only because a match on it is
    /// part of the shared profile helpers.
    #[allow(dead_code)]
    Ordinary,
    /// The explicit qualification variant: the allowlist plus one fixed,
    /// nonsecret marker.
    #[cfg(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))]
    Qualification,
}

impl LaunchProfile {
    /// The single nonsecret marker this profile may add, if any.
    fn qualification_marker(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Ordinary => None,
            #[cfg(all(
                feature = "local-qualification",
                feature = "bundled-runtime",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            Self::Qualification => Some((
                qualification_launch::MARKER_NAME,
                qualification_launch::MARKER_VALUE,
            )),
        }
    }
}

/// Everything the supervisor needs to launch and configure one sidecar.
///
/// Deliberately not `Debug`: it holds credentials. Secrets travel only in the
/// one fd-0 config frame.
pub struct SupervisorSettings<'a> {
    /// Trusted absolute interpreter path.
    pub python: &'a Path,
    /// Absolute, non-root state root. It becomes the child cwd and
    /// `KELP_LOCAL_STATE_DIR`.
    pub state_dir: &'a Path,
    /// Nonsecret provider endpoint copied only when non-empty.
    pub provider_base_url: Option<&'a str>,
    /// Nonsecret model name copied only when non-empty.
    pub primary_model: Option<&'a str>,
    /// Required `KELP_PROVIDER_API_KEY` frame secret. The owner, CSRF, and
    /// session credentials are minted in Rust per launch.
    pub provider_api_key: &'a str,
    /// Absolute deadline covering the config write and status read.
    pub handshake_timeout: Duration,
    /// Bounded EOF wait before a forced kill.
    pub shutdown_timeout: Duration,
}

impl<'a> SupervisorSettings<'a> {
    pub fn new(python: &'a Path, state_dir: &'a Path, provider_api_key: &'a str) -> Self {
        Self {
            python,
            state_dir,
            provider_base_url: None,
            primary_model: None,
            provider_api_key,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }
}

/// Per-launch credentials minted from OS entropy and retained for the next
/// Local bridge slice.
///
/// Deliberately not `Debug`/`Display`: access requires explicit accessors.
pub struct LocalCredentials {
    owner_token: String,
    csrf_token: String,
    session_secret: String,
}

impl LocalCredentials {
    fn generate() -> Result<Self, SupervisorError> {
        Ok(Self {
            owner_token: random_hex::<32>()?,
            csrf_token: random_hex::<16>()?,
            session_secret: random_hex::<32>()?,
        })
    }

    pub fn owner_token(&self) -> &str {
        &self.owner_token
    }

    pub fn csrf_token(&self) -> &str {
        &self.csrf_token
    }

    pub fn session_secret(&self) -> &str {
        &self.session_secret
    }
}

/// The loopback endpoint reported by a validated ready frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalEndpoint {
    port: u16,
}

impl LocalEndpoint {
    pub fn host(self) -> &'static str {
        LOOPBACK_HOST
    }

    pub fn port(self) -> u16 {
        self.port
    }

    pub fn origin(self) -> String {
        format!("http://{LOOPBACK_HOST}:{}", self.port)
    }
}

/// How the child ended when the supervisor last stopped it.
///
/// `forced` distinguishes an unforced EOF exit (including a nonzero
/// application exit or an external signal) from the bounded-wait fallback that
/// sends `SIGKILL`. [`Self::clean_exit`] is the stricter success check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShutdownOutcome {
    code: Option<i32>,
    signal: Option<i32>,
    forced: bool,
}

impl ShutdownOutcome {
    fn from_status(status: ExitStatus, forced: bool) -> Self {
        Self {
            code: status.code(),
            signal: status.signal(),
            forced,
        }
    }

    /// A clean sidecar exit: the child returned code 0 on its own, without a
    /// terminating signal and without the bounded-wait `SIGKILL` fallback.
    ///
    /// A nonzero application exit or an external signal is still an
    /// unforced exit, so [`Self::forced`], [`Self::code`], and
    /// [`Self::signal`] stay independent of this check.
    pub fn clean_exit(self) -> bool {
        !self.forced && self.code == Some(0) && self.signal.is_none()
    }

    pub fn forced(self) -> bool {
        self.forced
    }

    pub fn code(self) -> Option<i32> {
        self.code
    }

    pub fn signal(self) -> Option<i32> {
        self.signal
    }
}

/// Fixed sidecar error codes, mirroring the frozen v1 set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidecarCode {
    BadFrame,
    BadLength,
    DuplicateKey,
    InheritedSecret,
    InternalError,
    InvalidConfig,
    InvalidJson,
    InvalidNonce,
    InvalidSecret,
    InvalidStateDir,
    InvalidUtf8,
    MissingSecret,
    OversizeSecret,
    StartupFailed,
    Timeout,
    UnknownKey,
    UnknownSecret,
    UnsupportedInheritedConfig,
}

impl SidecarCode {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "bad_frame" => Self::BadFrame,
            "bad_length" => Self::BadLength,
            "duplicate_key" => Self::DuplicateKey,
            "inherited_secret" => Self::InheritedSecret,
            "internal_error" => Self::InternalError,
            "invalid_config" => Self::InvalidConfig,
            "invalid_json" => Self::InvalidJson,
            "invalid_nonce" => Self::InvalidNonce,
            "invalid_secret" => Self::InvalidSecret,
            "invalid_state_dir" => Self::InvalidStateDir,
            "invalid_utf8" => Self::InvalidUtf8,
            "missing_secret" => Self::MissingSecret,
            "oversize_secret" => Self::OversizeSecret,
            "startup_failed" => Self::StartupFailed,
            "timeout" => Self::Timeout,
            "unknown_key" => Self::UnknownKey,
            "unknown_secret" => Self::UnknownSecret,
            "unsupported_inherited_config" => Self::UnsupportedInheritedConfig,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadFrame => "bad_frame",
            Self::BadLength => "bad_length",
            Self::DuplicateKey => "duplicate_key",
            Self::InheritedSecret => "inherited_secret",
            Self::InternalError => "internal_error",
            Self::InvalidConfig => "invalid_config",
            Self::InvalidJson => "invalid_json",
            Self::InvalidNonce => "invalid_nonce",
            Self::InvalidSecret => "invalid_secret",
            Self::InvalidStateDir => "invalid_state_dir",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::MissingSecret => "missing_secret",
            Self::OversizeSecret => "oversize_secret",
            Self::StartupFailed => "startup_failed",
            Self::Timeout => "timeout",
            Self::UnknownKey => "unknown_key",
            Self::UnknownSecret => "unknown_secret",
            Self::UnsupportedInheritedConfig => "unsupported_inherited_config",
        }
    }
}

impl fmt::Display for SidecarCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Safe, fixed supervisor failures. No variant carries frame contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorError {
    InvalidSettings(&'static str),
    EntropyUnavailable,
    Spawn(io::ErrorKind),
    Io(io::ErrorKind),
    ConfigTooLarge,
    Timeout,
    ChannelClosed,
    BadStatusLength,
    InvalidStatusUtf8,
    InvalidStatusJson,
    MalformedStatus,
    NonceMismatch,
    HostNotLoopback,
    PortOutOfRange,
    UnknownErrorCode,
    Sidecar(SidecarCode),
}

impl fmt::Display for SupervisorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSettings(reason) => {
                write!(formatter, "invalid supervisor settings: {reason}")
            }
            Self::EntropyUnavailable => formatter.write_str("cannot read OS entropy"),
            Self::Spawn(kind) => write!(formatter, "cannot spawn sidecar: {kind:?}"),
            Self::Io(kind) => write!(formatter, "supervisor I/O error: {kind:?}"),
            Self::ConfigTooLarge => formatter.write_str("config frame exceeds its bound"),
            Self::Timeout => formatter.write_str("sidecar handshake timed out"),
            Self::ChannelClosed => formatter.write_str("sidecar channel closed before readiness"),
            Self::BadStatusLength => formatter.write_str("status frame has an invalid length"),
            Self::InvalidStatusUtf8 => formatter.write_str("status frame is not valid UTF-8"),
            Self::InvalidStatusJson => formatter.write_str("status frame is not valid JSON"),
            Self::MalformedStatus => formatter.write_str("status frame does not match v1"),
            Self::NonceMismatch => formatter.write_str("status nonce does not match"),
            Self::HostNotLoopback => formatter.write_str("sidecar endpoint is not loopback"),
            Self::PortOutOfRange => formatter.write_str("sidecar port is not 1..=65535"),
            Self::UnknownErrorCode => formatter.write_str("sidecar reported an unknown code"),
            Self::Sidecar(code) => write!(formatter, "sidecar reported {}", code.as_str()),
        }
    }
}

impl std::error::Error for SupervisorError {}

/// A ready sidecar and its owned child process.
pub struct Supervisor {
    guard: ChildGuard,
    endpoint: LocalEndpoint,
    credentials: LocalCredentials,
}

impl Supervisor {
    /// Launch the production command and complete the v1 handshake.
    ///
    /// Present for the default, `local-dev`, ordinary bundled, and all test
    /// builds. The non-test qualification-only binary has no ordinary launch;
    /// see the fixed refusal in the cfg'd companion impl below.
    #[cfg(not(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64",
        not(test)
    )))]
    pub fn spawn(settings: &SupervisorSettings<'_>) -> Result<Self, SupervisorError> {
        spawn_command_with_profile(
            settings,
            sidecar_command(settings.python),
            LaunchProfile::Ordinary,
        )
    }

    pub fn endpoint(&self) -> LocalEndpoint {
        self.endpoint
    }

    /// Owner, CSRF, and session credentials minted for this launch. The next
    /// Local bridge slice consumes them; no caller/UI supplies them.
    pub fn credentials(&self) -> &LocalCredentials {
        &self.credentials
    }

    /// Exit details from the last [`Self::shutdown`] or drop.
    pub fn shutdown_outcome(&self) -> Option<ShutdownOutcome> {
        self.guard.last_shutdown
    }

    /// Close the channel (normal EOF), wait a bounded interval, then kill and
    /// reap. Idempotent; [`Drop`] calls the same path.
    pub fn shutdown(&mut self) -> Result<(), SupervisorError> {
        self.guard.terminate()
    }
}

/// Non-test qualification-only gate: the ordinary launch is not available.
///
/// `local_runtime::start_with_settings` still type-checks in this feature build
/// even though no live path reaches it (the bundled non-test branch refuses
/// before spawning and the `local-dev` entrypoint is not compiled). Removing
/// this associated function outright would therefore fail the crate build on
/// that frozen call site, so the exact cfg keeps a fixed, pre-validation
/// refusal instead of an ordinary launch. It returns before settings
/// validation, state-root inspection, entropy, or any child spawn.
#[cfg(all(
    feature = "local-qualification",
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64",
    not(test)
))]
impl Supervisor {
    #[allow(dead_code)]
    pub fn spawn(_settings: &SupervisorSettings<'_>) -> Result<Self, SupervisorError> {
        Err(SupervisorError::InvalidSettings(
            "ordinary launch is not compiled into the qualification build",
        ))
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.guard.terminate();
    }
}

/// The explicit qualification launch variant.
///
/// Compiled only for Linux x86-64 with both `bundled-runtime` and the private
/// `local-qualification` opt-in, exactly like the frozen qualification module
/// it reads its alias from. Ordinary [`Supervisor::spawn`] never selects this
/// profile, and nothing here is inferred from an alias or an ambient variable.
#[cfg(all(
    feature = "local-qualification",
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
))]
impl Supervisor {
    /// Launch the qualification-only sidecar variant and complete the v1
    /// handshake.
    ///
    /// The settings must already carry the exact frozen
    /// [`crate::local_qualification::MODEL_ALIAS`], the canonical literal
    /// endpoint `http://127.0.0.1:<nonzero port>/v1`, and a 64-byte lowercase
    /// hex provider credential. The future sole caller copies those exact
    /// values from the same `PreparedBridge` launch. These checks are
    /// structural and restrict-only: they bound the launch shape, and they are
    /// not proof of eligibility, entitlement, or a live grant.
    ///
    /// Refusal is the fixed, content-free [`SupervisorError::InvalidSettings`]
    /// and happens before the state directory is inspected or any child is
    /// spawned. The state root must already exist as a real directory owned by
    /// the effective UID with exactly `0700` permissions; the qualification
    /// profile never creates, chmods, or repairs it. The leaf is then opened
    /// with no-follow directory flags and compared with its `lstat` identity
    /// immediately before the spawn. On success the environment is cleared
    /// exactly as for the ordinary profile and gains only the fixed nonsecret
    /// `KELP_QUALIFICATION_TEXT_LIMITS=1` marker; the provider credential still
    /// travels only inside the fd-0 config frame, never on argv or in the
    /// environment.
    pub fn spawn_qualification(settings: &SupervisorSettings<'_>) -> Result<Self, SupervisorError> {
        spawn_command_with_profile(
            settings,
            sidecar_command(settings.python),
            LaunchProfile::Qualification,
        )
    }
}

/// Build the frozen fd-0 entry command for one interpreter.
///
/// Never canonicalize the interpreter: a virtualenv launcher is commonly a
/// symlink, and resolving it would drop the venv's `sys.prefix`, making
/// `-I -m chat.local_serve` miss the wheel.
fn sidecar_command(python: &Path) -> Command {
    let mut command = Command::new(python);
    command.args(SIDECAR_ARGS);
    command
}

struct ChildGuard {
    child: Option<Child>,
    channel: Option<UnixStream>,
    shutdown_timeout: Duration,
    last_shutdown: Option<ShutdownOutcome>,
}

impl ChildGuard {
    fn handshake(
        &mut self,
        config: &[u8],
        nonce: &str,
        timeout: Duration,
    ) -> Result<LocalEndpoint, SupervisorError> {
        let channel = self
            .channel
            .as_mut()
            .ok_or(SupervisorError::ChannelClosed)?;
        exchange(channel, config, nonce, timeout)
    }

    fn terminate(&mut self) -> Result<(), SupervisorError> {
        // Closing the parent end is the child's normal EOF shutdown request.
        self.channel.take();

        let Some(mut child) = self.child.take() else {
            return Ok(());
        };

        let deadline = Instant::now()
            .checked_add(self.shutdown_timeout)
            .unwrap_or_else(Instant::now);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.last_shutdown = Some(ShutdownOutcome::from_status(status, false));
                    return Ok(());
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    if let Ok(status) = child.wait() {
                        self.last_shutdown = Some(ShutdownOutcome::from_status(status, true));
                    }
                    return Err(SupervisorError::Io(error.kind()));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
        }

        let _ = child.kill();
        let status = child
            .wait()
            .map_err(|error| SupervisorError::Io(error.kind()))?;
        self.last_shutdown = Some(ShutdownOutcome::from_status(status, true));
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

fn validate_settings(settings: &SupervisorSettings<'_>) -> Result<(), SupervisorError> {
    if !settings.python.is_absolute() {
        return Err(SupervisorError::InvalidSettings(
            "python interpreter must be an absolute path",
        ));
    }
    if !settings.state_dir.is_absolute() || settings.state_dir == Path::new("/") {
        return Err(SupervisorError::InvalidSettings(
            "state directory must be absolute and not the filesystem root",
        ));
    }
    if settings
        .state_dir
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(SupervisorError::InvalidSettings(
            "state directory must not contain parent traversal",
        ));
    }
    if settings.handshake_timeout.is_zero() {
        return Err(SupervisorError::InvalidSettings(
            "handshake timeout must be positive",
        ));
    }
    if settings.shutdown_timeout.is_zero() {
        return Err(SupervisorError::InvalidSettings(
            "shutdown timeout must be positive",
        ));
    }

    validate_secret(settings.provider_api_key)?;
    Ok(())
}

/// Resolve, validate, and (when absent) create the private state root.
///
/// An existing root is never repaired or chmodded in place: it must already be
/// a real directory with exactly mode `0700`, otherwise the launch fails
/// closed before any child is spawned.
fn prepare_state_dir(path: &Path) -> Result<(), SupervisorError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(SupervisorError::InvalidSettings(
                    "state directory must not be a symlink",
                ));
            }
            let resolved =
                std::fs::canonicalize(path).map_err(|error| SupervisorError::Io(error.kind()))?;
            reject_root_state_dir(&resolved)?;
            return ensure_private_state_dir(&metadata);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(SupervisorError::Io(error.kind())),
    }

    // The leaf is absent. Resolve the nearest existing ancestor before
    // creating anything, so a parent symlink to `/` cannot redirect creation
    // outside the caller's tree.
    let ancestor = nearest_existing_ancestor(path)?;
    let resolved_ancestor =
        std::fs::canonicalize(&ancestor).map_err(|error| SupervisorError::Io(error.kind()))?;
    if resolved_ancestor == Path::new("/") {
        return Err(SupervisorError::InvalidSettings(
            "state directory would be created directly under the filesystem root",
        ));
    }

    DirBuilder::new()
        .recursive(true)
        .mode(STATE_DIR_MODE)
        .create(path)
        .map_err(|error| SupervisorError::Io(error.kind()))?;

    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| SupervisorError::Io(error.kind()))?;
    if metadata.file_type().is_symlink() {
        return Err(SupervisorError::InvalidSettings(
            "state directory must not be a symlink",
        ));
    }
    let resolved =
        std::fs::canonicalize(path).map_err(|error| SupervisorError::Io(error.kind()))?;
    reject_root_state_dir(&resolved)?;
    ensure_private_state_dir(&metadata)
}

/// Select the state-root policy for one launch profile.
///
/// The ordinary profile keeps byte-for-byte the existing resolve/create helper.
/// The qualification profile never calls it: the already descriptor-checked
/// leaf must be present and private before the supervisor may hand it to the
/// child, and a missing or changed leaf is a fixed refusal.
fn prepare_state_dir_for_profile(
    path: &Path,
    profile: LaunchProfile,
) -> Result<(), SupervisorError> {
    #[cfg(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))]
    if profile == LaunchProfile::Qualification {
        return qualification_launch::prepare_existing_state_dir(path);
    }
    let _ = profile;
    prepare_state_dir(path)
}

fn nearest_existing_ancestor(path: &Path) -> Result<PathBuf, SupervisorError> {
    let mut candidate = path.parent();
    while let Some(ancestor) = candidate {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => return Ok(ancestor.to_path_buf()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                candidate = ancestor.parent();
            }
            Err(error) => return Err(SupervisorError::Io(error.kind())),
        }
    }
    Err(SupervisorError::InvalidSettings(
        "state directory has no existing ancestor",
    ))
}

fn reject_root_state_dir(resolved: &Path) -> Result<(), SupervisorError> {
    if resolved == Path::new("/") {
        return Err(SupervisorError::InvalidSettings(
            "state directory must not resolve to the filesystem root",
        ));
    }
    Ok(())
}

fn ensure_private_state_dir(metadata: &Metadata) -> Result<(), SupervisorError> {
    if !metadata.is_dir() {
        return Err(SupervisorError::InvalidSettings(
            "state directory must be a directory",
        ));
    }
    if metadata.mode() & 0o7777 != STATE_DIR_MODE {
        return Err(SupervisorError::InvalidSettings(
            "state directory must have private 0700 permissions",
        ));
    }
    Ok(())
}

fn validate_secret(value: &str) -> Result<(), SupervisorError> {
    if value.is_empty() {
        return Err(SupervisorError::InvalidSettings("secret must not be empty"));
    }
    if value.len() > SECRET_MAX_BYTES {
        return Err(SupervisorError::InvalidSettings(
            "secret exceeds 1024 bytes",
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(SupervisorError::InvalidSettings(
            "secret contains control characters",
        ));
    }
    Ok(())
}

/// Qualification-only launch literals and structural restrictions.
///
/// Compiled only for Linux x86-64 with both `bundled-runtime` and the private
/// `local-qualification` opt-in. The module reads no environment, performs no
/// I/O, and holds no secret: it only compares caller-supplied settings against
/// fixed shapes, so the qualification profile cannot be selected implicitly or
/// launched with a broader alias, endpoint, or credential than the exact one a
/// future bridge launch supplies.
#[cfg(all(
    feature = "local-qualification",
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
))]
mod qualification_launch {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::Path;

    use super::{SupervisorError, SupervisorSettings, STATE_DIR_MODE};

    /// Permission and special bits compared for an exact private mode.
    const MODE_MASK: u32 = 0o7777;

    /// Nonsecret marker the Python fd-0 entry reads from its own process
    /// environment. It is set only by the explicitly selected qualification
    /// profile, after `env_clear`.
    pub(super) const MARKER_NAME: &str = "KELP_QUALIFICATION_TEXT_LIMITS";
    /// The only marker value the Python fd-0 entry accepts as an opt-in.
    pub(super) const MARKER_VALUE: &str = "1";

    /// Exact frozen endpoint prefix.
    const ENDPOINT_PREFIX: &str = "http://127.0.0.1:";
    /// Exact frozen endpoint path.
    const ENDPOINT_SUFFIX: &str = "/v1";
    /// Exact provider credential length in bytes.
    const CREDENTIAL_HEX_BYTES: usize = 64;

    /// Restrict-only structural checks for the qualification profile.
    ///
    /// All three settings must match exactly; nothing is trimmed, normalized,
    /// or lower-cased. Every refusal is a fixed, content-free
    /// [`SupervisorError::InvalidSettings`] that never echoes a caller value.
    pub(super) fn validate(settings: &SupervisorSettings<'_>) -> Result<(), SupervisorError> {
        if settings.primary_model != Some(crate::local_qualification::MODEL_ALIAS) {
            return Err(SupervisorError::InvalidSettings(
                "qualification launch requires the frozen model alias",
            ));
        }
        match settings.provider_base_url {
            Some(endpoint) if is_endpoint(endpoint) => {}
            _ => {
                return Err(SupervisorError::InvalidSettings(
                    "qualification launch requires the frozen loopback endpoint",
                ))
            }
        }
        if !is_credential(settings.provider_api_key) {
            return Err(SupervisorError::InvalidSettings(
                "qualification launch requires a 64-byte lowercase hex credential",
            ));
        }
        Ok(())
    }

    /// Exactly `http://127.0.0.1:<nonzero canonical u16>/v1`.
    ///
    /// Canonical means plain ASCII decimal with no leading zero, no sign, no
    /// whitespace, no scheme or authority variant, and no trailing bytes.
    pub(super) fn is_endpoint(value: &str) -> bool {
        let Some(port) = value
            .strip_prefix(ENDPOINT_PREFIX)
            .and_then(|rest| rest.strip_suffix(ENDPOINT_SUFFIX))
        else {
            return false;
        };
        is_canonical_port(port)
    }

    fn is_canonical_port(port: &str) -> bool {
        if port.is_empty() || port.len() > 5 || port.starts_with('0') {
            return false;
        }
        if !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        matches!(port.parse::<u16>(), Ok(port) if port != 0)
    }

    /// Exactly 64 lowercase hexadecimal bytes.
    pub(super) fn is_credential(value: &str) -> bool {
        value.len() == CREDENTIAL_HEX_BYTES
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    /// Require the qualification state leaf to already exist as a private,
    /// current-user-owned real directory.
    ///
    /// This is deliberately not [`super::prepare_state_dir`]: it never creates,
    /// chmods, or repairs anything, and it never adopts a missing path. The
    /// caller passes the path returned immediately before handoff by the
    /// descriptor-pinned `ReadyLaunch`; the leaf must still be present. After
    /// an `lstat` shape check, the leaf is opened with `O_DIRECTORY |
    /// O_NOFOLLOW | O_CLOEXEC` and the opened identity is compared with the
    /// `lstat` identity, so a final-component symlink or substitution is
    /// refused. Only the path string crosses to the child; this is not an
    /// atomic handoff and makes no same-UID confinement claim.
    pub(super) fn prepare_existing_state_dir(path: &Path) -> Result<(), SupervisorError> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SupervisorError::InvalidSettings(
                    "qualification state directory must already exist",
                ))
            }
            Err(error) => return Err(SupervisorError::Io(error.kind())),
        };
        if metadata.file_type().is_symlink() {
            return Err(SupervisorError::InvalidSettings(
                "qualification state directory must not be a symlink",
            ));
        }
        if !metadata.is_dir() {
            return Err(SupervisorError::InvalidSettings(
                "qualification state directory must be a directory",
            ));
        }
        if metadata.mode() & MODE_MASK != STATE_DIR_MODE {
            return Err(SupervisorError::InvalidSettings(
                "qualification state directory must already have private 0700 permissions",
            ));
        }
        // `geteuid` is safe: libc exposes the process effective UID without
        // touching any pointer or process state.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(SupervisorError::InvalidSettings(
                "qualification state directory must be owned by the current user",
            ));
        }

        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|error| SupervisorError::Io(error.kind()))?;
        let opened = opened
            .metadata()
            .map_err(|error| SupervisorError::Io(error.kind()))?;
        if !opened.is_dir()
            || opened.dev() != metadata.dev()
            || opened.ino() != metadata.ino()
            || opened.uid() != metadata.uid()
            || opened.mode() & MODE_MASK != metadata.mode() & MODE_MASK
        {
            return Err(SupervisorError::InvalidSettings(
                "qualification state directory changed while it was validated",
            ));
        }
        Ok(())
    }
}

fn random_nonce() -> Result<String, SupervisorError> {
    random_hex::<16>()
}

fn random_hex<const N: usize>() -> Result<String, SupervisorError> {
    let mut bytes = [0_u8; N];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|_| SupervisorError::EntropyUnavailable)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut value = String::with_capacity(N * 2);
    for byte in bytes {
        value.push(HEX[(byte >> 4) as usize] as char);
        value.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(value)
}

/// Qualification-only borrowed v1 frame serialization.
///
/// Compiled only for the private qualification gate. The serializer walks the
/// exact v1 keys, the borrowed provider/owner/CSRF/session secrets, and the
/// nonce directly into one preallocated [`zeroize::Zeroizing<Vec<u8>>`]; no
/// `serde_json::Value`, owned `String`, or intermediate plaintext buffer is
/// created. The bound is computed from the borrowed strings before any byte is
/// written, and the writer enforces it on each append, so the buffer cannot
/// grow past [`CONFIG_MAX_BYTES`] and cannot reallocate while plaintext is
/// live.
///
/// This proves ownership/wipe-on-drop for this one Rust buffer only. The child
/// socket, kernel copies, the Python parser, core dumps, and swap are outside
/// this claim.
#[cfg(all(
    feature = "local-qualification",
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
))]
mod qualification_wire {
    use std::io::{self, Write};

    use serde::ser::{Serialize, SerializeMap, Serializer};
    use zeroize::Zeroizing;

    use super::{
        LocalCredentials, SupervisorError, SupervisorSettings, CONFIG_MAX_BYTES, PROTOCOL_VERSION,
    };

    const AUTH_TOKEN_KEY: &str = "KELP_AUTH_TOKEN";
    const PROVIDER_API_KEY_KEY: &str = "KELP_PROVIDER_API_KEY";
    const CSRF_TOKEN_KEY: &str = "KELP_CSRF_TOKEN";
    const SESSION_SECRET_KEY: &str = "KELP_SESSION_SECRET";

    /// Exact structural bytes for this key order, excluding the ten quote
    /// bytes that surround the five string values:
    /// `{"nonce":…,"secrets":{…},"type":"config","v":1}`.
    const WIRE_STRUCTURAL_BYTES: usize = 130;

    /// Wraps the one zeroizing output buffer and refuses any append that would
    /// exceed its precomputed bound.
    struct BoundedFrame {
        buffer: Zeroizing<Vec<u8>>,
        limit: usize,
    }

    impl BoundedFrame {
        fn with_capacity(limit: usize) -> Self {
            Self {
                buffer: Zeroizing::new(Vec::with_capacity(limit)),
                limit,
            }
        }

        fn into_inner(self) -> Zeroizing<Vec<u8>> {
            self.buffer
        }
    }

    fn bound_error() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "config frame bound")
    }

    impl Write for BoundedFrame {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let end = self
                .buffer
                .len()
                .checked_add(data.len())
                .ok_or_else(bound_error)?;
            if end > self.limit {
                return Err(bound_error());
            }
            // `with_capacity(limit)` and `end <= limit` mean this append
            // cannot reallocate while the plaintext is live.
            self.buffer.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct WireSecrets<'a> {
        credentials: &'a LocalCredentials,
        provider_api_key: &'a str,
    }

    impl Serialize for WireSecrets<'_> {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            // Insertion order is the BTreeMap order used by the ordinary
            // owned builder, so both paths emit byte-identical JSON.
            let mut secrets = serializer.serialize_map(Some(4))?;
            secrets.serialize_entry(AUTH_TOKEN_KEY, self.credentials.owner_token())?;
            secrets.serialize_entry(CSRF_TOKEN_KEY, self.credentials.csrf_token())?;
            secrets.serialize_entry(PROVIDER_API_KEY_KEY, self.provider_api_key)?;
            secrets.serialize_entry(SESSION_SECRET_KEY, self.credentials.session_secret())?;
            secrets.end()
        }
    }

    struct WireConfig<'a> {
        nonce: &'a str,
        credentials: &'a LocalCredentials,
        provider_api_key: &'a str,
    }

    impl Serialize for WireConfig<'_> {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            let mut root = serializer.serialize_map(Some(4))?;
            root.serialize_entry("nonce", self.nonce)?;
            root.serialize_entry(
                "secrets",
                &WireSecrets {
                    credentials: self.credentials,
                    provider_api_key: self.provider_api_key,
                },
            )?;
            root.serialize_entry("type", "config")?;
            root.serialize_entry("v", &PROTOCOL_VERSION)?;
            root.end()
        }
    }

    /// Conservative upper bound for any escape expansion, checked before the
    /// output allocation exists.
    fn wire_upper_bound(parts: &[&str]) -> Result<usize, SupervisorError> {
        let mut total = WIRE_STRUCTURAL_BYTES;
        for part in parts {
            let escaped = part
                .len()
                .checked_mul(6)
                .ok_or(SupervisorError::ConfigTooLarge)?;
            total = total
                .checked_add(escaped)
                .and_then(|value| value.checked_add(2))
                .ok_or(SupervisorError::ConfigTooLarge)?;
        }
        if total > CONFIG_MAX_BYTES {
            return Err(SupervisorError::ConfigTooLarge);
        }
        Ok(total)
    }

    /// Build the exact fd-0 v1 frame into one bounded zeroizing buffer.
    pub(super) fn build_config(
        settings: &SupervisorSettings<'_>,
        nonce: &str,
        credentials: &LocalCredentials,
    ) -> Result<Zeroizing<Vec<u8>>, SupervisorError> {
        let parts = [
            nonce,
            credentials.owner_token(),
            settings.provider_api_key,
            credentials.csrf_token(),
            credentials.session_secret(),
        ];
        let bound = wire_upper_bound(&parts)?;

        let mut writer = BoundedFrame::with_capacity(bound);
        serde_json::to_writer(
            &mut writer,
            &WireConfig {
                nonce,
                credentials,
                provider_api_key: settings.provider_api_key,
            },
        )
        .map_err(|_| SupervisorError::ConfigTooLarge)?;

        let bytes = writer.into_inner();
        if bytes.is_empty() || bytes.len() > CONFIG_MAX_BYTES {
            return Err(SupervisorError::ConfigTooLarge);
        }
        Ok(bytes)
    }
}

/// One fd-0 config frame selected explicitly by launch profile.
enum ConfigFrame {
    /// Ordinary owned serde frame; unchanged from the pre-qualification path.
    #[cfg(any(
        test,
        not(all(
            feature = "local-qualification",
            feature = "bundled-runtime",
            target_os = "linux",
            target_arch = "x86_64"
        ))
    ))]
    Ordinary(Vec<u8>),
    /// One bounded zeroizing qualification frame.
    #[cfg(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))]
    Qualification(zeroize::Zeroizing<Vec<u8>>),
}

impl ConfigFrame {
    fn as_bytes(&self) -> &[u8] {
        match self {
            #[cfg(any(
                test,
                not(all(
                    feature = "local-qualification",
                    feature = "bundled-runtime",
                    target_os = "linux",
                    target_arch = "x86_64"
                ))
            ))]
            Self::Ordinary(bytes) => bytes,
            #[cfg(all(
                feature = "local-qualification",
                feature = "bundled-runtime",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            Self::Qualification(bytes) => bytes.as_slice(),
        }
    }
}

/// Select the frozen ordinary builder or the qualification-only zeroizing
/// builder. The profile is a typed argument set by the caller; nothing here
/// infers it from an alias or the ambient environment.
fn build_config_for_profile(
    settings: &SupervisorSettings<'_>,
    nonce: &str,
    credentials: &LocalCredentials,
    profile: LaunchProfile,
) -> Result<ConfigFrame, SupervisorError> {
    #[cfg(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))]
    if profile == LaunchProfile::Qualification {
        return Ok(ConfigFrame::Qualification(
            qualification_wire::build_config(settings, nonce, credentials)?,
        ));
    }

    #[cfg(any(
        test,
        not(all(
            feature = "local-qualification",
            feature = "bundled-runtime",
            target_os = "linux",
            target_arch = "x86_64"
        ))
    ))]
    {
        let _ = profile;
        Ok(ConfigFrame::Ordinary(build_config(
            settings,
            nonce,
            credentials,
        )?))
    }

    #[cfg(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64",
        not(test)
    ))]
    {
        let _ = profile;
        Err(SupervisorError::InvalidSettings(
            "ordinary config is not compiled into the qualification build",
        ))
    }
}

#[cfg(any(
    test,
    not(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))
))]
fn build_config(
    settings: &SupervisorSettings<'_>,
    nonce: &str,
    credentials: &LocalCredentials,
) -> Result<Vec<u8>, SupervisorError> {
    let mut secrets = Map::new();
    secrets.insert(
        "KELP_AUTH_TOKEN".to_owned(),
        Value::String(credentials.owner_token.clone()),
    );
    secrets.insert(
        "KELP_PROVIDER_API_KEY".to_owned(),
        Value::String(settings.provider_api_key.to_owned()),
    );
    secrets.insert(
        "KELP_CSRF_TOKEN".to_owned(),
        Value::String(credentials.csrf_token.clone()),
    );
    secrets.insert(
        "KELP_SESSION_SECRET".to_owned(),
        Value::String(credentials.session_secret.clone()),
    );

    let mut root = Map::new();
    root.insert("v".to_owned(), Value::from(PROTOCOL_VERSION));
    root.insert("type".to_owned(), Value::String("config".to_owned()));
    root.insert("nonce".to_owned(), Value::String(nonce.to_owned()));
    root.insert("secrets".to_owned(), Value::Object(secrets));

    let bytes =
        serde_json::to_vec(&Value::Object(root)).map_err(|_| SupervisorError::ConfigTooLarge)?;
    if bytes.is_empty() || bytes.len() > CONFIG_MAX_BYTES {
        return Err(SupervisorError::ConfigTooLarge);
    }
    Ok(bytes)
}

/// Ordinary spawn entry used by the default supervisor and fixture tests.
///
/// Compiled out of the non-test qualification-only binary together with the
/// ordinary builder and `Supervisor::spawn`.
#[cfg(any(
    test,
    not(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))
))]
fn spawn_command(
    settings: &SupervisorSettings<'_>,
    command: Command,
) -> Result<Supervisor, SupervisorError> {
    spawn_command_with_profile(settings, command, LaunchProfile::Ordinary)
}

fn spawn_command_with_profile(
    settings: &SupervisorSettings<'_>,
    mut command: Command,
    profile: LaunchProfile,
) -> Result<Supervisor, SupervisorError> {
    validate_settings(settings)?;
    // Profile restrictions run before the state root is resolved or created
    // and before any child exists, so a rejected launch mutates nothing.
    #[cfg(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))]
    {
        if profile == LaunchProfile::Qualification {
            qualification_launch::validate(settings)?;
        }
    }
    prepare_state_dir_for_profile(settings.state_dir, profile)?;
    let credentials = LocalCredentials::generate()?;
    let nonce = random_nonce()?;
    // The qualification profile explicitly selects the borrowed, bounded
    // zeroizing buffer; the ordinary path keeps the unchanged owned builder.
    let config = build_config_for_profile(settings, &nonce, &credentials, profile)?;

    let (parent, child_end) =
        UnixStream::pair().map_err(|error| SupervisorError::Io(error.kind()))?;

    configure_environment(&mut command, settings, profile);
    command
        .stdin(Stdio::from(OwnedFd::from(child_end)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(settings.state_dir);

    let child = command
        .spawn()
        .map_err(|error| SupervisorError::Spawn(error.kind()))?;
    // The child owns fd 0 now; do not let `Command` outlive the spawn.
    drop(command);

    // Ownership exists before any handshake byte is written, so every failure
    // below closes the channel and reaps this child through `Drop`.
    let mut guard = ChildGuard {
        child: Some(child),
        channel: Some(parent),
        shutdown_timeout: settings.shutdown_timeout,
        last_shutdown: None,
    };
    // The frame (and, for qualification, its zeroizing buffer) stays alive
    // across the handshake and is wiped by `Drop` on this success path too.
    let endpoint = guard.handshake(config.as_bytes(), &nonce, settings.handshake_timeout)?;
    Ok(Supervisor {
        guard,
        endpoint,
        credentials,
    })
}

/// Clear the inherited environment and rebuild it from the fixed nonsecret
/// allowlist for the selected profile.
///
/// `env_clear` is unconditional and first, so no ambient variable - including
/// an ambient qualification marker - is ever forwarded. The qualification
/// profile appends exactly one fixed marker after the allowlist; the ordinary
/// profile appends nothing, even when its provider alias equals the frozen
/// qualification alias. Frame secrets never appear here.
fn configure_environment(
    command: &mut Command,
    settings: &SupervisorSettings<'_>,
    profile: LaunchProfile,
) {
    command
        .env_clear()
        .env("KELP_LOCAL_STATE_DIR", settings.state_dir);
    if let Some(value) = settings
        .provider_base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        command.env("KELP_PROVIDER_BASE_URL", value);
    }
    if let Some(value) = settings
        .primary_model
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        command.env("KELP_PRIMARY_MODEL", value);
    }
    if let Some((name, value)) = profile.qualification_marker() {
        command.env(name, value);
    }
}

fn exchange(
    channel: &mut UnixStream,
    config: &[u8],
    nonce: &str,
    timeout: Duration,
) -> Result<LocalEndpoint, SupervisorError> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(SupervisorError::Timeout)?;

    write_frame(channel, config, deadline)?;
    let payload = read_status_frame(channel, deadline)?;
    match parse_status(&payload, nonce)? {
        Status::Ready { port } => Ok(LocalEndpoint { port }),
        Status::Error(code) => Err(SupervisorError::Sidecar(code)),
    }
}

fn remaining(deadline: Instant) -> Result<Duration, SupervisorError> {
    let now = Instant::now();
    if now >= deadline {
        Err(SupervisorError::Timeout)
    } else {
        Ok(deadline - now)
    }
}

fn write_frame(
    channel: &mut UnixStream,
    payload: &[u8],
    deadline: Instant,
) -> Result<(), SupervisorError> {
    if payload.is_empty() || payload.len() > CONFIG_MAX_BYTES {
        return Err(SupervisorError::ConfigTooLarge);
    }
    let length = (payload.len() as u32).to_be_bytes();
    write_all(channel, &length, deadline)?;
    write_all(channel, payload, deadline)
}

fn write_all(
    channel: &mut UnixStream,
    mut data: &[u8],
    deadline: Instant,
) -> Result<(), SupervisorError> {
    while !data.is_empty() {
        let remaining = remaining(deadline)?;
        channel
            .set_write_timeout(Some(remaining))
            .map_err(|error| SupervisorError::Io(error.kind()))?;
        match channel.write(data) {
            Ok(0) => return Err(SupervisorError::ChannelClosed),
            Ok(written) => data = &data[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(SupervisorError::Timeout);
            }
            Err(error) => return Err(SupervisorError::Io(error.kind())),
        }
    }
    Ok(())
}

fn read_exact(
    channel: &mut UnixStream,
    buffer: &mut [u8],
    deadline: Instant,
) -> Result<(), SupervisorError> {
    let mut offset = 0;
    while offset < buffer.len() {
        let remaining = remaining(deadline)?;
        channel
            .set_read_timeout(Some(remaining))
            .map_err(|error| SupervisorError::Io(error.kind()))?;
        match channel.read(&mut buffer[offset..]) {
            Ok(0) => return Err(SupervisorError::ChannelClosed),
            Ok(read) => offset += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(SupervisorError::Timeout);
            }
            Err(error) => return Err(SupervisorError::Io(error.kind())),
        }
    }
    Ok(())
}

fn read_status_frame(
    channel: &mut UnixStream,
    deadline: Instant,
) -> Result<Vec<u8>, SupervisorError> {
    let mut header = [0_u8; 4];
    read_exact(channel, &mut header, deadline)?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > STATUS_MAX_BYTES {
        return Err(SupervisorError::BadStatusLength);
    }
    let mut payload = vec![0_u8; size];
    read_exact(channel, &mut payload, deadline)?;
    Ok(payload)
}

enum Status {
    Ready { port: u16 },
    Error(SidecarCode),
}

fn parse_status(payload: &[u8], expected_nonce: &str) -> Result<Status, SupervisorError> {
    let text = std::str::from_utf8(payload).map_err(|_| SupervisorError::InvalidStatusUtf8)?;
    // Serde's derived struct visitor also understands positional sequences;
    // v1 has only object-shaped status messages.
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    if trimmed.starts_with('[') {
        return Err(SupervisorError::MalformedStatus);
    }
    let raw: RawStatus = match serde_json::from_str(text) {
        Ok(raw) => raw,
        Err(error) if error.is_data() => return Err(SupervisorError::MalformedStatus),
        Err(_) => return Err(SupervisorError::InvalidStatusJson),
    };

    if raw.v != PROTOCOL_VERSION {
        return Err(SupervisorError::MalformedStatus);
    }

    match raw.kind.as_str() {
        "ready" => {
            if !matches!(raw.code, Field::Absent) {
                return Err(SupervisorError::MalformedStatus);
            }
            let nonce = match raw.nonce {
                Field::Value(nonce) => nonce,
                Field::Absent | Field::Null => return Err(SupervisorError::MalformedStatus),
            };
            if nonce != expected_nonce {
                return Err(SupervisorError::NonceMismatch);
            }
            let host = match raw.host {
                Field::Value(host) => host,
                Field::Absent | Field::Null => return Err(SupervisorError::MalformedStatus),
            };
            if host != LOOPBACK_HOST {
                return Err(SupervisorError::HostNotLoopback);
            }
            let port = match raw.port {
                Field::Value(port) => port,
                Field::Absent => return Err(SupervisorError::PortOutOfRange),
                Field::Null => return Err(SupervisorError::MalformedStatus),
            };
            if !(1..=u64::from(u16::MAX)).contains(&port) {
                return Err(SupervisorError::PortOutOfRange);
            }
            Ok(Status::Ready { port: port as u16 })
        }
        "error" => {
            if !matches!(raw.host, Field::Absent) || !matches!(raw.port, Field::Absent) {
                return Err(SupervisorError::MalformedStatus);
            }
            match raw.nonce {
                Field::Null => {}
                Field::Value(nonce) if nonce == expected_nonce => {}
                Field::Value(_) => return Err(SupervisorError::NonceMismatch),
                Field::Absent => return Err(SupervisorError::MalformedStatus),
            }
            let code = match raw.code {
                Field::Value(code) => code,
                Field::Absent | Field::Null => return Err(SupervisorError::MalformedStatus),
            };
            let code = SidecarCode::parse(&code).ok_or(SupervisorError::UnknownErrorCode)?;
            Ok(Status::Error(code))
        }
        _ => Err(SupervisorError::MalformedStatus),
    }
}

/// Strict typed fields for the two flat status messages. Serde's derive
/// rejects duplicate and unknown fields; wrong-variant fields are rejected
/// explicitly below. `nonce` is required, while [`Field`] distinguishes a
/// present `null` from a missing field so a wrong-variant null cannot be read
/// as absence.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStatus {
    v: u32,
    #[serde(rename = "type")]
    kind: String,
    nonce: Field<String>,
    #[serde(default)]
    host: Field<String>,
    #[serde(default)]
    port: Field<u64>,
    #[serde(default)]
    code: Field<String>,
}

/// Whether a status key was absent, explicitly `null`, or carried a value.
///
/// Serde's `Option` collapses absence and `null`; that would accept
/// `"code": null` in a ready frame and `"host": null`/`"port": null` in an
/// error frame. The derive only calls this implementation for a key that is
/// actually present, so `Absent` stays reserved for `#[serde(default)]`.
enum Field<T> {
    Absent,
    Null,
    Value(T),
}

impl<T> Default for Field<T> {
    fn default() -> Self {
        Self::Absent
    }
}

impl<'de> Deserialize<'de> for Field<String> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(StringFieldVisitor)
    }
}

struct StringFieldVisitor;

impl<'de> Visitor<'de> for StringFieldVisitor {
    type Value = Field<String>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("null or a string")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Field::Null)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Field::Value(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Field::Value(value))
    }
}

impl<'de> Deserialize<'de> for Field<u64> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(U64FieldVisitor)
    }
}

struct U64FieldVisitor;

impl<'de> Visitor<'de> for U64FieldVisitor {
    type Value = Field<u64>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("null or a non-negative integer")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Field::Null)
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Field::Value(value))
    }
}

#[cfg(test)]
mod tests;
