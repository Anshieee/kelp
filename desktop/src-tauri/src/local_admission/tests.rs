use super::*;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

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
