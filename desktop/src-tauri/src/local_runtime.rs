//! Explicit desktop backend selection and the Linux Local sidecar binding.
//!
//! The default desktop path is hosted. `KELP_DESKTOP_BACKEND` may name
//! `hosted` (or be absent) to keep that path, or `local` to start the sealed
//! loopback sidecar. Every other value, an unreadable value, or `local` in a
//! build without the non-default `local-dev` feature on Linux fails closed
//! before Tauri is built and before any hosted client exists.
//!
//! Local configuration is read only from explicit variables:
//!
//! * `KELP_LOCAL_PYTHON` — trusted absolute interpreter path. A virtualenv
//!   launcher is executed as written and never canonicalized.
//! * `KELP_LOCAL_STATE_DIR` — disposable absolute state root. The supervisor
//!   requires or creates it with private `0700` permissions.
//! * `KELP_LOCAL_PROVIDER_BASE_URL` — exactly
//!   `http://127.0.0.1:<nonzero-port>/v1`; no other origin, path, query,
//!   fragment, userinfo, or redirect surface is accepted.
//! * `KELP_LOCAL_PRIMARY_MODEL` — optional nonsecret model label.
//!
//! The Local provider credential is a fixed synthetic fixture key owned by
//! this module. No provider credential is read from the environment, logged,
//! or shown. The owner, CSRF, and session credentials stay Rust-owned: they
//! are minted by the supervisor, handed to the transport, and never cross the
//! Tauri command surface.
//!
//! This is a binding entry, not a sandbox. It does not create OS confinement:
//! the child runs as the desktop user, the socketpair is the control channel,
//! and the loopback HTTP guard is the only request boundary. The bind to
//! `127.0.0.1:<port>` is not an atomic peer-identity check, so a port reuse
//! race is accepted for this development path rather than papered over with a
//! protocol change.

#![cfg_attr(
    not(all(any(test, feature = "local-dev"), target_os = "linux")),
    allow(dead_code)
)]

use std::ffi::OsStr;
use std::fmt;
#[cfg(any(test, feature = "local-dev", feature = "bundled-runtime"))]
use std::path::PathBuf;
use std::path::{Component, Path};
#[cfg(any(test, feature = "local-dev", feature = "bundled-runtime"))]
use std::time::Duration;

use reqwest::Url;

#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
use std::num::NonZeroU16;
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
use std::sync::{Arc, Mutex};

#[cfg(all(
    feature = "local-qualification",
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
))]
use crate::local_qualification::{PreparedBridge, ReadyLaunch};
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
use crate::local_supervisor::SupervisorSettings;
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
use crate::local_supervisor::{ShutdownOutcome, Supervisor};
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
use crate::local_transport::LocalTransport;

/// The only environment selector for the desktop backend. Compiled for the
/// default and explicit `local-dev` builds, and for tests, but never for the
/// bundled binary.
#[cfg(any(test, not(feature = "bundled-runtime")))]
pub(crate) const BACKEND_ENV: &str = "KELP_DESKTOP_BACKEND";
/// Trusted absolute interpreter path.
#[cfg(any(test, feature = "local-dev"))]
pub(crate) const PYTHON_ENV: &str = "KELP_LOCAL_PYTHON";
/// Disposable absolute state root.
#[cfg(any(test, feature = "local-dev"))]
pub(crate) const STATE_DIR_ENV: &str = "KELP_LOCAL_STATE_DIR";
/// Required loopback v1 provider endpoint.
#[cfg(any(test, feature = "local-dev"))]
pub(crate) const PROVIDER_BASE_URL_ENV: &str = "KELP_LOCAL_PROVIDER_BASE_URL";
/// Optional nonsecret model label.
#[cfg(any(test, feature = "local-dev"))]
pub(crate) const PRIMARY_MODEL_ENV: &str = "KELP_LOCAL_PRIMARY_MODEL";

/// Fixed synthetic provider key for the Local development fixture.
///
/// This module never reads `KELP_PROVIDER_API_KEY` or any other provider
/// credential. Local development points the sidecar at a fake provider; a real
/// provider credential has no path into this build.
#[cfg(any(test, feature = "local-dev"))]
pub(crate) const LOCAL_FIXTURE_PROVIDER_KEY: &str = "kelp-local-provider-fixture-key";

/// How the desktop binary was asked to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DesktopBackend {
    Hosted,
    Local,
}

impl DesktopBackend {
    /// The literal the bridge reports through `bridge_backend`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Hosted => "hosted",
            Self::Local => "local",
        }
    }
}

/// A fixed, nonsecret failure. Display text never includes a configured path,
/// URL, credential, or environment value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeError {
    UnknownBackend,
    LocalUnsupported,
    MissingPython,
    InvalidPython,
    MissingStateDir,
    InvalidStateDir,
    MissingProviderBaseUrl,
    InvalidProviderBaseUrl,
    InvalidPrimaryModel,
    SidecarStart,
    Transport,
    GuardProbe,
    #[cfg(any(test, feature = "bundled-runtime"))]
    ModelAccessUnavailable,
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnknownBackend => "KELP_DESKTOP_BACKEND must be \"hosted\" or \"local\"",
            Self::LocalUnsupported => {
                "local backend requires a Linux build with the local-dev feature"
            }
            Self::MissingPython => "KELP_LOCAL_PYTHON must name an absolute interpreter",
            Self::InvalidPython => "KELP_LOCAL_PYTHON must name an absolute interpreter",
            Self::MissingStateDir => "KELP_LOCAL_STATE_DIR must name a private absolute directory",
            Self::InvalidStateDir => "KELP_LOCAL_STATE_DIR must name a private absolute directory",
            Self::MissingProviderBaseUrl => {
                "KELP_LOCAL_PROVIDER_BASE_URL must name http://127.0.0.1:<port>/v1"
            }
            Self::InvalidProviderBaseUrl => {
                "KELP_LOCAL_PROVIDER_BASE_URL must name http://127.0.0.1:<port>/v1"
            }
            Self::InvalidPrimaryModel => "KELP_LOCAL_PRIMARY_MODEL is not a usable model label",
            Self::SidecarStart => "local sidecar could not be started",
            Self::Transport => "local transport could not be built",
            Self::GuardProbe => "local sidecar did not pass guard verification",
            #[cfg(any(test, feature = "bundled-runtime"))]
            Self::ModelAccessUnavailable => "local model access is unavailable in this build",
        })
    }
}

impl std::error::Error for RuntimeError {}

/// The unvalidated backend request.
#[cfg(any(test, not(feature = "bundled-runtime")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackendKind {
    Hosted,
    Local,
}

/// Parse the explicit selector without touching process state.
///
/// An absent variable is the hosted default. Only the exact lowercase words
/// are accepted; empty, padded, non-UTF-8, or unknown values are errors.
#[cfg(any(test, not(feature = "bundled-runtime")))]
fn parse_backend(value: Option<&OsStr>) -> Result<BackendKind, RuntimeError> {
    let Some(value) = value else {
        return Ok(BackendKind::Hosted);
    };
    match value.to_str() {
        Some("hosted") => Ok(BackendKind::Hosted),
        Some("local") => Ok(BackendKind::Local),
        _ => Err(RuntimeError::UnknownBackend),
    }
}

/// Resolve a parsed request against whether this binary actually compiled the
/// Local path. Split from environment access so tests need no env mutation.
#[cfg(any(test, not(feature = "bundled-runtime")))]
fn resolve_backend(
    kind: BackendKind,
    local_compiled: bool,
) -> Result<DesktopBackend, RuntimeError> {
    match kind {
        BackendKind::Hosted => Ok(DesktopBackend::Hosted),
        BackendKind::Local if local_compiled => Ok(DesktopBackend::Local),
        BackendKind::Local => Err(RuntimeError::LocalUnsupported),
    }
}

/// Read `KELP_DESKTOP_BACKEND` once with `var_os`.
#[cfg(any(test, not(feature = "bundled-runtime")))]
pub(crate) fn select_backend() -> Result<DesktopBackend, RuntimeError> {
    let value = std::env::var_os(BACKEND_ENV);
    let kind = parse_backend(value.as_deref())?;
    resolve_backend(kind, cfg!(all(feature = "local-dev", target_os = "linux")))
}

/// Validated Local launch configuration for the explicit `local-dev` path.
/// Holds no credential.
///
/// This environment-selected configuration is compiled only for Linux tests
/// and the non-default `local-dev` feature. The bundled binary never contains
/// `from_env`, a provider URL variable, or the synthetic fixture key path.
#[cfg(any(test, feature = "local-dev"))]
#[derive(Debug)]
pub(crate) struct LocalConfig {
    pub(crate) python: PathBuf,
    pub(crate) state_dir: PathBuf,
    pub(crate) provider_base_url: String,
    pub(crate) primary_model: Option<String>,
    pub(crate) handshake_timeout: Duration,
    pub(crate) shutdown_timeout: Duration,
}

#[cfg(any(test, feature = "local-dev"))]
impl LocalConfig {
    /// Read the four explicit Local variables with `var_os`.
    #[cfg_attr(not(feature = "local-dev"), allow(dead_code))]
    pub(crate) fn from_env() -> Result<Self, RuntimeError> {
        let python = std::env::var_os(PYTHON_ENV);
        let state_dir = std::env::var_os(STATE_DIR_ENV);
        let provider = std::env::var_os(PROVIDER_BASE_URL_ENV);
        let model = std::env::var_os(PRIMARY_MODEL_ENV);
        Self::from_values(
            python.as_deref(),
            state_dir.as_deref(),
            provider.as_deref(),
            model.as_deref(),
        )
    }

    /// Validate explicit values. No environment is consulted, so tests can
    /// exercise every branch without races.
    pub(crate) fn from_values(
        python: Option<&OsStr>,
        state_dir: Option<&OsStr>,
        provider_base_url: Option<&OsStr>,
        primary_model: Option<&OsStr>,
    ) -> Result<Self, RuntimeError> {
        let python = python.ok_or(RuntimeError::MissingPython)?;
        if python.is_empty() {
            return Err(RuntimeError::MissingPython);
        }
        let python = PathBuf::from(python);
        if !python.is_absolute() {
            return Err(RuntimeError::InvalidPython);
        }

        let state_dir = state_dir.ok_or(RuntimeError::MissingStateDir)?;
        if state_dir.is_empty() {
            return Err(RuntimeError::MissingStateDir);
        }
        let state_dir = PathBuf::from(state_dir);
        validate_state_dir(&state_dir)?;

        let provider_base_url = provider_base_url.ok_or(RuntimeError::MissingProviderBaseUrl)?;
        let provider_base_url = provider_base_url
            .to_str()
            .ok_or(RuntimeError::InvalidProviderBaseUrl)?;
        validate_provider_base_url(provider_base_url)?;

        let primary_model = match primary_model {
            None => None,
            Some(value) => {
                let value = value.to_str().ok_or(RuntimeError::InvalidPrimaryModel)?;
                validate_primary_model(value)?
            }
        };

        Ok(Self {
            python,
            state_dir,
            provider_base_url: provider_base_url.to_owned(),
            primary_model,
            handshake_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(2),
        })
    }

    /// Supervisor settings for this configuration. The provider key is always
    /// the fixed synthetic fixture value, never process environment.
    #[cfg(all(any(test, feature = "local-dev"), target_os = "linux"))]
    fn settings(&self) -> SupervisorSettings<'_> {
        let mut settings =
            SupervisorSettings::new(&self.python, &self.state_dir, LOCAL_FIXTURE_PROVIDER_KEY);
        settings.provider_base_url = Some(self.provider_base_url.as_str());
        settings.primary_model = self.primary_model.as_deref();
        settings.handshake_timeout = self.handshake_timeout;
        settings.shutdown_timeout = self.shutdown_timeout;
        settings
    }
}

/// Reject anything that is not an absolute, non-root, traversal-free root.
/// The supervisor repeats the authoritative private-mode check.
fn validate_state_dir(path: &Path) -> Result<(), RuntimeError> {
    if !path.is_absolute() || path == Path::new("/") {
        return Err(RuntimeError::InvalidStateDir);
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(RuntimeError::InvalidStateDir);
    }
    Ok(())
}

/// Accept exactly the canonical loopback v1 fixture endpoint.
///
/// The raw string must equal the re-serialized canonical form, so alternate
/// IPv4 spellings, uppercase hosts, default ports, duplicate slashes, and
/// encoded forms are refused even when the URL parser would normalize them.
#[cfg(any(test, not(feature = "bundled-runtime")))]
pub(crate) fn validate_provider_base_url(value: &str) -> Result<(), RuntimeError> {
    let url = Url::parse(value).map_err(|_| RuntimeError::InvalidProviderBaseUrl)?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/v1"
    {
        return Err(RuntimeError::InvalidProviderBaseUrl);
    }
    let port = url
        .port()
        .filter(|port| *port != 0)
        .ok_or(RuntimeError::InvalidProviderBaseUrl)?;
    let canonical = format!("http://127.0.0.1:{port}/v1");
    if value != canonical {
        return Err(RuntimeError::InvalidProviderBaseUrl);
    }
    Ok(())
}

/// Optional model label: blank is absent; otherwise a bounded printable ASCII
/// string with no surrounding whitespace or control bytes.
#[cfg(any(test, feature = "local-dev"))]
fn validate_primary_model(value: &str) -> Result<Option<String>, RuntimeError> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    if value != value.trim()
        || value.len() > 200
        || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
    {
        return Err(RuntimeError::InvalidPrimaryModel);
    }
    Ok(Some(value.to_owned()))
}

/// The owned sidecar child. `shutdown` is idempotent and `Drop` repeats it.
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
pub(crate) struct LocalRuntime {
    child: Mutex<Option<Supervisor>>,
    closed: Arc<AtomicBool>,
}

#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
impl LocalRuntime {
    /// Best-effort liveness flag shared with the bridge. It is set on explicit
    /// shutdown only; a spontaneous child death is discovered by the failed
    /// request itself.
    #[cfg_attr(not(feature = "local-dev"), allow(dead_code))]
    pub(crate) fn closed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.closed)
    }

    /// Mark the child closed without reaping yet. `RunEvent::Exit` calls this
    /// before cancelling registrations so a new stream cannot be inserted
    /// between the drain and the child teardown.
    #[cfg_attr(not(feature = "local-dev"), allow(dead_code))]
    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Close the control channel, wait a bounded interval, then kill and reap.
    /// The first call wins; later calls are no-ops.
    pub(crate) fn shutdown(&self) -> Option<ShutdownOutcome> {
        self.mark_closed();
        let mut slot = self.child.lock().ok()?;
        let mut supervisor = slot.take()?;
        let _ = supervisor.shutdown();
        supervisor.shutdown_outcome()
    }
}

#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
impl Drop for LocalRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// A ready Local sidecar: owned child plus its loopback transport.
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
pub(crate) struct LocalSession {
    pub(crate) runtime: LocalRuntime,
    pub(crate) transport: LocalTransport,
}

/// Provider access for a bundled Local launch.
///
/// `Unavailable` is the fail-closed value for any caller without an admitted
/// credential. `UserKey` is the only production construction after Rust-owned
/// admission: it owns the user's keyring-backed access, never reads the
/// environment, and is consumed by the same supervisor and guard path as every
/// other Local launch. A synthetic access exists only in the test binary.
#[cfg(any(test, feature = "bundled-runtime"))]
pub(crate) enum LocalProviderAccess<'a> {
    /// Production bundled builds without an admitted key: fail before spawn.
    /// The marker keeps the lifetime used in non-test builds, where the
    /// synthetic variant below does not exist.
    Unavailable(std::marker::PhantomData<&'a ()>),
    /// A user-supplied credential admitted from the OS keyring. The wrapper is
    /// not `Debug`, so the whole enum deliberately is not `Debug` either.
    #[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
    UserKey(crate::provider_key::ProviderAccess),
    /// Test-only synthetic provider. Never compiled into a non-test binary.
    #[cfg(test)]
    Synthetic {
        provider_key: &'a str,
        provider_base_url: &'a str,
    },
}

#[cfg(any(test, feature = "bundled-runtime"))]
impl<'a> LocalProviderAccess<'a> {
    /// The production bundled access value. No environment is consulted.
    pub(crate) fn unavailable() -> Self {
        Self::Unavailable(std::marker::PhantomData)
    }

    /// The admitted user-key access value. No environment is consulted.
    #[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
    pub(crate) fn user_key(access: crate::provider_key::ProviderAccess) -> Self {
        Self::UserKey(access)
    }

    /// Test-only constructor for the guarded bundled fixture.
    #[cfg(test)]
    pub(crate) fn synthetic(provider_key: &'a str, provider_base_url: &'a str) -> Self {
        Self::Synthetic {
            provider_key,
            provider_base_url,
        }
    }
}

/// Validated bundled Local launch inputs: a freshly verified interpreter and a
/// private data directory derived from Tauri application data. No provider
/// URL, model label, or credential comes from the environment.
#[cfg(all(any(test, feature = "bundled-runtime"), target_os = "linux"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BundledLocalConfig {
    python: PathBuf,
    state_dir: PathBuf,
    handshake_timeout: Duration,
    shutdown_timeout: Duration,
}

#[cfg(all(any(test, feature = "bundled-runtime"), target_os = "linux"))]
impl BundledLocalConfig {
    /// Accept only an absolute interpreter and a private absolute state root.
    /// The caller supplies the freshly verified interpreter; this constructor
    /// does not consult the environment and does not spawn anything.
    pub(crate) fn new(python: PathBuf, state_dir: PathBuf) -> Result<Self, RuntimeError> {
        if python.as_os_str().is_empty() {
            return Err(RuntimeError::MissingPython);
        }
        if !python.is_absolute() {
            return Err(RuntimeError::InvalidPython);
        }
        validate_state_dir(&state_dir)?;
        Ok(Self {
            python,
            state_dir,
            handshake_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(2),
        })
    }
}

/// Supervisor settings for an admitted user key.
///
/// The only read of the wrapped key is `exposing()`, whose value goes to
/// `SupervisorSettings::provider_api_key` and therefore into the one private
/// fd-0 config frame. The service, base URL, and model are non-secret; the
/// supervisor's existing allowlist carries the latter two, never the key.
#[cfg(all(any(test, feature = "bundled-runtime"), target_os = "linux"))]
#[cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]
fn user_settings<'a>(
    config: &'a BundledLocalConfig,
    access: &'a crate::provider_key::ProviderAccess,
) -> Result<SupervisorSettings<'a>, RuntimeError> {
    // Admission validates all of these; a direct caller must not be able to
    // hand empty values to the supervisor and bypass the fail-closed check.
    if access.service().is_empty() || access.base_url().is_empty() || access.model().is_empty() {
        return Err(RuntimeError::ModelAccessUnavailable);
    }
    let mut settings = SupervisorSettings::new(
        &config.python,
        &config.state_dir,
        access.provider_key().exposing(),
    );
    settings.provider_base_url = Some(access.base_url());
    settings.primary_model = Some(access.model());
    settings.handshake_timeout = config.handshake_timeout;
    settings.shutdown_timeout = config.shutdown_timeout;
    Ok(settings)
}

#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
impl LocalSession {
    /// Explicit `local-dev` entrypoint. The environment-selected configuration
    /// and its fixed synthetic fixture are compiled only for tests and that
    /// non-default feature.
    #[cfg(any(test, feature = "local-dev"))]
    pub(crate) fn start(config: &LocalConfig) -> Result<Self, RuntimeError> {
        Self::start_with_settings(&config.settings())
    }

    /// Bundled entrypoint. Provider access is a typed input, not an
    /// environment read: without an admitted user key it fails before spawning,
    /// while [`LocalProviderAccess::UserKey`] runs the exact same supervisor and
    /// guard path against a verified interpreter. The test-only synthetic value
    /// exercises that same path without an OS keyring.
    #[cfg(all(not(test), feature = "bundled-runtime"))]
    pub(crate) fn start_bundled(
        config: &BundledLocalConfig,
        access: LocalProviderAccess<'_>,
    ) -> Result<Self, RuntimeError> {
        // Borrow the owned access for the whole call: `SupervisorSettings`
        // holds a reference to the key that must stay alive through the spawn.
        let settings = match &access {
            LocalProviderAccess::Unavailable(_) => {
                return Err(RuntimeError::ModelAccessUnavailable);
            }
            LocalProviderAccess::UserKey(access) => user_settings(config, access)?,
        };
        Self::start_with_settings(&settings)
    }

    #[cfg(test)]
    pub(crate) fn start_bundled(
        config: &BundledLocalConfig,
        access: LocalProviderAccess<'_>,
    ) -> Result<Self, RuntimeError> {
        let settings = match &access {
            LocalProviderAccess::Unavailable(_) => {
                return Err(RuntimeError::ModelAccessUnavailable);
            }
            LocalProviderAccess::UserKey(access) => user_settings(config, access)?,
            LocalProviderAccess::Synthetic {
                provider_key,
                provider_base_url,
            } => {
                validate_provider_base_url(provider_base_url)?;
                let mut settings =
                    SupervisorSettings::new(&config.python, &config.state_dir, provider_key);
                settings.provider_base_url = Some(provider_base_url);
                settings.handshake_timeout = config.handshake_timeout;
                settings.shutdown_timeout = config.shutdown_timeout;
                settings
            }
        };
        Self::start_with_settings(&settings)
    }

    /// Spawn the ordinary sidecar through the shared post-spawn path.
    #[cfg(any(test, feature = "local-dev", feature = "bundled-runtime"))]
    fn start_with_settings(settings: &SupervisorSettings<'_>) -> Result<Self, RuntimeError> {
        Self::start_supervised(|| Supervisor::spawn(settings))
    }

    /// Shared post-spawn ownership, transport, guard probe, and reap path.
    ///
    /// `spawn` is the only profile-specific step. The ordinary `local-dev`
    /// launch and the guarded qualification launch both hand the exact
    /// supervisor to this one function, so the owner/CSRF transport binding and
    /// the bounded guard probe cannot diverge. On every failure the owned
    /// supervisor is dropped after an explicit shutdown, which closes the
    /// control channel and reaps the child.
    ///
    /// This is synchronous and calls [`verify_guard`], which uses Tauri's
    /// global async runtime. The caller must invoke it from outside another
    /// `block_on`, exactly as the setup command does today; the guarded
    /// qualification caller is responsible for the same invariant.
    fn start_supervised<F>(spawn: F) -> Result<Self, RuntimeError>
    where
        F: FnOnce() -> Result<Supervisor, crate::local_supervisor::SupervisorError>,
    {
        let mut supervisor = spawn().map_err(|_| RuntimeError::SidecarStart)?;

        let port = match NonZeroU16::new(supervisor.endpoint().port()) {
            Some(port) => port,
            None => {
                let _ = supervisor.shutdown();
                return Err(RuntimeError::GuardProbe);
            }
        };
        let transport = match LocalTransport::new(
            port,
            supervisor.credentials().owner_token(),
            supervisor.credentials().csrf_token(),
        ) {
            Ok(transport) => transport,
            Err(_) => {
                let _ = supervisor.shutdown();
                return Err(RuntimeError::Transport);
            }
        };

        match verify_guard(&transport) {
            Ok(()) => {}
            Err(error) => {
                let _ = supervisor.shutdown();
                return Err(error);
            }
        }

        Ok(Self {
            runtime: LocalRuntime {
                child: Mutex::new(Some(supervisor)),
                closed: Arc::new(AtomicBool::new(false)),
            },
            transport,
        })
    }

    /// Guarded qualification entrypoint.
    ///
    /// `verified_python` is the interpreter the caller already verified for
    /// this launch, `ready` is the descriptor-pinned admitted capability, and
    /// `bridge` is the owned loopback listener with its per-launch credential.
    /// The state path is revalidated by [`ReadyLaunch::path_for_spawn`]
    /// immediately before the supervisor handoff and mapped to one fixed
    /// invalid-state error. The settings borrow only the checked interpreter,
    /// that revalidated path, the bridge's own endpoint and secret, and the
    /// exact frozen [`crate::local_qualification::MODEL_ALIAS`]. Both borrowed
    /// capabilities stay alive through the spawn and the shared guard path.
    ///
    /// This slice does not arm the bridge or start the app: the only effect is
    /// the sidecar spawn, handshake, and guard probe.
    ///
    /// The call is synchronous and the shared guard probe uses Tauri's global
    /// async runtime through `block_on`. The caller must therefore invoke it
    /// from outside another `block_on`; no setup, IPC, or startup path calls it
    /// in this slice.
    ///
    /// Compiled only for the same private gate as the qualification modules.
    /// The future launcher is its sole caller.
    #[cfg(all(
        feature = "local-qualification",
        feature = "bundled-runtime",
        target_os = "linux",
        target_arch = "x86_64"
    ))]
    #[allow(dead_code)]
    pub(crate) fn start_qualification(
        verified_python: &Path,
        ready: &ReadyLaunch,
        bridge: &PreparedBridge,
    ) -> Result<Self, RuntimeError> {
        if verified_python.as_os_str().is_empty() || !verified_python.is_absolute() {
            return Err(RuntimeError::InvalidPython);
        }

        // Revalidate the retained descriptors and obtain the exact leaf path
        // immediately before the handoff. The value borrows `ready`; both
        // `ready` and `bridge` remain borrowed until the spawn completes.
        let state_dir = ready
            .path_for_spawn()
            .map_err(|_| RuntimeError::InvalidStateDir)?;

        let mut settings =
            SupervisorSettings::new(verified_python, state_dir, bridge.provider_secret_hex());
        settings.provider_base_url = Some(bridge.endpoint());
        settings.primary_model = Some(crate::local_qualification::MODEL_ALIAS);
        settings.handshake_timeout = crate::local_supervisor::DEFAULT_HANDSHAKE_TIMEOUT;
        settings.shutdown_timeout = crate::local_supervisor::DEFAULT_SHUTDOWN_TIMEOUT;

        Self::start_supervised(|| Supervisor::spawn_qualification(&settings))
    }
}

/// Run the read-only guard probe on Tauri's global async runtime. Tauri serves
/// the IPC commands on that same runtime, so the transport's pooled connection
/// stays valid after startup; no short-lived runtime can invalidate it.
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
fn verify_guard(transport: &LocalTransport) -> Result<(), RuntimeError> {
    tauri::async_runtime::block_on(transport.verify_guard()).map_err(|_| RuntimeError::GuardProbe)
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
