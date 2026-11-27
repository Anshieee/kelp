//! Bounded account-session custody for the Linux account preview fixture.
//!
//! This module owns exactly one persisted record per profile: the rotating
//! refresh credential plus the minimal binding the sign-in flow requires
//! (the opaque account `subject` and the revocable `session_id`). It never
//! holds, accepts, or persists an access token or an ID token.
//!
//! # Storage rules
//!
//! * A [`StoredSession`] is constructed only from a validated auth bundle's
//!   bounded opaque `subject`, `session_id`, and `refresh_token`. There is no
//!   access-token field to leak, no `Debug`/`Serialize` derivation that could
//!   print or persist the refresh credential, and all three fields are held
//!   in [`zeroize::Zeroizing`].
//! * [`SessionVault::remember`] is the **only** operation that writes the
//!   credential, and it writes to a dedicated native Secret Service item.
//! * [`SessionVault::run_only`] performs no storage read or write at all. It
//!   never upgrades, downgrades, or falls back to a plaintext store.
//! * [`SessionVault::load`] is a *credential lookup*. Holding a refresh
//!   credential is not authentication: this fixture has no rotation or token
//!   minting yet, so a loaded credential is never a usable authenticated
//!   session.
//! * [`SessionVault::sign_out`] clears memory first and then persists a
//!   non-secret tombstone, falling back to deletion. A failure to save either
//!   is reported as [`SessionError::SignedOutNotPersisted`]; the process-local
//!   latch still refuses to reload the old credential in this process.
//!
//! No plaintext file, environment variable, argv, or log line is part of this
//! module's contract. The native adapter in [`secret_service`] is only built
//! on Linux and is not linked into the desktop binary.

use std::fmt;

use zeroize::Zeroizing;

/// Maximum accepted byte length of the opaque account subject.
pub const MAX_SUBJECT_BYTES: usize = 128;
/// Maximum accepted byte length of the opaque session identifier.
pub const MAX_SESSION_ID_BYTES: usize = 128;
/// Maximum accepted byte length of the opaque refresh credential.
pub const MAX_REFRESH_TOKEN_BYTES: usize = 4096;
/// Maximum accepted byte length of an encoded stored record.
pub const MAX_RECORD_BYTES: usize = 8 * 1024;

/// Opaque marker meaning "this device was signed out".
///
/// It is not a credential and never contains one. It is written over the
/// session item so a future lookup cannot reopen a signed-out credential.
pub const TOMBSTONE_RECORD: &[u8] = br#"{"v":1,"k":"signed_out"}"#;

const RECORD_VERSION: u64 = 1;

/// Whether a newly adopted session may be written to native storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retention {
    /// Persist the refresh credential in the dedicated keyring item.
    Remember,
    /// Keep the session only for this process; never touch storage.
    RunOnly,
}

/// A validated session custody value.
///
/// The type deliberately does not implement `Clone`, `Serialize`, or a
/// derived `Debug`. It is created from bounded opaque fields only; there is
/// no representation for an access token or ID token.
pub struct StoredSession {
    // All three fields are wiped on drop, not only the refresh credential.
    subject: Zeroizing<String>,
    session_id: Zeroizing<String>,
    refresh_token: Zeroizing<String>,
}

impl StoredSession {
    /// Build a custody value from a validated auth bundle's bounded opaque
    /// fields.
    ///
    /// `subject` is the issuer-mapped opaque account binding, `session_id` is
    /// the revocable server session identifier, and `refresh_token` is the
    /// rotating refresh credential. All three must be non-empty visible ASCII
    /// within the documented byte limits. Callers must pass the validated
    /// bundle fields; never an access token, ID token, email, or the raw
    /// authorization code.
    pub fn new(subject: &str, session_id: &str, refresh_token: &str) -> Result<Self, SessionError> {
        validate_opaque(
            subject,
            MAX_SUBJECT_BYTES,
            SessionError::InvalidSubject,
            SessionError::SubjectTooLong,
        )?;
        validate_opaque(
            session_id,
            MAX_SESSION_ID_BYTES,
            SessionError::InvalidSessionId,
            SessionError::SessionIdTooLong,
        )?;
        validate_opaque(
            refresh_token,
            MAX_REFRESH_TOKEN_BYTES,
            SessionError::InvalidRefreshToken,
            SessionError::RefreshTokenTooLong,
        )?;
        Ok(Self {
            subject: Zeroizing::new(subject.to_owned()),
            session_id: Zeroizing::new(session_id.to_owned()),
            refresh_token: Zeroizing::new(refresh_token.to_owned()),
        })
    }

    /// Opaque account binding mapped by the validated auth module.
    pub fn subject(&self) -> &str {
        self.subject.as_str()
    }

    /// Revocable server session identifier.
    pub fn session_id(&self) -> &str {
        self.session_id.as_str()
    }

    /// Rotating refresh credential. In-memory use only; never log or persist
    /// this anywhere except the dedicated keyring record.
    pub fn refresh_token(&self) -> &str {
        self.refresh_token.as_str()
    }
}

impl fmt::Debug for StoredSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredSession")
            .field("subject", &"<redacted>")
            .field("session_id", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

impl PartialEq for StoredSession {
    fn eq(&self, other: &Self) -> bool {
        self.subject.as_str() == other.subject.as_str()
            && self.session_id.as_str() == other.session_id.as_str()
            && self.refresh_token.as_str() == other.refresh_token.as_str()
    }
}

impl Eq for StoredSession {}

fn validate_opaque(
    value: &str,
    maximum: usize,
    invalid: SessionError,
    too_long: SessionError,
) -> Result<(), SessionError> {
    if value.len() > maximum {
        return Err(too_long);
    }
    if value.is_empty() || !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(invalid);
    }
    Ok(())
}

/// Fixed, non-secret storage categories reported by a native backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreFailure {
    /// No Secret Service / D-Bus service is reachable.
    Unavailable,
    /// The Secret Service or the item is locked.
    Locked,
    /// The service rejected the request (permissions, malformed attributes).
    Refused,
    /// The bounded wait elapsed or the native call was cancelled.
    TimedOut,
    /// The stored item or schema is structurally unusable.
    Corrupt,
}

/// Narrow record backend used by [`SessionVault`].
///
/// Implementations must keep the raw record out of logs and must not be a
/// plaintext fallback. A record read is only a credential lookup: the backend
/// cannot authenticate. Backends must distinguish "no item" (`Ok(None)`) from
/// every failure so the vault can fail closed and keep misses distinct.
pub trait SessionRecordBackend {
    /// Read the raw stored record, if any.
    fn read(&mut self) -> Result<Option<Zeroizing<Vec<u8>>>, StoreFailure>;

    /// Replace the single stored record.
    fn write(&mut self, record: &[u8]) -> Result<(), StoreFailure>;

    /// Remove the stored record. Callers treat an already-missing item as
    /// success.
    fn clear(&mut self) -> Result<(), StoreFailure>;
}

/// Result of a credential lookup.
///
/// This is **not** an authenticated session. Future rotation must mint an
/// access credential from the refresh credential; that is out of scope here.
#[derive(Debug, PartialEq, Eq)]
pub enum CredentialLookup {
    /// A stored refresh credential was found. Not authenticated, not usable.
    Credential(StoredSession),
    /// The stored tombstone says this device was signed out.
    SignedOut,
    /// No record exists.
    Absent,
}

/// Result of a successful local sign-out persistence step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignOutOutcome {
    /// A non-secret tombstone was written over the stored record.
    Tombstoned,
    /// The stored record was deleted.
    Deleted,
}

/// Fixed classification errors. No variant carries secret or provider text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    /// Subject is empty or not bounded visible ASCII.
    InvalidSubject,
    /// Subject exceeds [`MAX_SUBJECT_BYTES`].
    SubjectTooLong,
    /// Session identifier is empty or not bounded visible ASCII.
    InvalidSessionId,
    /// Session identifier exceeds [`MAX_SESSION_ID_BYTES`].
    SessionIdTooLong,
    /// Refresh credential is empty or not bounded visible ASCII.
    InvalidRefreshToken,
    /// Refresh credential exceeds [`MAX_REFRESH_TOKEN_BYTES`].
    RefreshTokenTooLong,
    /// Native session storage is unavailable.
    StorageUnavailable,
    /// Native session storage is locked.
    StorageLocked,
    /// Native session storage refused the request.
    StorageRefused,
    /// Native session storage did not answer within the bounded wait.
    StorageTimedOut,
    /// The stored record is malformed or carries unexpected fields.
    StoredRecordCorrupt,
    /// The stored record exceeds [`MAX_RECORD_BYTES`].
    StoredRecordOversized,
    /// The stored record uses an unsupported version.
    StoredRecordUnsupported,
    /// A run-only session is active; stored credentials are not read.
    RunOnlySessionActive,
    /// A session is already held in memory; storage is not read.
    SessionInMemory,
    /// Signed-out state could not be persisted. Memory is already cleared.
    SignedOutNotPersisted,
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidSubject => "session subject is empty or not bounded opaque ASCII",
            Self::SubjectTooLong => "session subject is too long",
            Self::InvalidSessionId => "session identifier is empty or not bounded opaque ASCII",
            Self::SessionIdTooLong => "session identifier is too long",
            Self::InvalidRefreshToken => "refresh credential is empty or not bounded opaque ASCII",
            Self::RefreshTokenTooLong => "refresh credential is too long",
            Self::StorageUnavailable => "session storage is unavailable",
            Self::StorageLocked => "session storage is locked",
            Self::StorageRefused => "session storage refused the request",
            Self::StorageTimedOut => "session storage did not respond in time",
            Self::StoredRecordCorrupt => "stored session record is not valid",
            Self::StoredRecordOversized => "stored session record is too large",
            Self::StoredRecordUnsupported => "stored session record version is not supported",
            Self::RunOnlySessionActive => {
                "a run-only session is active; stored credentials are not read"
            }
            Self::SessionInMemory => "a session is already held in memory",
            Self::SignedOutNotPersisted => "signed-out state could not be saved",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for SessionError {}

impl From<StoreFailure> for SessionError {
    fn from(failure: StoreFailure) -> Self {
        match failure {
            StoreFailure::Unavailable => Self::StorageUnavailable,
            StoreFailure::Locked => Self::StorageLocked,
            StoreFailure::Refused => Self::StorageRefused,
            StoreFailure::TimedOut => Self::StorageTimedOut,
            StoreFailure::Corrupt => Self::StoredRecordCorrupt,
        }
    }
}

enum VaultState {
    Idle,
    Ephemeral(StoredSession),
    Remembered(StoredSession),
}

/// Explicit Remember/RunOnly custody over one native session item.
///
/// The vault serializes access through `&mut self`. It does not spawn tasks,
/// retry, or fall back to another store.
pub struct SessionVault<B: SessionRecordBackend> {
    backend: B,
    state: VaultState,
    signed_out: bool,
}

impl<B: SessionRecordBackend> SessionVault<B> {
    /// Create an idle vault. Performs no storage I/O.
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            state: VaultState::Idle,
            signed_out: false,
        }
    }

    /// The in-memory session, if any. This is not an authentication result.
    pub fn session(&self) -> Option<&StoredSession> {
        match &self.state {
            VaultState::Idle => None,
            VaultState::Ephemeral(session) | VaultState::Remembered(session) => Some(session),
        }
    }

    /// The explicit retention requested for the held session.
    pub fn retention(&self) -> Option<Retention> {
        match &self.state {
            VaultState::Idle => None,
            VaultState::Ephemeral(_) => Some(Retention::RunOnly),
            VaultState::Remembered(_) => Some(Retention::Remember),
        }
    }

    /// Persist a freshly validated session under an explicit Remember choice.
    ///
    /// On failure the new session is **not** adopted, the vault keeps its
    /// previous in-memory state, and no other storage is attempted: the caller
    /// must offer unlock/retry or explicit RunOnly, never a silent downgrade.
    pub fn remember(&mut self, session: StoredSession) -> Result<(), SessionError> {
        let record = encode_session(&session)?;
        self.backend.write(&record)?;
        self.state = VaultState::Remembered(session);
        self.signed_out = false;
        Ok(())
    }

    /// Keep a freshly validated session for this process only.
    ///
    /// No backend read, write, or clear is performed. An older persisted item
    /// is left untouched; only a successful fresh explicit adoption supersedes
    /// the in-memory session.
    pub fn run_only(&mut self, session: StoredSession) {
        self.state = VaultState::Ephemeral(session);
        self.signed_out = false;
    }

    /// Look up the persisted refresh credential.
    ///
    /// This is only a credential lookup. The returned [`StoredSession`] has
    /// not been authenticated or validated against the issuer.
    pub fn load(&mut self) -> Result<CredentialLookup, SessionError> {
        if self.signed_out {
            return Ok(CredentialLookup::SignedOut);
        }
        match &self.state {
            VaultState::Ephemeral(_) => return Err(SessionError::RunOnlySessionActive),
            VaultState::Remembered(_) => return Err(SessionError::SessionInMemory),
            VaultState::Idle => {}
        }
        let Some(record) = self.backend.read()? else {
            return Ok(CredentialLookup::Absent);
        };
        decode_record(&record)
    }

    /// Sign out locally: clear memory first, then persist a tombstone (or
    /// delete the record if the tombstone write fails).
    ///
    /// If neither persistence step succeeds the method returns
    /// [`SessionError::SignedOutNotPersisted`]. The process still refuses to
    /// reload the old credential through this vault, but a restarted process
    /// may reopen a record that could not be overwritten or deleted.
    pub fn sign_out(&mut self) -> Result<SignOutOutcome, SessionError> {
        self.state = VaultState::Idle;
        self.signed_out = true;
        match self.backend.write(TOMBSTONE_RECORD) {
            Ok(()) => Ok(SignOutOutcome::Tombstoned),
            Err(_) => match self.backend.clear() {
                Ok(()) => Ok(SignOutOutcome::Deleted),
                Err(_) => Err(SessionError::SignedOutNotPersisted),
            },
        }
    }
}

fn encode_session(session: &StoredSession) -> Result<Zeroizing<Vec<u8>>, SessionError> {
    #[derive(serde::Serialize)]
    struct WireSession<'a> {
        v: u64,
        k: &'static str,
        subject: &'a str,
        session_id: &'a str,
        refresh_token: &'a str,
    }

    let wire = WireSession {
        v: RECORD_VERSION,
        k: "session",
        subject: session.subject(),
        session_id: session.session_id(),
        refresh_token: session.refresh_token(),
    };
    // Preallocate the full bound so the record is written directly into a
    // buffer that is zeroized on drop, with no growth copies of the tail.
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_RECORD_BYTES));
    serde_json::to_writer(&mut *bytes, &wire).map_err(|_| SessionError::StoredRecordCorrupt)?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(SessionError::StoredRecordOversized);
    }
    Ok(bytes)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireKind {
    Session,
    SignedOut,
}

struct WireSecret(Zeroizing<String>);

impl<'de> serde::Deserialize<'de> for WireSecret {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(Self(Zeroizing::new(value)))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRecord {
    v: u64,
    k: WireKind,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    refresh_token: Option<WireSecret>,
}

fn decode_record(record: &[u8]) -> Result<CredentialLookup, SessionError> {
    if record.len() > MAX_RECORD_BYTES {
        return Err(SessionError::StoredRecordOversized);
    }
    if record.is_empty() {
        return Err(SessionError::StoredRecordCorrupt);
    }
    // The stored format is a JSON object. A derived struct would also accept a
    // positional array, so require the first non-whitespace byte to open a map.
    if record.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(SessionError::StoredRecordCorrupt);
    }
    let wire: WireRecord =
        serde_json::from_slice(record).map_err(|_| SessionError::StoredRecordCorrupt)?;
    if wire.v != RECORD_VERSION {
        return Err(SessionError::StoredRecordUnsupported);
    }
    match wire.k {
        WireKind::Session => {
            let subject = wire.subject.ok_or(SessionError::StoredRecordCorrupt)?;
            let session_id = wire.session_id.ok_or(SessionError::StoredRecordCorrupt)?;
            let refresh_token = wire
                .refresh_token
                .ok_or(SessionError::StoredRecordCorrupt)?;
            let session = StoredSession::new(&subject, &session_id, &refresh_token.0)
                .map_err(|_| SessionError::StoredRecordCorrupt)?;
            Ok(CredentialLookup::Credential(session))
        }
        WireKind::SignedOut => {
            if wire.subject.is_some() || wire.session_id.is_some() || wire.refresh_token.is_some() {
                return Err(SessionError::StoredRecordCorrupt);
            }
            Ok(CredentialLookup::SignedOut)
        }
    }
}

/// Narrow libsecret adapter for the dedicated fixture item.
///
/// The adapter is built only by this non-linked fixture crate. It uses the
/// blocking libsecret password API with a dedicated schema, two fixed
/// attributes, the default collection, checked sizes, `Zeroizing` buffers, and
/// a watchdog `GCancellable` that cancels a call after a bounded wait.
///
/// Limits (reported, not silently worked around):
/// * libsecret may ask the desktop to unlock a locked collection; declination
///   is mapped to [`StoreFailure::Locked`], and this adapter cannot prove lock
///   semantics without a disposable secret service.
/// * Cancellation is cooperative. A wedged D-Bus peer can still delay return.
/// * Lookup results are released with `secret_password_free` (wipe + free);
///   `secret_password_wipe` alone only overwrites and does not free on
///   libsecret 0.21.8.2.
/// * The adapter never handles access/ID tokens; only the record written here.
#[cfg(target_os = "linux")]
pub mod secret_service {
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::ptr;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use zeroize::Zeroizing;

    use super::{SessionRecordBackend, StoreFailure, MAX_RECORD_BYTES};

    /// Default bounded wait for one native Secret Service call.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
    /// Minimum wait accepted for one native Secret Service call.
    pub(super) const MIN_NATIVE_TIMEOUT: Duration = Duration::from_millis(100);
    /// Maximum wait accepted for one native Secret Service call.
    pub(super) const MAX_NATIVE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Clamp a caller-supplied wait into the audited window.
    pub(super) fn clamp_timeout(timeout: Duration) -> Duration {
        timeout.clamp(MIN_NATIVE_TIMEOUT, MAX_NATIVE_TIMEOUT)
    }

    const SCHEMA_NAME: &[u8] = b"org.kelp.KelpAccountPreviewFixture.SyntheticSession\0";
    const ATTR_NAMESPACE: &[u8] = b"fixture-namespace\0";
    const ATTR_NAMESPACE_VALUE: &[u8] = b"kelp-account-preview-fixture\0";
    const ATTR_RECORD: &[u8] = b"fixture-record\0";
    const ATTR_RECORD_VALUE: &[u8] = b"synthetic-account-session-v1\0";
    const COLLECTION: &[u8] = b"default\0";
    const LABEL: &[u8] = b"Kelp account preview fixture session (synthetic)\0";

    /// Native Secret Service record backend for the dedicated fixture item.
    pub struct SecretServiceBackend {
        timeout: Duration,
    }

    impl SecretServiceBackend {
        /// Create an adapter with [`DEFAULT_TIMEOUT`]. Performs no native I/O.
        pub fn new() -> Self {
            Self {
                timeout: DEFAULT_TIMEOUT,
            }
        }

        /// Create an adapter with an explicit bounded wait, clamped to
        /// 100 ms..=30 s so a caller cannot disable the watchdog. Performs no
        /// native I/O.
        pub fn with_timeout(timeout: Duration) -> Self {
            Self { timeout }
        }
    }

    impl Default for SecretServiceBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SessionRecordBackend for SecretServiceBackend {
        fn read(&mut self) -> Result<Option<Zeroizing<Vec<u8>>>, StoreFailure> {
            let schema = schema();
            let attributes = Attributes::new()?;
            let guard = CancelGuard::new(self.timeout)?;
            let mut error = ptr::null_mut();
            let password = OwnedPassword::from_raw(unsafe {
                sys::secret_password_lookupv_sync(
                    &schema,
                    attributes.raw(),
                    guard.raw(),
                    &mut error,
                )
            });
            if let Some(failure) = take_failure(&mut error) {
                return Err(failure);
            }
            let Some(bytes) = password.as_bytes() else {
                return Ok(None);
            };
            if bytes.len() > MAX_RECORD_BYTES {
                return Err(StoreFailure::Corrupt);
            }
            let record = Zeroizing::new(bytes.to_vec());
            Ok(Some(record))
        }

        fn write(&mut self, record: &[u8]) -> Result<(), StoreFailure> {
            if record.is_empty() || record.len() > MAX_RECORD_BYTES {
                return Err(StoreFailure::Refused);
            }
            let record = nul_terminated(record)?;
            let schema = schema();
            let attributes = Attributes::new()?;
            let guard = CancelGuard::new(self.timeout)?;
            let mut error = ptr::null_mut();
            let stored = unsafe {
                sys::secret_password_storev_sync(
                    &schema,
                    attributes.raw(),
                    COLLECTION.as_ptr().cast(),
                    LABEL.as_ptr().cast(),
                    record.as_ptr().cast(),
                    guard.raw(),
                    &mut error,
                )
            };
            if let Some(failure) = take_failure(&mut error) {
                return Err(failure);
            }
            if stored == 0 {
                return Err(StoreFailure::Refused);
            }
            Ok(())
        }

        fn clear(&mut self) -> Result<(), StoreFailure> {
            let schema = schema();
            let attributes = Attributes::new()?;
            let guard = CancelGuard::new(self.timeout)?;
            let mut error = ptr::null_mut();
            let _cleared = unsafe {
                sys::secret_password_clearv_sync(&schema, attributes.raw(), guard.raw(), &mut error)
            };
            if !error.is_null() {
                let missing = is_no_such_object(error);
                let failure = classify(error);
                unsafe { sys::g_error_free(error) };
                if missing {
                    return Ok(());
                }
                return Err(failure);
            }
            // Clearing an already-missing item is success for sign-out.
            Ok(())
        }
    }

    // ABI verified against the installed header
    // /usr/include/libsecret-1/libsecret/secret-schema.h and libsecret
    // 0.21.8.2: SecretSchema is { name, flags, attributes[32], reserved,
    // reserved1..7 }, SecretSchemaAttribute is { name, type }, and
    // SECRET_SCHEMA_ATTRIBUTE_STRING == 0.
    const SECRET_SCHEMA_ATTRIBUTE_STRING: c_int = 0;

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(std::mem::size_of::<sys::SecretSchema>() == 592);
        assert!(std::mem::align_of::<sys::SecretSchema>() == 8);
        assert!(std::mem::size_of::<sys::SecretSchemaAttribute>() == 16);
        assert!(std::mem::align_of::<sys::SecretSchemaAttribute>() == 8);
    };

    fn schema() -> sys::SecretSchema {
        let mut attributes = [sys::SecretSchemaAttribute {
            name: ptr::null(),
            type_: SECRET_SCHEMA_ATTRIBUTE_STRING,
        }; 32];
        attributes[0] = sys::SecretSchemaAttribute {
            name: ATTR_NAMESPACE.as_ptr().cast(),
            type_: SECRET_SCHEMA_ATTRIBUTE_STRING,
        };
        attributes[1] = sys::SecretSchemaAttribute {
            name: ATTR_RECORD.as_ptr().cast(),
            type_: SECRET_SCHEMA_ATTRIBUTE_STRING,
        };
        sys::SecretSchema {
            name: SCHEMA_NAME.as_ptr().cast(),
            flags: 0,
            attributes,
            reserved: 0,
            reserved_ptrs: [ptr::null_mut(); 7],
        }
    }

    struct Attributes(*mut sys::GHashTable);

    impl Attributes {
        fn new() -> Result<Self, StoreFailure> {
            unsafe {
                let table = sys::g_hash_table_new_full(
                    Some(sys::g_str_hash),
                    Some(sys::g_str_equal),
                    Some(sys::g_free),
                    Some(sys::g_free),
                );
                if table.is_null() {
                    return Err(StoreFailure::Unavailable);
                }
                let table = Self(table);
                for (key, value) in [
                    (ATTR_NAMESPACE, ATTR_NAMESPACE_VALUE),
                    (ATTR_RECORD, ATTR_RECORD_VALUE),
                ] {
                    let key = sys::g_strdup(key.as_ptr().cast());
                    let value = sys::g_strdup(value.as_ptr().cast());
                    if key.is_null() || value.is_null() {
                        if !key.is_null() {
                            sys::g_free(key.cast());
                        }
                        if !value.is_null() {
                            sys::g_free(value.cast());
                        }
                        return Err(StoreFailure::Unavailable);
                    }
                    sys::g_hash_table_insert(table.0, key.cast(), value.cast());
                }
                Ok(table)
            }
        }

        fn raw(&self) -> *mut sys::GHashTable {
            self.0
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            unsafe { sys::g_hash_table_destroy(self.0) };
        }
    }

    /// Owns a password returned by `secret_password_lookupv_sync`.
    ///
    /// libsecret 0.21.8.2 (`/usr/lib/libsecret-1.so.0`,
    /// `/usr/include/libsecret-1/libsecret/secret-password.h`):
    /// `secret_password_wipe` only overwrites the buffer and returns, while
    /// `secret_password_free` wipes and forwards to the allocator. A lookup
    /// result must therefore be released with `secret_password_free` exactly
    /// once; this guard is that ownership.
    struct OwnedPassword(*mut c_char);

    impl OwnedPassword {
        fn from_raw(pointer: *mut c_char) -> Self {
            Self(pointer)
        }

        fn as_bytes(&self) -> Option<&[u8]> {
            if self.0.is_null() {
                None
            } else {
                Some(unsafe { CStr::from_ptr(self.0) }.to_bytes())
            }
        }
    }

    impl Drop for OwnedPassword {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // Wipes, then frees. Never pair with `secret_password_wipe`
                // for lookup ownership (that leaks the allocation).
                unsafe { sys::secret_password_free(self.0) };
            }
        }
    }

    fn nul_terminated(record: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreFailure> {
        if record.contains(&0) {
            return Err(StoreFailure::Refused);
        }
        let mut buffer = Zeroizing::new(Vec::with_capacity(record.len() + 1));
        buffer.extend_from_slice(record);
        buffer.push(0);
        Ok(buffer)
    }

    fn take_failure(error: &mut *mut sys::GError) -> Option<StoreFailure> {
        if error.is_null() {
            return None;
        }
        let failure = classify(*error);
        unsafe { sys::g_error_free(*error) };
        *error = ptr::null_mut();
        Some(failure)
    }

    fn is_no_such_object(error: *mut sys::GError) -> bool {
        if error.is_null() {
            return false;
        }
        let (domain, code) = unsafe { ((*error).domain, (*error).code) };
        domain_name(domain) == Some("secret-error-quark") && code == 3
    }

    fn classify(error: *mut sys::GError) -> StoreFailure {
        if error.is_null() {
            return StoreFailure::Refused;
        }
        let (domain, code) = unsafe { ((*error).domain, (*error).code) };
        match domain_name(domain) {
            Some("secret-error-quark") => match code {
                // SECRET_ERROR_IS_LOCKED
                2 => StoreFailure::Locked,
                // Protocol/schema/file-shape failures.
                5..=9 => StoreFailure::Corrupt,
                _ => StoreFailure::Refused,
            },
            Some("g-io-error-quark") => match code {
                // G_IO_ERROR_CANCELLED (watchdog or peer cancelled).
                19 => StoreFailure::TimedOut,
                // DBus/no-service/unsupported errors.
                _ => StoreFailure::Unavailable,
            },
            Some("g-dbus-error-quark") => match code {
                // G_DBUS_ERROR_ACCESS_DENIED
                9 => StoreFailure::Refused,
                _ => StoreFailure::Unavailable,
            },
            _ => StoreFailure::Refused,
        }
    }

    fn domain_name(domain: u32) -> Option<&'static str> {
        let name = unsafe { sys::g_quark_to_string(domain) };
        if name.is_null() {
            return None;
        }
        unsafe { CStr::from_ptr(name) }.to_str().ok()
    }

    /// Watchdog that cancels a native call after `timeout`.
    struct CancelGuard {
        cancellable: *mut sys::GCancellable,
        finished: Option<mpsc::Sender<()>>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl CancelGuard {
        fn new(timeout: Duration) -> Result<Self, StoreFailure> {
            let timeout = clamp_timeout(timeout);
            unsafe {
                // Never run a native call without an armed watchdog.
                let cancellable = sys::g_cancellable_new();
                if cancellable.is_null() {
                    return Err(StoreFailure::Unavailable);
                }
                // GCancellable is safe to cancel/unref from another thread.
                // Keep one reference for the worker and hand it over as usize
                // so the closure is `Send`.
                let worker_reference = sys::g_object_ref(cancellable.cast());
                if worker_reference.is_null() {
                    sys::g_object_unref(cancellable.cast());
                    return Err(StoreFailure::Unavailable);
                }
                let worker_reference = worker_reference as usize;
                let cleanup_reference = worker_reference;
                let (finished, wait) = mpsc::channel();
                let spawned = thread::Builder::new()
                    .name("kelp-session-secret-timeout".to_owned())
                    .spawn(move || {
                        let _ = wait.recv_timeout(timeout);
                        let pointer = worker_reference as *mut c_void;
                        sys::g_cancellable_cancel(pointer.cast());
                        sys::g_object_unref(pointer);
                    });
                match spawned {
                    Ok(worker) => Ok(Self {
                        cancellable,
                        finished: Some(finished),
                        worker: Some(worker),
                    }),
                    Err(_) => {
                        // The closure was dropped with the spawn error; release
                        // its reference and the caller's reference.
                        sys::g_object_unref(cleanup_reference as *mut c_void);
                        sys::g_object_unref(cancellable.cast());
                        Err(StoreFailure::Unavailable)
                    }
                }
            }
        }

        fn raw(&self) -> *mut sys::GCancellable {
            self.cancellable
        }
    }

    impl Drop for CancelGuard {
        fn drop(&mut self) {
            if let Some(finished) = self.finished.take() {
                let _ = finished.send(());
            }
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            if !self.cancellable.is_null() {
                unsafe { sys::g_object_unref(self.cancellable.cast()) };
            }
        }
    }

    mod sys {
        use std::os::raw::{c_char, c_int, c_uint, c_void};

        #[repr(C)]
        pub struct GError {
            pub domain: c_uint,
            pub code: c_int,
            pub message: *mut c_char,
        }

        #[repr(C)]
        pub struct GCancellable {
            _private: [u8; 0],
        }

        #[repr(C)]
        pub struct GHashTable {
            _private: [u8; 0],
        }

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct SecretSchemaAttribute {
            pub name: *const c_char,
            pub type_: c_int,
        }

        #[repr(C)]
        pub struct SecretSchema {
            pub name: *const c_char,
            pub flags: c_int,
            pub attributes: [SecretSchemaAttribute; 32],
            pub reserved: c_int,
            pub reserved_ptrs: [*mut c_void; 7],
        }

        #[link(name = "secret-1")]
        extern "C" {
            pub fn secret_password_storev_sync(
                schema: *const SecretSchema,
                attributes: *mut GHashTable,
                collection: *const c_char,
                label: *const c_char,
                password: *const c_char,
                cancellable: *mut GCancellable,
                error: *mut *mut GError,
            ) -> c_int;

            pub fn secret_password_lookupv_sync(
                schema: *const SecretSchema,
                attributes: *mut GHashTable,
                cancellable: *mut GCancellable,
                error: *mut *mut GError,
            ) -> *mut c_char;

            pub fn secret_password_clearv_sync(
                schema: *const SecretSchema,
                attributes: *mut GHashTable,
                cancellable: *mut GCancellable,
                error: *mut *mut GError,
            ) -> c_int;

            pub fn secret_password_free(password: *mut c_char);
        }

        #[link(name = "glib-2.0")]
        extern "C" {
            pub fn g_hash_table_new_full(
                hash_func: Option<unsafe extern "C" fn(*const c_void) -> c_uint>,
                key_equal_func: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> c_int>,
                key_destroy_func: Option<unsafe extern "C" fn(*mut c_void)>,
                value_destroy_func: Option<unsafe extern "C" fn(*mut c_void)>,
            ) -> *mut GHashTable;

            pub fn g_hash_table_insert(
                table: *mut GHashTable,
                key: *mut c_void,
                value: *mut c_void,
            );

            pub fn g_hash_table_destroy(table: *mut GHashTable);

            pub fn g_strdup(value: *const c_char) -> *mut c_char;

            pub fn g_free(memory: *mut c_void);

            pub fn g_error_free(error: *mut GError);

            pub fn g_quark_to_string(quark: c_uint) -> *const c_char;

            pub fn g_str_hash(value: *const c_void) -> c_uint;

            pub fn g_str_equal(first: *const c_void, second: *const c_void) -> c_int;
        }

        #[link(name = "gobject-2.0")]
        extern "C" {
            pub fn g_object_ref(object: *mut c_void) -> *mut c_void;
            pub fn g_object_unref(object: *mut c_void);
        }

        #[link(name = "gio-2.0")]
        extern "C" {
            pub fn g_cancellable_new() -> *mut GCancellable;
            pub fn g_cancellable_cancel(cancellable: *mut GCancellable);
        }
    }
}

#[cfg(test)]
mod tests;
