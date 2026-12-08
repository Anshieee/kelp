//! Behavioral tests for the app-agnostic setup flow core.
//!
//! Every fixture is a private temporary directory. The real [`SetupStore`] is
//! used everywhere: success cases assert the marker on disk through a freshly
//! opened store, refusal cases assert the exact on-disk bytes and inode, and
//! the guarded `T` is a drop-counting fixture so the "drop the session when
//! saving fails" rule is observable rather than assumed. Tests never read the
//! process environment, never execute a runtime, and never touch a real
//! application config directory.

use super::*;

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::local_admission::{admit_and_launch, LocalAdmissionSource, StartError};
use crate::setup_state::{SavedLocal, SetupStore};

const STATE_NAME: &str = "local-setup.json";
const TEMP_NAME: &str = "local-setup.json.tmp";
const DIGEST_A: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const DIGEST_B: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VERIFIED: &str = "/verified/bin/python3.12";

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kelp setup flow {label} {}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        ));
        fs::create_dir_all(&path).expect("create temp root");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("temp root mode");
        Self(path)
    }

    fn config(&self) -> PathBuf {
        self.0.join("config")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A guarded local session fixture: its drop is the observable "runtime was
/// closed and reaped" signal required on the save-failure path.
#[derive(Debug)]
struct Guarded {
    drops: Rc<Cell<usize>>,
}

impl Drop for Guarded {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

/// Records how the flow drives the two injected operations so tests can
/// distinguish "never verified", "verified but never started", and
/// "started with this freshly verified path".
#[derive(Default)]
struct Harness {
    verify_calls: Rc<Cell<usize>>,
    start_calls: Rc<RefCell<Vec<PathBuf>>>,
    drops: Rc<Cell<usize>>,
}

impl Harness {
    fn new() -> Self {
        Self::default()
    }

    fn verify(&self) -> impl FnOnce() -> Result<PathBuf, ()> + 'static {
        self.verify_at(VERIFIED)
    }

    fn verify_at(&self, runtime: &str) -> impl FnOnce() -> Result<PathBuf, ()> + 'static {
        let calls = Rc::clone(&self.verify_calls);
        let runtime = PathBuf::from(runtime);
        move || {
            calls.set(calls.get() + 1);
            Ok(runtime)
        }
    }

    fn verify_fails(&self) -> impl FnOnce() -> Result<PathBuf, ()> + 'static {
        let calls = Rc::clone(&self.verify_calls);
        move || {
            calls.set(calls.get() + 1);
            Err(())
        }
    }

    fn start_ok(&self) -> impl FnOnce(PathBuf) -> Result<Guarded, SetupStatus> + 'static {
        let calls = Rc::clone(&self.start_calls);
        let drops = Rc::clone(&self.drops);
        move |runtime| {
            calls.borrow_mut().push(runtime);
            Ok(Guarded { drops })
        }
    }

    fn start_fails(
        &self,
        status: SetupStatus,
    ) -> impl FnOnce(PathBuf) -> Result<Guarded, SetupStatus> + 'static {
        let calls = Rc::clone(&self.start_calls);
        move |runtime| {
            calls.borrow_mut().push(runtime);
            Err(status)
        }
    }

    fn verify_count(&self) -> usize {
        self.verify_calls.get()
    }

    fn start_paths(&self) -> Vec<PathBuf> {
        self.start_calls.borrow().clone()
    }

    fn dropped(&self) -> usize {
        self.drops.get()
    }
}

fn start_must_not_run() -> impl FnOnce(PathBuf) -> Result<Guarded, SetupStatus> {
    |_| panic!("a refused Local launch must not start the runtime")
}

fn assert_status<T: std::fmt::Debug>(outcome: SetupOutcome<T>, expected: SetupStatus) {
    match outcome {
        SetupOutcome::Status(status) => assert_eq!(status, expected),
        other => panic!("expected status {expected:?}, got {other:?}"),
    }
}

fn assert_hosted<T: std::fmt::Debug>(outcome: SetupOutcome<T>) {
    match outcome {
        SetupOutcome::Hosted => {}
        other => panic!("expected hosted, got {other:?}"),
    }
}

fn write_config_dir(config: &Path) {
    fs::create_dir_all(config).expect("create config directory");
    fs::set_permissions(config, fs::Permissions::from_mode(0o700)).expect("config mode");
}

fn remember(config: &Path, digest: &str) {
    write_config_dir(config);
    let store = SetupStore::open(config).expect("open setup store");
    store.remember_local(digest).expect("remember local setup");
}

fn write_raw_state(config: &Path, bytes: &[u8]) {
    write_config_dir(config);
    let path = config.join(STATE_NAME);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create state file");
    file.write_all(bytes).expect("write state file");
    file.sync_all().expect("sync state file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("state mode");
}

fn break_saves(config: &Path) {
    write_config_dir(config);
    // `remember_local` refuses a directory at its fixed temporary name, so the
    // guarded start succeeds and only the persistence step fails.
    fs::create_dir(config.join(TEMP_NAME)).expect("temp directory");
}

fn state_bytes(config: &Path) -> Option<Vec<u8>> {
    match fs::read(config.join(STATE_NAME)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read state: {error}"),
    }
}

fn state_inode(config: &Path) -> u64 {
    fs::metadata(config.join(STATE_NAME))
        .expect("state metadata")
        .ino()
}

fn read_saved(config: &Path) -> Option<SavedLocal> {
    let store = SetupStore::open(config).expect("open setup store");
    store.load().expect("load setup state")
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o7777
}

#[test]
fn verification_failure_returns_runtime_invalid_before_any_state_is_touched() {
    let temp = TempDir::new("verify first");
    let config = temp.config();
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    for action in [
        SetupAction::Inspect,
        SetupAction::ChooseLocal,
        SetupAction::Retry,
        SetupAction::UseHosted,
    ] {
        let outcome = flow.run::<Guarded>(action, harness.verify_fails(), start_must_not_run());
        assert_status(outcome, SetupStatus::RuntimeInvalid);
        assert!(
            !config.exists(),
            "verification failure must be decided before setup state is opened"
        );
    }

    assert_eq!(harness.verify_count(), 4);
}

#[test]
fn inspect_without_saved_state_returns_choose_and_does_not_start() {
    let temp = TempDir::new("inspect missing");
    let config = temp.config();
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run::<Guarded>(SetupAction::Inspect, harness.verify(), start_must_not_run());

    assert_status(outcome, SetupStatus::Choose);
    assert_eq!(harness.verify_count(), 1);
    assert!(harness.start_paths().is_empty());
    assert_eq!(state_bytes(&config), None);
    assert_eq!(mode(&config), 0o700);
}

#[derive(Clone, Copy)]
struct AdmissionSession;
struct AdmissionGrant;
#[derive(Debug, PartialEq, Eq)]
struct AdmissionAdapter;

struct AdmissionFixture<'a> {
    session: Option<AdmissionSession>,
    events: &'a RefCell<Vec<AdmissionEvent>>,
}

#[derive(Debug, PartialEq, Eq)]
enum AdmissionEvent {
    Verify,
    Session,
    Grant,
    Consent,
    Prepare,
    Launch,
}

impl LocalAdmissionSource for AdmissionFixture<'_> {
    type Session = AdmissionSession;
    type Grant = AdmissionGrant;
    type ReadyAdapter = AdmissionAdapter;

    fn current_session(&mut self) -> Option<AdmissionSession> {
        self.events.borrow_mut().push(AdmissionEvent::Session);
        self.session
    }

    fn eligible_grant(&mut self, _: &AdmissionSession) -> Option<AdmissionGrant> {
        self.events.borrow_mut().push(AdmissionEvent::Grant);
        Some(AdmissionGrant)
    }

    fn has_current_text_consent(&mut self, _: &AdmissionSession, _: &AdmissionGrant) -> bool {
        self.events.borrow_mut().push(AdmissionEvent::Consent);
        true
    }

    fn prepare_adapter(
        &mut self,
        _: &AdmissionSession,
        _: &AdmissionGrant,
    ) -> Result<AdmissionAdapter, ()> {
        self.events.borrow_mut().push(AdmissionEvent::Prepare);
        Ok(AdmissionAdapter)
    }
}

fn run_with_admission<T>(
    flow: &mut SetupFlow,
    action: SetupAction,
    verified: &Path,
    source: &mut AdmissionFixture<'_>,
    launch: impl FnOnce(PathBuf, AdmissionAdapter) -> Result<T, SetupStatus>,
) -> SetupOutcome<T> {
    let events = source.events;
    flow.run(
        action,
        || {
            events.borrow_mut().push(AdmissionEvent::Verify);
            Ok(verified.to_path_buf())
        },
        |runtime| {
            admit_and_launch(runtime, source, launch).map_err(|error| match error {
                StartError::Denied(_) => SetupStatus::ModelAccessUnavailable,
                StartError::Launch(status) => status,
            })
        },
    )
}

#[test]
fn fresh_inspect_and_explicit_hosted_verify_but_bypass_local_admission() {
    let temp = TempDir::new("admission bypass");
    let config = temp.config();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);
    let events = RefCell::new(Vec::new());
    let mut source = AdmissionFixture {
        session: None,
        events: &events,
    };

    for (action, expected) in [
        (
            SetupAction::Inspect,
            SetupOutcome::Status(SetupStatus::Choose),
        ),
        (SetupAction::UseHosted, SetupOutcome::Hosted),
    ] {
        let outcome = run_with_admission(
            &mut flow,
            action,
            Path::new(VERIFIED),
            &mut source,
            |_, _| -> Result<(), SetupStatus> { panic!("Local must not launch") },
        );
        assert_eq!(outcome, expected);
        assert_eq!(*events.borrow(), [AdmissionEvent::Verify]);
        assert_eq!(state_bytes(&config), None);
        events.borrow_mut().clear();
    }
}

#[test]
fn denied_choice_leaves_no_marker_and_retry_rechecks_before_first_success() {
    use AdmissionEvent::*;

    let temp = TempDir::new("admission retry");
    let config = temp.config();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);
    let events = RefCell::new(Vec::new());
    let mut source = AdmissionFixture {
        session: None,
        events: &events,
    };

    let outcome = run_with_admission(
        &mut flow,
        SetupAction::ChooseLocal,
        Path::new(VERIFIED),
        &mut source,
        |_, _| -> Result<(), SetupStatus> { panic!("denied Local must not launch") },
    );
    assert_status(outcome, SetupStatus::ModelAccessUnavailable);
    assert_eq!(*events.borrow(), [Verify, Session]);
    assert_eq!(state_bytes(&config), None);

    events.borrow_mut().clear();
    source.session = Some(AdmissionSession);
    let repaired = Path::new("/reverified/bin/python3.12");
    let outcome = run_with_admission(
        &mut flow,
        SetupAction::Retry,
        repaired,
        &mut source,
        |runtime, adapter| {
            events.borrow_mut().push(Launch);
            assert_eq!(runtime, repaired);
            assert_eq!(state_bytes(&config), None, "must not save before launch");
            Ok(adapter)
        },
    );
    assert_eq!(outcome, SetupOutcome::Local(AdmissionAdapter));
    assert_eq!(
        *events.borrow(),
        [Verify, Session, Grant, Consent, Prepare, Launch]
    );
    drop(flow);
    assert_eq!(
        read_saved(&config),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );
}

#[test]
fn remembered_pin_rechecks_admission_on_inspect_and_retry_without_rewriting() {
    let temp = TempDir::new("remembered admission refusal");
    let config = temp.config();
    remember(&config, DIGEST_B);
    let before = state_bytes(&config);
    let inode = state_inode(&config);
    let mut flow = SetupFlow::new(config.clone(), DIGEST_B);
    let events = RefCell::new(Vec::new());
    let mut source = AdmissionFixture {
        session: None,
        events: &events,
    };

    for action in [SetupAction::Inspect, SetupAction::Retry] {
        let outcome = run_with_admission(
            &mut flow,
            action,
            Path::new(VERIFIED),
            &mut source,
            |_, _| -> Result<(), SetupStatus> { panic!("denied Local must not launch") },
        );
        assert_status(outcome, SetupStatus::ModelAccessUnavailable);
        assert_eq!(
            *events.borrow(),
            [AdmissionEvent::Verify, AdmissionEvent::Session]
        );
        assert_eq!(state_bytes(&config), before);
        assert_eq!(state_inode(&config), inode);
        events.borrow_mut().clear();
    }
}

#[test]
fn choose_local_starts_the_verified_path_then_persists_the_marker() {
    let temp = TempDir::new("choose local");
    let config = temp.config();
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run::<Guarded>(
        SetupAction::ChooseLocal,
        harness.verify(),
        harness.start_ok(),
    );

    let local = match outcome {
        SetupOutcome::Local(local) => local,
        other => panic!("expected a guarded local session, got {other:?}"),
    };
    assert_eq!(harness.start_paths(), vec![PathBuf::from(VERIFIED)]);
    assert_eq!(harness.verify_count(), 1);
    assert_eq!(
        harness.dropped(),
        0,
        "a successful session must be returned, not dropped"
    );

    drop(local);
    assert_eq!(harness.dropped(), 1);
    drop(flow);

    assert_eq!(
        read_saved(&config),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );
}

#[test]
fn choose_local_start_failure_returns_the_bounded_status_and_writes_nothing() {
    let temp = TempDir::new("choose local fails");
    let config = temp.config();
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run::<Guarded>(
        SetupAction::ChooseLocal,
        harness.verify(),
        harness.start_fails(SetupStatus::ModelAccessUnavailable),
    );

    assert_status(outcome, SetupStatus::ModelAccessUnavailable);
    assert_eq!(harness.start_paths(), vec![PathBuf::from(VERIFIED)]);
    assert_eq!(harness.dropped(), 0);
    assert_eq!(
        state_bytes(&config),
        None,
        "a failed start must not write the marker"
    );
}

#[test]
fn retry_without_intent_or_saved_state_returns_choose() {
    let temp = TempDir::new("retry no intent");
    let config = temp.config();
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run::<Guarded>(SetupAction::Retry, harness.verify(), start_must_not_run());

    assert_status(outcome, SetupStatus::Choose);
    assert!(harness.start_paths().is_empty());
    assert_eq!(state_bytes(&config), None);
}

#[test]
fn retry_after_a_failed_choose_local_retries_the_retained_intent_and_saves_on_success() {
    let temp = TempDir::new("retry intent");
    let config = temp.config();
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run::<Guarded>(
        SetupAction::ChooseLocal,
        harness.verify(),
        harness.start_fails(SetupStatus::StartFailed),
    );
    assert_status(outcome, SetupStatus::StartFailed);
    assert_eq!(state_bytes(&config), None);

    let outcome = flow.run::<Guarded>(SetupAction::Retry, harness.verify(), harness.start_ok());

    let local = match outcome {
        SetupOutcome::Local(local) => local,
        other => panic!("expected a guarded local session, got {other:?}"),
    };
    assert_eq!(
        harness.start_paths(),
        vec![PathBuf::from(VERIFIED), PathBuf::from(VERIFIED)]
    );
    drop(local);
    assert_eq!(harness.dropped(), 1);
    drop(flow);
    assert_eq!(
        read_saved(&config),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );
}

#[test]
fn saved_matching_pin_restarts_through_retry_and_inspect_with_fresh_paths_without_rewriting() {
    let temp = TempDir::new("saved restart");
    let config = temp.config();

    let first_harness = Harness::new();
    let mut first = SetupFlow::new(config.clone(), DIGEST_A);
    let outcome = first.run::<Guarded>(
        SetupAction::ChooseLocal,
        first_harness.verify_at("/first/bin/python3.12"),
        first_harness.start_ok(),
    );
    assert!(matches!(outcome, SetupOutcome::Local(_)));
    drop(first);

    let inode = state_inode(&config);
    assert_eq!(
        read_saved(&config),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );

    let retry_harness = Harness::new();
    let mut retry = SetupFlow::new(config.clone(), DIGEST_A);
    let outcome = retry.run::<Guarded>(
        SetupAction::Retry,
        retry_harness.verify_at("/second/bin/python3.12"),
        retry_harness.start_ok(),
    );
    assert!(matches!(outcome, SetupOutcome::Local(_)));
    assert_eq!(
        retry_harness.start_paths(),
        vec![PathBuf::from("/second/bin/python3.12")]
    );
    assert_eq!(retry_harness.verify_count(), 1);
    drop(retry);

    let inspect_harness = Harness::new();
    let mut inspect = SetupFlow::new(config.clone(), DIGEST_A);
    let outcome = inspect.run::<Guarded>(
        SetupAction::Inspect,
        inspect_harness.verify_at("/third/bin/python3.12"),
        inspect_harness.start_ok(),
    );
    assert!(matches!(outcome, SetupOutcome::Local(_)));
    assert_eq!(
        inspect_harness.start_paths(),
        vec![PathBuf::from("/third/bin/python3.12")]
    );
    assert_eq!(inspect_harness.verify_count(), 1);
    drop(inspect);

    assert_eq!(
        state_inode(&config),
        inode,
        "a remembered matching pin must not be rewritten"
    );
    assert_eq!(
        read_saved(&config),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );
}

#[test]
fn saved_matching_pin_start_failure_returns_status_without_rewriting() {
    let temp = TempDir::new("saved start fails");
    let config = temp.config();
    remember(&config, DIGEST_B);
    let before = state_bytes(&config);
    let inode = state_inode(&config);
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_B);

    let outcome = flow.run::<Guarded>(
        SetupAction::Inspect,
        harness.verify(),
        harness.start_fails(SetupStatus::ModelAccessUnavailable),
    );

    assert_status(outcome, SetupStatus::ModelAccessUnavailable);
    assert_eq!(harness.start_paths(), vec![PathBuf::from(VERIFIED)]);
    drop(flow);
    assert_eq!(state_inode(&config), inode);
    assert_eq!(state_bytes(&config), before);
}

#[test]
fn mismatched_pin_refuses_local_without_launching_or_resetting() {
    let temp = TempDir::new("pin mismatch");
    let config = temp.config();
    remember(&config, DIGEST_B);
    let before = state_bytes(&config);
    let inode = state_inode(&config);
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    for action in [
        SetupAction::Inspect,
        SetupAction::ChooseLocal,
        SetupAction::Retry,
    ] {
        let outcome = flow.run::<Guarded>(action, harness.verify(), start_must_not_run());
        assert_status(outcome, SetupStatus::StateInvalid);
    }

    assert_eq!(harness.verify_count(), 3);
    assert!(harness.start_paths().is_empty());
    drop(flow);
    assert_eq!(
        state_inode(&config),
        inode,
        "a mismatched pin must never be reset"
    );
    assert_eq!(state_bytes(&config), before);
}

#[test]
fn corrupt_state_refuses_local_without_launching_or_resetting() {
    let temp = TempDir::new("corrupt state");
    let config = temp.config();
    write_raw_state(&config, b"{");
    let before = state_bytes(&config);
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    for action in [
        SetupAction::Inspect,
        SetupAction::ChooseLocal,
        SetupAction::Retry,
    ] {
        let outcome = flow.run::<Guarded>(action, harness.verify(), start_must_not_run());
        assert_status(outcome, SetupStatus::StateInvalid);
    }

    assert_eq!(harness.verify_count(), 3);
    assert!(harness.start_paths().is_empty());
    assert_eq!(
        state_bytes(&config),
        before,
        "corrupt state must not be reset"
    );
}

#[test]
fn unusable_config_directory_refuses_local_without_launching() {
    let temp = TempDir::new("public config local");
    let config = temp.config();
    write_config_dir(&config);
    fs::set_permissions(&config, fs::Permissions::from_mode(0o755)).expect("public config mode");
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    for action in [
        SetupAction::Inspect,
        SetupAction::ChooseLocal,
        SetupAction::Retry,
    ] {
        let outcome = flow.run::<Guarded>(action, harness.verify(), start_must_not_run());
        assert_status(outcome, SetupStatus::StateInvalid);
    }

    assert_eq!(harness.verify_count(), 3);
    assert!(harness.start_paths().is_empty());
    assert_eq!(mode(&config), 0o755);
    assert_eq!(state_bytes(&config), None);
}

#[test]
fn busy_store_returns_setup_busy_for_every_action_including_use_hosted() {
    let temp = TempDir::new("busy");
    let config = temp.config();
    let held = SetupStore::open(&config).expect("hold the launch lock");
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    for action in [
        SetupAction::Inspect,
        SetupAction::ChooseLocal,
        SetupAction::Retry,
        SetupAction::UseHosted,
    ] {
        let outcome = flow.run::<Guarded>(action, harness.verify(), start_must_not_run());
        assert_status(outcome, SetupStatus::SetupBusy);
    }

    assert_eq!(harness.verify_count(), 4);
    assert!(harness.start_paths().is_empty());
    assert_eq!(state_bytes(&config), None);

    drop(held);
    let outcome = flow.run::<Guarded>(SetupAction::Inspect, harness.verify(), start_must_not_run());
    assert_status(outcome, SetupStatus::Choose);
}

#[test]
fn use_hosted_returns_hosted_and_leaves_missing_or_corrupt_state_unchanged() {
    let temp = TempDir::new("hosted");
    let config = temp.config();
    let harness = Harness::new();

    let mut missing = SetupFlow::new(config.clone(), DIGEST_A);
    assert_hosted(missing.run::<Guarded>(
        SetupAction::UseHosted,
        harness.verify(),
        start_must_not_run(),
    ));
    assert_eq!(
        state_bytes(&config),
        None,
        "hosted must not create a marker"
    );
    drop(missing);

    write_raw_state(&config, b"{");
    let before = state_bytes(&config);
    let mut corrupt = SetupFlow::new(config.clone(), DIGEST_A);
    assert_hosted(corrupt.run::<Guarded>(
        SetupAction::UseHosted,
        harness.verify(),
        start_must_not_run(),
    ));
    assert_eq!(
        state_bytes(&config),
        before,
        "hosted must not repair a corrupt marker"
    );
    drop(corrupt);

    assert_eq!(harness.verify_count(), 2);
    assert!(harness.start_paths().is_empty());
}

#[test]
fn use_hosted_keeps_a_saved_matching_marker_unchanged() {
    let temp = TempDir::new("hosted saved");
    let config = temp.config();
    remember(&config, DIGEST_A);
    let before = state_bytes(&config);
    let inode = state_inode(&config);
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    assert_hosted(flow.run::<Guarded>(
        SetupAction::UseHosted,
        harness.verify(),
        start_must_not_run(),
    ));
    drop(flow);

    assert_eq!(state_bytes(&config), before);
    assert_eq!(state_inode(&config), inode);
}

#[test]
fn use_hosted_is_allowed_when_the_store_cannot_open_without_being_busy() {
    let temp = TempDir::new("hosted public config");
    let config = temp.config();
    write_config_dir(&config);
    fs::set_permissions(&config, fs::Permissions::from_mode(0o755)).expect("public config mode");
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    assert_hosted(flow.run::<Guarded>(
        SetupAction::UseHosted,
        harness.verify(),
        start_must_not_run(),
    ));

    assert_eq!(
        mode(&config),
        0o755,
        "an existing config directory must not be repaired"
    );
    assert_eq!(state_bytes(&config), None);
}

#[test]
fn save_failure_after_a_successful_start_drops_the_guarded_session_and_returns_save_failed() {
    let temp = TempDir::new("save failure");
    let config = temp.config();
    break_saves(&config);
    let harness = Harness::new();
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run::<Guarded>(
        SetupAction::ChooseLocal,
        harness.verify(),
        harness.start_ok(),
    );

    assert_status(outcome, SetupStatus::SaveFailed);
    assert_eq!(harness.start_paths(), vec![PathBuf::from(VERIFIED)]);
    assert_eq!(
        harness.dropped(),
        1,
        "the owned session must be dropped when saving fails"
    );
    assert_eq!(state_bytes(&config), None);

    // The Local intent survives a save failure, so Retry runs a fresh guarded
    // start (again dropped) instead of falling back to the first-run choice.
    let outcome = flow.run::<Guarded>(SetupAction::Retry, harness.verify(), harness.start_ok());
    assert_status(outcome, SetupStatus::SaveFailed);
    assert_eq!(
        harness.start_paths(),
        vec![PathBuf::from(VERIFIED), PathBuf::from(VERIFIED)]
    );
    assert_eq!(harness.dropped(), 2);
    assert_eq!(state_bytes(&config), None);
}

// ---------------------------------------------------------------------------
// Guarded prepare/save/arm ordering
// ---------------------------------------------------------------------------

/// The observed ordering of one `run_guarded` decision.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Verify,
    Prepare,
    Gate,
    Arm,
}

#[test]
fn first_marker_write_happens_after_the_gate_and_before_arm() {
    let temp = TempDir::new("guarded order");
    let config = temp.config();
    let events = RefCell::new(Vec::new());
    let drops = Rc::new(Cell::new(0));
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run_guarded(
        SetupAction::ChooseLocal,
        || {
            events.borrow_mut().push(Step::Verify);
            Ok(PathBuf::from(VERIFIED))
        },
        |runtime| {
            events.borrow_mut().push(Step::Prepare);
            assert_eq!(runtime, PathBuf::from(VERIFIED));
            Ok(Guarded {
                drops: Rc::clone(&drops),
            })
        },
        |_prepared| {
            events.borrow_mut().push(Step::Gate);
            assert_eq!(
                state_bytes(&config),
                None,
                "the marker must not exist before the authorization gate"
            );
            Ok(())
        },
        |prepared| {
            events.borrow_mut().push(Step::Arm);
            assert!(
                state_bytes(&config).is_some(),
                "the marker must be written before arm"
            );
            Ok(prepared)
        },
    );

    assert!(matches!(outcome, SetupOutcome::Local(_)));
    assert_eq!(
        *events.borrow(),
        [Step::Verify, Step::Prepare, Step::Gate, Step::Arm]
    );
    assert_eq!(drops.get(), 0, "the armed value must be returned");
    drop(outcome);
    assert_eq!(drops.get(), 1);
    drop(flow);
    assert_eq!(
        read_saved(&config),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );
}

#[test]
fn gate_refusal_writes_no_marker_and_never_arms() {
    let temp = TempDir::new("guarded gate refusal");
    let config = temp.config();
    let drops = Rc::new(Cell::new(0));
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run_guarded(
        SetupAction::ChooseLocal,
        || Ok(PathBuf::from(VERIFIED)),
        |_| -> Result<Guarded, SetupStatus> {
            Ok(Guarded {
                drops: Rc::clone(&drops),
            })
        },
        |_: &Guarded| -> Result<(), SetupStatus> { Err(SetupStatus::StartFailed) },
        |_| -> Result<Guarded, SetupStatus> { panic!("a refused gate must never arm") },
    );

    assert_status(outcome, SetupStatus::StartFailed);
    assert_eq!(drops.get(), 1, "the prepared value must be dropped unarmed");
    assert_eq!(state_bytes(&config), None);
}

#[test]
fn save_failure_never_arms_and_drops_the_prepared_value() {
    let temp = TempDir::new("guarded save failure");
    let config = temp.config();
    break_saves(&config);
    let drops = Rc::new(Cell::new(0));
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run_guarded(
        SetupAction::ChooseLocal,
        || Ok(PathBuf::from(VERIFIED)),
        |_| {
            Ok(Guarded {
                drops: Rc::clone(&drops),
            })
        },
        |_| Ok(()),
        |_| -> Result<Guarded, SetupStatus> { panic!("a failed save must never arm") },
    );

    assert_status(outcome, SetupStatus::SaveFailed);
    assert_eq!(
        drops.get(),
        1,
        "the prepared value must be dropped before any bridge exists"
    );
    assert_eq!(state_bytes(&config), None);
}

#[test]
fn arm_failure_returns_the_bounded_status_and_drops_the_prepared_value() {
    let temp = TempDir::new("guarded arm failure");
    let config = temp.config();
    let drops = Rc::new(Cell::new(0));
    let mut flow = SetupFlow::new(config.clone(), DIGEST_A);

    let outcome = flow.run_guarded(
        SetupAction::ChooseLocal,
        || Ok(PathBuf::from(VERIFIED)),
        |_| -> Result<Guarded, SetupStatus> {
            Ok(Guarded {
                drops: Rc::clone(&drops),
            })
        },
        |_: &Guarded| -> Result<(), SetupStatus> { Ok(()) },
        |_| -> Result<Guarded, SetupStatus> { Err(SetupStatus::StartFailed) },
    );

    assert_status(outcome, SetupStatus::StartFailed);
    assert_eq!(
        drops.get(),
        1,
        "arm failure must consume the prepared value, not leak it"
    );
    // The first marker write is intentionally durable before arm: a later
    // Retry reads it as intent and runs a fresh guarded start.
    drop(flow);
    assert_eq!(
        read_saved(&config),
        Some(SavedLocal {
            manifest_sha256: DIGEST_A.to_string()
        })
    );
}

#[test]
fn an_already_saved_matching_marker_skips_the_gate_and_the_rewrite() {
    let temp = TempDir::new("guarded saved");
    let config = temp.config();
    remember(&config, DIGEST_B);
    let before = state_bytes(&config);
    let inode = state_inode(&config);
    let events = RefCell::new(Vec::new());
    let drops = Rc::new(Cell::new(0));
    let mut flow = SetupFlow::new(config.clone(), DIGEST_B);

    let outcome = flow.run_guarded(
        SetupAction::Inspect,
        || Ok(PathBuf::from(VERIFIED)),
        |_| {
            events.borrow_mut().push(Step::Prepare);
            Ok(Guarded {
                drops: Rc::clone(&drops),
            })
        },
        |_| -> Result<(), SetupStatus> {
            panic!("a saved marker must not invoke the first-write gate")
        },
        |prepared| {
            events.borrow_mut().push(Step::Arm);
            Ok(prepared)
        },
    );

    assert!(matches!(outcome, SetupOutcome::Local(_)));
    assert_eq!(*events.borrow(), [Step::Prepare, Step::Arm]);
    assert_eq!(drops.get(), 0);
    drop(outcome);
    assert_eq!(drops.get(), 1);
    drop(flow);
    assert_eq!(state_bytes(&config), before);
    assert_eq!(
        state_inode(&config),
        inode,
        "a saved matching marker must never be rewritten by a guarded run"
    );
}

#[test]
fn status_serializes_to_the_documented_snake_case_wire_values() {
    let cases = [
        (SetupStatus::Choose, "\"choose\""),
        (SetupStatus::Starting, "\"starting\""),
        (SetupStatus::RuntimeInvalid, "\"runtime_invalid\""),
        (SetupStatus::StateInvalid, "\"state_invalid\""),
        (SetupStatus::SetupBusy, "\"setup_busy\""),
        (
            SetupStatus::ModelAccessUnavailable,
            "\"model_access_unavailable\"",
        ),
        (SetupStatus::StartFailed, "\"start_failed\""),
        (SetupStatus::SaveFailed, "\"save_failed\""),
    ];

    for (status, expected) in cases {
        assert_eq!(
            serde_json::to_string(&status).expect("serialize status"),
            expected,
            "status {status:?}"
        );
    }
}
