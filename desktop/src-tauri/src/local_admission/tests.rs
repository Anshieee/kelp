use super::*;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;

use crate::local_runtime::RuntimeError;
use crate::provider_key::{Keyring, ProviderKeys};

const USER_KEY: &str = "sk-user-keyring-51DEADBEEF";
const CONFIGURED_METADATA: &str =
    r#"{"service":"openai","base_url":"https://api.openai.com/v1","model":"gpt-4o"}"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Session,
    Grant,
    Consent,
    Prepare,
    Launch,
}

struct Session;
struct Grant;

#[derive(Debug)]
struct Adapter(Rc<Cell<usize>>);

impl Drop for Adapter {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[derive(Default)]
struct Authority {
    denied_at: Option<Step>,
    adapter: Option<Adapter>,
    calls: Rc<RefCell<Vec<Step>>>,
}

impl Authority {
    fn reached(&self, step: Step) -> bool {
        self.calls.borrow_mut().push(step);
        self.denied_at != Some(step)
    }
}

impl LocalAdmissionSource for Authority {
    type Session = Session;
    type Grant = Grant;
    type ReadyAdapter = Adapter;

    fn current_session(&mut self) -> Option<Session> {
        self.reached(Step::Session).then_some(Session)
    }

    fn eligible_grant(&mut self, _: &Session) -> Option<Grant> {
        self.reached(Step::Grant).then_some(Grant)
    }

    fn has_current_text_consent(&mut self, _: &Session, _: &Grant) -> bool {
        self.reached(Step::Consent)
    }

    fn prepare_adapter(&mut self, _: &Session, _: &Grant) -> Result<Adapter, ()> {
        if self.reached(Step::Prepare) {
            Ok(self.adapter.take().expect("one adapter was prepared"))
        } else {
            Err(())
        }
    }
}

fn assert_denied_after(failed: Step, denial: AdmissionDenial, prefix: &[Step]) {
    let mut source = Authority {
        denied_at: Some(failed),
        ..Authority::default()
    };
    let result = admit_and_launch(
        PathBuf::from("/verified/bin/python3.12"),
        &mut source,
        |_, _| -> Result<(), ()> { panic!("denied admission must not launch") },
    );

    assert_eq!(&*source.calls.borrow(), prefix);
    assert_eq!(result, Err(StartError::Denied(denial)));
}

#[test]
fn missing_session_stops_before_grant() {
    assert_denied_after(Step::Session, AdmissionDenial::NoSession, &[Step::Session]);
}

#[test]
fn missing_grant_stops_before_consent() {
    use Step::*;
    assert_denied_after(Grant, AdmissionDenial::NoGrant, &[Session, Grant]);
}

#[test]
fn missing_current_text_consent_stops_before_adapter_preparation() {
    use Step::*;
    assert_denied_after(
        Consent,
        AdmissionDenial::ConsentRequired,
        &[Session, Grant, Consent],
    );
}

#[test]
fn adapter_preparation_failure_stops_before_launch() {
    use Step::*;
    assert_denied_after(
        Prepare,
        AdmissionDenial::AdapterUnavailable,
        &[Session, Grant, Consent, Prepare],
    );
}

#[test]
fn launches_once_with_the_fresh_interpreter_and_exact_owned_adapter() {
    use Step::*;

    let drops = Rc::new(Cell::new(0));
    let mut source = Authority {
        adapter: Some(Adapter(Rc::clone(&drops))),
        ..Authority::default()
    };
    let launch_calls = Rc::clone(&source.calls);
    let runtime = PathBuf::from("/fresh/bin/python3.12");
    let result = admit_and_launch(runtime.clone(), &mut source, |interpreter, adapter| {
        launch_calls.borrow_mut().push(Launch);
        drop(launch_calls); // This closure can only implement FnOnce.
        assert_eq!(interpreter, runtime);
        assert!(Rc::ptr_eq(&adapter.0, &drops));
        assert_eq!(drops.get(), 0);
        Ok::<_, ()>(adapter)
    });

    let adapter = result.expect("admitted launch succeeds");
    assert_eq!(
        *source.calls.borrow(),
        [Session, Grant, Consent, Prepare, Launch]
    );
    assert!(source.adapter.is_none(), "the launcher owns the adapter");
    assert_eq!(drops.get(), 0);
    drop(adapter);
    assert_eq!(drops.get(), 1);
}

#[test]
fn keeps_launcher_error_distinct_and_drops_the_consumed_adapter() {
    #[derive(Debug, PartialEq, Eq)]
    struct LaunchFailure;

    let drops = Rc::new(Cell::new(0));
    let mut source = Authority {
        adapter: Some(Adapter(Rc::clone(&drops))),
        ..Authority::default()
    };
    let result = admit_and_launch(
        PathBuf::from("/verified/bin/python3.12"),
        &mut source,
        |_, adapter| -> Result<(), LaunchFailure> {
            assert!(Rc::ptr_eq(&adapter.0, &drops));
            assert_eq!(drops.get(), 0);
            Err(LaunchFailure)
        },
    );

    assert_eq!(
        (result, drops.get()),
        (Err(StartError::Launch(LaunchFailure)), 1)
    );
}

/// Keyring fake. `load_calls` proves no secret is read before consent, and
/// `load_error` exercises the keyring-failure refusal without a real daemon.
#[derive(Clone, Default)]
struct FakeKeyring {
    inner: Arc<FakeKeyringInner>,
}

#[derive(Default)]
struct FakeKeyringInner {
    entries: Mutex<HashMap<String, String>>,
    load_calls: AtomicUsize,
    load_error: bool,
}

impl Keyring for FakeKeyring {
    fn store(&self, service: &str, key: &str) -> Result<(), String> {
        self.inner
            .entries
            .lock()
            .expect("fake lock")
            .insert(service.to_owned(), key.to_owned());
        Ok(())
    }

    fn load(&self, service: &str) -> Result<Option<String>, String> {
        self.inner.load_calls.fetch_add(1, Ordering::SeqCst);
        if self.inner.load_error {
            return Err("fake keyring failure".to_owned());
        }
        Ok(self
            .inner
            .entries
            .lock()
            .expect("fake lock")
            .get(service)
            .cloned())
    }

    fn clear(&self, service: &str) -> Result<(), String> {
        self.inner.entries.lock().expect("fake lock").remove(service);
        Ok(())
    }
}

struct AdmissionDir(PathBuf);

impl AdmissionDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "kelp-admission-{tag}-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("admission fixture dir");
        Self(path)
    }

    fn keys(&self, metadata: &str, ring: FakeKeyring) -> ProviderKeys {
        let metadata_path = self.0.join("provider-key.json");
        std::fs::write(&metadata_path, metadata).expect("write metadata fixture");
        ProviderKeys::new(Box::new(ring), metadata_path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for AdmissionDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn configured_ring() -> FakeKeyring {
    let ring = FakeKeyring::default();
    ring.inner
        .entries
        .lock()
        .expect("fake lock")
        .insert("openai".to_owned(), USER_KEY.to_owned());
    ring
}

fn fake_launch(
    spawns: &Rc<Cell<usize>>,
    inspect: impl FnOnce(&UserKeyAdapter) + 'static,
) -> impl FnOnce(PathBuf, UserKeyAdapter) -> Result<(), RuntimeError> {
    let spawns = Rc::clone(spawns);
    move |_, adapter| {
        spawns.set(spawns.get() + 1);
        inspect(&adapter);
        Ok(())
    }
}

#[test]
fn user_key_admission_refuses_without_a_configured_key_and_never_launches() {
    let dir = AdmissionDir::new("no-key");
    let keys = dir.keys(CONFIGURED_METADATA, FakeKeyring::default());
    let spawns = Rc::new(Cell::new(0));
    let result = admit_and_launch(
        PathBuf::from("/verified/bin/python3.12"),
        &mut UserKeyAdmission::new(&keys, Some(ChooseLocal::new())),
        fake_launch(&spawns, |_| panic!("no key must not launch")),
    );

    assert_eq!(
        result,
        Err(StartError::Denied(AdmissionDenial::AdapterUnavailable))
    );
    assert_eq!(spawns.get(), 0, "zero spawns without a key");
    assert!(!dir.path().join("local-runtime-v1").exists());
}

#[test]
fn user_key_admission_refuses_on_keyring_error_and_never_launches() {
    let dir = AdmissionDir::new("keyring-error");
    let ring = FakeKeyring {
        inner: Arc::new(FakeKeyringInner {
            entries: Mutex::new(HashMap::new()),
            load_calls: AtomicUsize::new(0),
            load_error: true,
        }),
    };
    ring.inner
        .entries
        .lock()
        .expect("fake lock")
        .insert("openai".to_owned(), USER_KEY.to_owned());
    let keys = dir.keys(CONFIGURED_METADATA, ring);
    let spawns = Rc::new(Cell::new(0));
    let result = admit_and_launch(
        PathBuf::from("/verified/bin/python3.12"),
        &mut UserKeyAdmission::new(&keys, Some(ChooseLocal::new())),
        fake_launch(&spawns, |_| panic!("keyring error must not launch")),
    );

    assert_eq!(
        result,
        Err(StartError::Denied(AdmissionDenial::AdapterUnavailable))
    );
    assert_eq!(spawns.get(), 0, "zero spawns on keyring failure");
}

#[test]
fn user_key_admission_requires_explicit_choose_local_before_reading_the_key() {
    let dir = AdmissionDir::new("consent");
    let ring = configured_ring();
    let keys = dir.keys(CONFIGURED_METADATA, ring.clone());
    let spawns = Rc::new(Cell::new(0));

    let denied = admit_and_launch(
        PathBuf::from("/verified/bin/python3.12"),
        &mut UserKeyAdmission::new(&keys, None),
        fake_launch(&spawns, |_| panic!("consent missing must not launch")),
    );
    assert_eq!(
        denied,
        Err(StartError::Denied(AdmissionDenial::ConsentRequired))
    );
    assert_eq!(spawns.get(), 0);
    assert_eq!(ring.inner.load_calls.load(Ordering::SeqCst), 0);

    let admitted = admit_and_launch(
        PathBuf::from("/verified/bin/python3.12"),
        &mut UserKeyAdmission::new(&keys, Some(ChooseLocal::new())),
        fake_launch(&spawns, |adapter| {
            assert_eq!(adapter.service(), "openai");
            assert_eq!(adapter.base_url(), "https://api.openai.com/v1");
            assert_eq!(adapter.model(), "gpt-4o");
            assert_eq!(adapter.provider_key().exposing(), USER_KEY);
            for part in [adapter.service(), adapter.base_url(), adapter.model()] {
                assert!(!part.contains(USER_KEY));
            }
        }),
    );
    assert_eq!(admitted, Ok(()));
    assert_eq!(spawns.get(), 1, "consent admits exactly one launch");
    assert_eq!(ring.inner.load_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn user_key_admission_refuses_unknown_service_before_any_keyring_read() {
    let dir = AdmissionDir::new("unknown-service");
    let ring = configured_ring();
    let keys = dir.keys(
        r#"{"service":"unknown-provider","base_url":"https://api.openai.com/v1","model":"gpt-4o"}"#,
        ring.clone(),
    );
    let spawns = Rc::new(Cell::new(0));
    let result = admit_and_launch(
        PathBuf::from("/verified/bin/python3.12"),
        &mut UserKeyAdmission::new(&keys, Some(ChooseLocal::new())),
        fake_launch(&spawns, |_| panic!("unknown service must not launch")),
    );

    assert_eq!(result, Err(StartError::Denied(AdmissionDenial::NoSession)));
    assert_eq!(spawns.get(), 0);
    assert_eq!(ring.inner.load_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn user_key_admission_refuses_malformed_metadata_before_any_keyring_read() {
    for (tag, metadata) in [
        ("missing-model", r#"{"service":"openai","base_url":"https://api.openai.com/v1"}"#),
        (
            "bad-url",
            r#"{"service":"openai","base_url":"http://example.test/v1","model":"gpt-4o"}"#,
        ),
        (
            "bad-model",
            r#"{"service":"openai","base_url":"https://api.openai.com/v1","model":""}"#,
        ),
    ] {
        let dir = AdmissionDir::new(tag);
        let ring = configured_ring();
        let keys = dir.keys(metadata, ring.clone());
        let spawns = Rc::new(Cell::new(0));
        let result = admit_and_launch(
            PathBuf::from("/verified/bin/python3.12"),
            &mut UserKeyAdmission::new(&keys, Some(ChooseLocal::new())),
            fake_launch(&spawns, |_| panic!("malformed metadata must not launch")),
        );

        assert_eq!(result, Err(StartError::Denied(AdmissionDenial::NoSession)));
        assert_eq!(spawns.get(), 0, "{tag} spawned");
        assert_eq!(ring.inner.load_calls.load(Ordering::SeqCst), 0, "{tag} read key");
    }
}
