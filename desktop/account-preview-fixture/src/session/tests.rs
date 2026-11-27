use super::*;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use zeroize::Zeroizing;

const SUBJECT: &str = "acct_0123456789abcdef";
const SESSION_ID: &str = "sess_0123456789abcdef";
const REFRESH: &str = "rt_0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Default)]
struct FakeState {
    record: Option<Vec<u8>>,
    fail_read: Option<StoreFailure>,
    fail_write: Option<StoreFailure>,
    fail_clear: Option<StoreFailure>,
    reads: usize,
    writes: usize,
    clears: usize,
    written: Vec<Vec<u8>>,
}

#[derive(Clone, Default)]
struct FakeBackend {
    state: Rc<RefCell<FakeState>>,
}

impl FakeBackend {
    fn seeded(bytes: &[u8]) -> Self {
        let backend = Self::default();
        backend.state.borrow_mut().record = Some(bytes.to_vec());
        backend
    }

    fn fail_write(&self, failure: StoreFailure) {
        self.state.borrow_mut().fail_write = Some(failure);
    }

    fn fail_clear(&self, failure: StoreFailure) {
        self.state.borrow_mut().fail_clear = Some(failure);
    }

    fn fail_read(&self, failure: StoreFailure) {
        self.state.borrow_mut().fail_read = Some(failure);
    }

    fn repair(&self) {
        let mut state = self.state.borrow_mut();
        state.fail_read = None;
        state.fail_write = None;
        state.fail_clear = None;
    }

    fn record(&self) -> Option<Vec<u8>> {
        self.state.borrow().record.clone()
    }

    fn counts(&self) -> (usize, usize, usize) {
        let state = self.state.borrow();
        (state.reads, state.writes, state.clears)
    }

    fn written(&self) -> Vec<Vec<u8>> {
        self.state.borrow().written.clone()
    }
}

impl SessionRecordBackend for FakeBackend {
    fn read(&mut self) -> Result<Option<Zeroizing<Vec<u8>>>, StoreFailure> {
        let mut state = self.state.borrow_mut();
        state.reads += 1;
        if let Some(failure) = state.fail_read {
            return Err(failure);
        }
        Ok(state
            .record
            .as_ref()
            .map(|record| Zeroizing::new(record.clone())))
    }

    fn write(&mut self, record: &[u8]) -> Result<(), StoreFailure> {
        let mut state = self.state.borrow_mut();
        state.writes += 1;
        state.written.push(record.to_vec());
        if let Some(failure) = state.fail_write {
            return Err(failure);
        }
        state.record = Some(record.to_vec());
        Ok(())
    }

    fn clear(&mut self) -> Result<(), StoreFailure> {
        let mut state = self.state.borrow_mut();
        state.clears += 1;
        if let Some(failure) = state.fail_clear {
            return Err(failure);
        }
        state.record = None;
        Ok(())
    }
}

fn session() -> StoredSession {
    StoredSession::new(SUBJECT, SESSION_ID, REFRESH).expect("test session is within bounds")
}

fn encoded_session() -> Vec<u8> {
    serde_json::json!({
        "v": 1,
        "k": "session",
        "subject": SUBJECT,
        "session_id": SESSION_ID,
        "refresh_token": REFRESH,
    })
    .to_string()
    .into_bytes()
}

#[test]
fn stored_session_accepts_bounded_opaque_fields() {
    let stored = session();
    assert_eq!(stored.subject(), SUBJECT);
    assert_eq!(stored.session_id(), SESSION_ID);
    assert_eq!(stored.refresh_token(), REFRESH);
}

#[test]
fn stored_session_accepts_exact_size_limits() {
    let subject = "s".repeat(MAX_SUBJECT_BYTES);
    let session_id = "i".repeat(MAX_SESSION_ID_BYTES);
    let refresh = "r".repeat(MAX_REFRESH_TOKEN_BYTES);
    let stored = StoredSession::new(&subject, &session_id, &refresh)
        .expect("fields at the documented limits are accepted");
    assert_eq!(stored.refresh_token().len(), MAX_REFRESH_TOKEN_BYTES);
}

#[test]
fn stored_session_rejects_empty_fields() {
    assert_eq!(
        StoredSession::new("", SESSION_ID, REFRESH).unwrap_err(),
        SessionError::InvalidSubject
    );
    assert_eq!(
        StoredSession::new(SUBJECT, "", REFRESH).unwrap_err(),
        SessionError::InvalidSessionId
    );
    assert_eq!(
        StoredSession::new(SUBJECT, SESSION_ID, "").unwrap_err(),
        SessionError::InvalidRefreshToken
    );
}

#[test]
fn stored_session_rejects_non_opaque_bytes() {
    assert_eq!(
        StoredSession::new("acct with space", SESSION_ID, REFRESH).unwrap_err(),
        SessionError::InvalidSubject
    );
    assert_eq!(
        StoredSession::new(SUBJECT, "sess\nline", REFRESH).unwrap_err(),
        SessionError::InvalidSessionId
    );
    assert_eq!(
        StoredSession::new(SUBJECT, SESSION_ID, "rt_\u{00e9}").unwrap_err(),
        SessionError::InvalidRefreshToken
    );
}

#[test]
fn stored_session_rejects_oversized_fields() {
    let subject = "s".repeat(MAX_SUBJECT_BYTES + 1);
    let session_id = "i".repeat(MAX_SESSION_ID_BYTES + 1);
    let refresh = "r".repeat(MAX_REFRESH_TOKEN_BYTES + 1);
    assert_eq!(
        StoredSession::new(&subject, SESSION_ID, REFRESH).unwrap_err(),
        SessionError::SubjectTooLong
    );
    assert_eq!(
        StoredSession::new(SUBJECT, &session_id, REFRESH).unwrap_err(),
        SessionError::SessionIdTooLong
    );
    assert_eq!(
        StoredSession::new(SUBJECT, SESSION_ID, &refresh).unwrap_err(),
        SessionError::RefreshTokenTooLong
    );
}

#[test]
fn stored_session_debug_redacts_every_secret() {
    let debug = format!("{:?}", session());
    assert!(!debug.contains(REFRESH));
    assert!(!debug.contains(SUBJECT));
    assert!(!debug.contains(SESSION_ID));
    assert!(debug.contains("redacted"));

    let lookup = CredentialLookup::Credential(session());
    let debug = format!("{lookup:?}");
    assert!(!debug.contains(REFRESH));
    assert!(debug.contains("redacted"));
}

#[test]
fn error_messages_are_fixed_and_secret_free() {
    let cases = [
        (
            SessionError::InvalidSubject,
            "session subject is empty or not bounded opaque ASCII",
        ),
        (SessionError::SubjectTooLong, "session subject is too long"),
        (
            SessionError::InvalidSessionId,
            "session identifier is empty or not bounded opaque ASCII",
        ),
        (
            SessionError::SessionIdTooLong,
            "session identifier is too long",
        ),
        (
            SessionError::InvalidRefreshToken,
            "refresh credential is empty or not bounded opaque ASCII",
        ),
        (
            SessionError::RefreshTokenTooLong,
            "refresh credential is too long",
        ),
        (
            SessionError::StorageUnavailable,
            "session storage is unavailable",
        ),
        (SessionError::StorageLocked, "session storage is locked"),
        (
            SessionError::StorageRefused,
            "session storage refused the request",
        ),
        (
            SessionError::StorageTimedOut,
            "session storage did not respond in time",
        ),
        (
            SessionError::StoredRecordCorrupt,
            "stored session record is not valid",
        ),
        (
            SessionError::StoredRecordOversized,
            "stored session record is too large",
        ),
        (
            SessionError::StoredRecordUnsupported,
            "stored session record version is not supported",
        ),
        (
            SessionError::RunOnlySessionActive,
            "a run-only session is active; stored credentials are not read",
        ),
        (
            SessionError::SessionInMemory,
            "a session is already held in memory",
        ),
        (
            SessionError::SignedOutNotPersisted,
            "signed-out state could not be saved",
        ),
    ];
    for (error, message) in cases {
        assert_eq!(error.to_string(), message);
        assert!(!error.to_string().contains(REFRESH));
        assert!(!error.to_string().contains(SUBJECT));
    }
}

#[test]
fn run_only_never_touches_backend() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());

    vault.run_only(session());

    assert_eq!(vault.retention(), Some(Retention::RunOnly));
    assert_eq!(
        vault.session().expect("run-only session").refresh_token(),
        REFRESH
    );
    assert_eq!(backend.counts(), (0, 0, 0));
}

#[test]
fn run_only_blocks_credential_lookup_without_reading() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());
    vault.run_only(session());

    assert_eq!(
        vault.load().unwrap_err(),
        SessionError::RunOnlySessionActive
    );
    assert_eq!(backend.counts(), (0, 0, 0));
}

#[test]
fn remember_writes_only_refresh_metadata() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());

    vault.remember(session()).expect("remember succeeds");
    assert_eq!(vault.retention(), Some(Retention::Remember));
    assert_eq!(backend.counts(), (0, 1, 0));

    let written = backend.written();
    assert_eq!(written.len(), 1);
    assert!(written[0].len() <= MAX_RECORD_BYTES);
    let text = std::str::from_utf8(&written[0]).expect("record is UTF-8 JSON");
    let value: serde_json::Value = serde_json::from_str(text).expect("record is JSON");
    let object = value.as_object().expect("record is an object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["k", "refresh_token", "session_id", "subject", "v"]);
    assert_eq!(object["v"], serde_json::json!(1));
    assert_eq!(object["k"], serde_json::json!("session"));
    assert_eq!(object["subject"], serde_json::json!(SUBJECT));
    assert_eq!(object["session_id"], serde_json::json!(SESSION_ID));
    assert_eq!(object["refresh_token"], serde_json::json!(REFRESH));
    for forbidden in ["access_token", "id_token", "token_type", "expires_at"] {
        assert!(
            !text.contains(forbidden),
            "record must not persist {forbidden}"
        );
    }
}

#[test]
fn run_only_leaves_an_existing_persisted_item_untouched() {
    let backend = FakeBackend::seeded(&encoded_session());
    let mut vault = SessionVault::new(backend.clone());

    vault.run_only(session());

    // RunOnly performs no read/write/clear. The older item stays; the caller
    // must never claim this run-only sign-in replaced it.
    assert_eq!(backend.counts(), (0, 0, 0));
    assert_eq!(backend.record().expect("old record"), encoded_session());
    assert_eq!(vault.retention(), Some(Retention::RunOnly));
}

#[test]
fn remember_replaces_previous_session_explicitly() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());
    vault.remember(session()).expect("first remember");
    vault.remember(session()).expect("second remember");
    assert_eq!(backend.counts(), (0, 2, 0));
    assert_eq!(vault.session().expect("session").refresh_token(), REFRESH);
}

#[test]
fn load_distinguishes_absent_signed_out_and_credential() {
    let empty = FakeBackend::default();
    let mut absent = SessionVault::new(empty.clone());
    assert_eq!(absent.load().expect("load"), CredentialLookup::Absent);
    assert_eq!(empty.counts(), (1, 0, 0));

    let stored = FakeBackend::seeded(&encoded_session());
    let mut loaded = SessionVault::new(stored.clone());
    match loaded.load().expect("load") {
        CredentialLookup::Credential(credential) => {
            assert_eq!(credential.subject(), SUBJECT);
            assert_eq!(credential.session_id(), SESSION_ID);
            assert_eq!(credential.refresh_token(), REFRESH);
        }
        other => panic!("expected a stored credential, got {other:?}"),
    }
    assert_eq!(stored.counts(), (1, 0, 0));

    let signed_out = FakeBackend::seeded(TOMBSTONE_RECORD);
    let mut tombstoned = SessionVault::new(signed_out.clone());
    assert_eq!(
        tombstoned.load().expect("load"),
        CredentialLookup::SignedOut
    );
    assert_eq!(signed_out.counts(), (1, 0, 0));
}

#[test]
fn load_never_writes_or_seeds_storage() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());
    vault.load().expect("empty lookup");
    vault.load().expect("empty lookup again");
    assert_eq!(backend.counts(), (2, 0, 0));
    assert!(backend.record().is_none());
}

#[test]
fn load_refuses_records_that_are_not_valid_json() {
    for seed in [b"not json".as_slice(), b"null".as_slice(), b"[]".as_slice()] {
        let backend = FakeBackend::seeded(seed);
        let mut vault = SessionVault::new(backend.clone());
        assert_eq!(
            vault.load().unwrap_err(),
            SessionError::StoredRecordCorrupt,
            "seed {:?}",
            String::from_utf8_lossy(seed)
        );
        assert_eq!(backend.counts(), (1, 0, 0));
    }
}

#[test]
fn load_refuses_empty_records() {
    let backend = FakeBackend::seeded(b"");
    let mut vault = SessionVault::new(backend);
    assert_eq!(vault.load().unwrap_err(), SessionError::StoredRecordCorrupt);
}

#[test]
fn load_refuses_oversized_records() {
    let seed = vec![b'x'; MAX_RECORD_BYTES + 1];
    let backend = FakeBackend::seeded(&seed);
    let mut vault = SessionVault::new(backend.clone());
    assert_eq!(
        vault.load().unwrap_err(),
        SessionError::StoredRecordOversized
    );
    assert_eq!(backend.counts(), (1, 0, 0));
}

#[test]
fn load_refuses_unknown_record_versions() {
    let seed = br#"{"v":2,"k":"signed_out"}"#;
    let backend = FakeBackend::seeded(seed);
    let mut vault = SessionVault::new(backend.clone());
    assert_eq!(
        vault.load().unwrap_err(),
        SessionError::StoredRecordUnsupported
    );
    assert_eq!(backend.counts(), (1, 0, 0));
}

#[test]
fn load_refuses_unknown_record_fields() {
    let seeds = [
        br#"{"v":1,"k":"session","subject":"a","session_id":"b","refresh_token":"c","access_token":"d"}"#.as_slice(),
        br#"{"v":1,"k":"signed_out","refresh_token":"c"}"#.as_slice(),
        br#"{"v":1,"k":"session","subject":"a","session_id":"b","refresh_token":"c","extra":1}"#.as_slice(),
        br#"{"v":1,"k":"other"}"#.as_slice(),
        br#"{"v":1,"k":"signed_out","k":"session"}"#.as_slice(),
    ];
    for seed in seeds {
        let backend = FakeBackend::seeded(seed);
        let mut vault = SessionVault::new(backend);
        assert_eq!(
            vault.load().unwrap_err(),
            SessionError::StoredRecordCorrupt,
            "seed {:?}",
            String::from_utf8_lossy(seed)
        );
    }
}

#[test]
fn load_refuses_positional_arrays_for_the_record_struct() {
    // A derived Serde struct can otherwise deserialize from a JSON array by
    // position. The stored format is an object only.
    let populated_array =
        serde_json::json!([1, "session", SUBJECT, SESSION_ID, REFRESH]).to_string();
    let signed_out_array = serde_json::json!([1, "signed_out", null, null, null]).to_string();
    for seed in [populated_array, signed_out_array] {
        let backend = FakeBackend::seeded(seed.as_bytes());
        let mut vault = SessionVault::new(backend.clone());
        assert_eq!(
            vault.load().unwrap_err(),
            SessionError::StoredRecordCorrupt,
            "seed {seed}"
        );
        assert_eq!(backend.counts(), (1, 0, 0));
    }
}

#[test]
fn failed_remember_preserves_the_previous_in_memory_and_persisted_session() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());
    vault.remember(session()).expect("remember old session");

    let replacement =
        StoredSession::new("acct_other", "sess_other", "rt_other").expect("replacement");
    backend.fail_write(StoreFailure::Locked);
    assert_eq!(
        vault.remember(replacement).unwrap_err(),
        SessionError::StorageLocked
    );

    let held = vault.session().expect("old session stays in memory");
    assert_eq!(held.subject(), SUBJECT);
    assert_eq!(held.session_id(), SESSION_ID);
    assert_eq!(held.refresh_token(), REFRESH);
    assert_eq!(vault.retention(), Some(Retention::Remember));

    // The persisted item is still the old record, untouched by the failed write.
    let mut restarted = SessionVault::new(backend.clone());
    match restarted.load().expect("load old record") {
        CredentialLookup::Credential(credential) => {
            assert_eq!(credential.refresh_token(), REFRESH);
        }
        other => panic!("expected the old credential, got {other:?}"),
    }
    assert_eq!(backend.counts(), (1, 2, 0));
}

#[test]
fn load_refuses_incomplete_session_records() {
    let seed = br#"{"v":1,"k":"session","subject":"a","session_id":"b"}"#;
    let backend = FakeBackend::seeded(seed);
    let mut vault = SessionVault::new(backend);
    assert_eq!(vault.load().unwrap_err(), SessionError::StoredRecordCorrupt);
}

#[test]
fn load_refuses_out_of_bounds_decoded_fields() {
    let subject = "s".repeat(MAX_SUBJECT_BYTES + 1);
    let seed = serde_json::json!({
        "v": 1,
        "k": "session",
        "subject": subject,
        "session_id": SESSION_ID,
        "refresh_token": REFRESH,
    })
    .to_string();
    let backend = FakeBackend::seeded(seed.as_bytes());
    let mut vault = SessionVault::new(backend);
    assert_eq!(vault.load().unwrap_err(), SessionError::StoredRecordCorrupt);
}

#[test]
fn load_fails_closed_on_every_backend_failure() {
    let cases = [
        (StoreFailure::Unavailable, SessionError::StorageUnavailable),
        (StoreFailure::Locked, SessionError::StorageLocked),
        (StoreFailure::Refused, SessionError::StorageRefused),
        (StoreFailure::TimedOut, SessionError::StorageTimedOut),
        (StoreFailure::Corrupt, SessionError::StoredRecordCorrupt),
    ];
    for (failure, expected) in cases {
        let backend = FakeBackend::default();
        backend.fail_read(failure);
        let mut vault = SessionVault::new(backend.clone());
        assert_eq!(vault.load().unwrap_err(), expected, "{failure:?}");
        assert!(vault.session().is_none());
        assert_eq!(backend.counts(), (1, 0, 0));
    }
}

#[test]
fn remember_failure_never_downgrades_to_run_only_or_plaintext() {
    let backend = FakeBackend::default();
    backend.fail_write(StoreFailure::Locked);
    let mut vault = SessionVault::new(backend.clone());

    assert_eq!(
        vault.remember(session()).unwrap_err(),
        SessionError::StorageLocked
    );
    assert!(vault.session().is_none());
    assert_eq!(vault.retention(), None);
    assert_eq!(backend.counts(), (0, 1, 0));
    assert!(backend.record().is_none());
}

#[test]
fn load_refuses_to_mix_with_a_session_already_in_memory() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());
    vault.remember(session()).expect("remember");
    assert_eq!(vault.load().unwrap_err(), SessionError::SessionInMemory);
    assert_eq!(backend.counts(), (0, 1, 0));
}

#[test]
fn sign_out_clears_memory_and_writes_a_tombstone() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());
    vault.remember(session()).expect("remember");

    assert_eq!(
        vault.sign_out().expect("sign out"),
        SignOutOutcome::Tombstoned
    );
    assert!(vault.session().is_none());
    assert_eq!(vault.retention(), None);
    assert_eq!(backend.record().expect("tombstone"), TOMBSTONE_RECORD);
    assert_eq!(backend.counts(), (0, 2, 0));

    // The live vault refuses to treat its signed-out state as a lookup.
    assert_eq!(
        vault.load().expect("load after sign out"),
        CredentialLookup::SignedOut
    );
    let (reads, _, _) = backend.counts();
    assert_eq!(reads, 0, "the in-process latch must not read storage");

    // A fresh process sees the persisted tombstone and still refuses the old item.
    let mut restarted = SessionVault::new(backend.clone());
    assert_eq!(
        restarted.load().expect("load after restart"),
        CredentialLookup::SignedOut
    );
    assert_eq!(backend.counts(), (1, 2, 0));
}

#[test]
fn sign_out_falls_back_to_deletion_when_tombstone_write_fails() {
    let backend = FakeBackend::seeded(&encoded_session());
    let mut vault = SessionVault::new(backend.clone());
    vault.run_only(session());
    backend.fail_write(StoreFailure::Locked);

    assert_eq!(vault.sign_out().expect("sign out"), SignOutOutcome::Deleted);
    assert!(vault.session().is_none());
    assert!(backend.record().is_none());
    assert_eq!(backend.counts(), (0, 1, 1));

    let mut restarted = SessionVault::new(backend.clone());
    assert_eq!(
        restarted.load().expect("load after restart"),
        CredentialLookup::Absent
    );
}

#[test]
fn sign_out_reports_that_signed_out_state_could_not_be_saved() {
    let backend = FakeBackend::seeded(&encoded_session());
    let mut vault = SessionVault::new(backend.clone());
    vault.run_only(session());
    backend.fail_write(StoreFailure::Locked);
    backend.fail_clear(StoreFailure::Locked);

    assert_eq!(
        vault.sign_out().unwrap_err(),
        SessionError::SignedOutNotPersisted
    );
    // Memory is cleared and the process-local latch refuses reuse.
    assert!(vault.session().is_none());
    assert_eq!(
        vault.load().expect("local latch"),
        CredentialLookup::SignedOut
    );
    assert_eq!(backend.counts(), (0, 1, 1));

    // KNOWN LIMIT: if both the tombstone and deletion fail, nothing can be
    // persisted; a restarted process may reopen the old credential. The error
    // above is the only signal and must block a "signed out" claim.
    backend.repair();
    let mut restarted = SessionVault::new(backend.clone());
    match restarted.load().expect("load after failed sign out") {
        CredentialLookup::Credential(credential) => {
            assert_eq!(credential.refresh_token(), REFRESH)
        }
        other => panic!("expected the undisputed old credential, got {other:?}"),
    }
}

#[test]
fn a_new_explicit_adoption_clears_the_signed_out_latch() {
    let backend = FakeBackend::default();
    let mut vault = SessionVault::new(backend.clone());
    vault.remember(session()).expect("remember");
    vault.sign_out().expect("sign out");
    vault.run_only(session());
    assert_eq!(
        vault.load().unwrap_err(),
        SessionError::RunOnlySessionActive
    );
    assert_eq!(vault.retention(), Some(Retention::RunOnly));
}

// --- Native adapter guard -------------------------------------------------
//
// The ignored native roundtrip test may only run inside the parent's
// disposable bubblewrap context. The guard is pure so it can be unit tested
// without touching the process environment or the real keyring.

const PRIVATE_HOME: &str = "/work/home";
const PRIVATE_RUNTIME_DIR: &str = "/work/run";
const PRIVATE_KEYRING_CONTROL: &str = "/work/keyring";
const PRIVATE_BUS_PREFIX: &str = "unix:path=/work/run/";

fn native_context_problem<F>(lookup: F) -> Option<&'static str>
where
    F: Fn(&str) -> Option<String>,
{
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
    if lookup("DISPLAY").is_some() {
        return Some("DISPLAY must not reach the host display");
    }
    if lookup("WAYLAND_DISPLAY").is_some() {
        return Some("WAYLAND_DISPLAY must not reach the host display");
    }
    None
}

fn private_context() -> HashMap<&'static str, String> {
    HashMap::from([
        ("HOME", PRIVATE_HOME.to_string()),
        ("XDG_RUNTIME_DIR", PRIVATE_RUNTIME_DIR.to_string()),
        ("GNOME_KEYRING_CONTROL", PRIVATE_KEYRING_CONTROL.to_string()),
        (
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/work/run/dbus-fixture".to_string(),
        ),
    ])
}

#[test]
fn native_guard_accepts_only_the_disposable_context() {
    let context = private_context();
    assert_eq!(
        native_context_problem(|key| context.get(key).cloned()),
        None
    );
}

#[test]
fn native_guard_rejects_every_host_context() {
    let reject = |mutate: &dyn Fn(&mut HashMap<&'static str, String>)| {
        let mut context = private_context();
        mutate(&mut context);
        let problem = native_context_problem(|key| context.get(key).cloned());
        assert!(problem.is_some(), "host context must be rejected");
    };

    reject(&|context| {
        context.insert("HOME", "/home/ansh".to_string());
    });
    reject(&|context| {
        context.remove("HOME");
    });
    reject(&|context| {
        context.insert("XDG_RUNTIME_DIR", "/run/user/1000".to_string());
    });
    reject(&|context| {
        context.remove("GNOME_KEYRING_CONTROL");
    });
    reject(&|context| {
        context.insert(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/run/user/1000/bus".to_string(),
        );
    });
    reject(&|context| {
        context.remove("DBUS_SESSION_BUS_ADDRESS");
    });
    reject(&|context| {
        context.insert("DISPLAY", ":0".to_string());
    });
    reject(&|context| {
        context.insert("WAYLAND_DISPLAY", "wayland-0".to_string());
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_timeout_is_clamped_to_a_bounded_window() {
    use std::time::Duration;

    use super::secret_service::{clamp_timeout, MAX_NATIVE_TIMEOUT, MIN_NATIVE_TIMEOUT};

    assert_eq!(clamp_timeout(Duration::ZERO), MIN_NATIVE_TIMEOUT);
    assert_eq!(clamp_timeout(Duration::from_millis(5)), MIN_NATIVE_TIMEOUT);
    assert_eq!(
        clamp_timeout(Duration::from_secs(10)),
        Duration::from_secs(10)
    );
    assert_eq!(clamp_timeout(Duration::from_secs(3600)), MAX_NATIVE_TIMEOUT);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux Secret Service roundtrip; requires the parent's disposable bubblewrap keyring context (HOME=/work/home, XDG_RUNTIME_DIR=/work/run, GNOME_KEYRING_CONTROL=/work/keyring, DBUS_SESSION_BUS_ADDRESS=unix:path=/work/run/..., no DISPLAY/WAYLAND_DISPLAY)"]
fn native_secret_service_roundtrip_in_disposable_context() {
    // Guard before any native call. If the context is not the parent's
    // disposable one, skip without touching D-Bus or the real keyring.
    if native_context_problem(|key| std::env::var(key).ok()).is_some() {
        eprintln!("skipping native roundtrip: not in the disposable keyring context");
        return;
    }

    let backend = secret_service::SecretServiceBackend::new();
    let mut vault = SessionVault::new(backend);
    vault.sign_out().expect("start from a tombstone");

    let mut vault = SessionVault::new(secret_service::SecretServiceBackend::new());
    vault
        .remember(session())
        .expect("store in disposable keyring");

    let mut reopened = SessionVault::new(secret_service::SecretServiceBackend::new());
    match reopened.load().expect("load from disposable keyring") {
        CredentialLookup::Credential(credential) => {
            assert_eq!(credential.subject(), SUBJECT);
            assert_eq!(credential.session_id(), SESSION_ID);
            assert_eq!(credential.refresh_token(), REFRESH);
        }
        other => panic!("expected the stored credential, got {other:?}"),
    }

    let mut cleanup = SessionVault::new(secret_service::SecretServiceBackend::new());
    assert_eq!(
        cleanup.sign_out().expect("tombstone in disposable keyring"),
        SignOutOutcome::Tombstoned
    );
    let mut restarted = SessionVault::new(secret_service::SecretServiceBackend::new());
    assert_eq!(
        restarted.load().expect("load tombstone"),
        CredentialLookup::SignedOut
    );
}
