use super::*;
use std::sync::{mpsc, LazyLock, TryLockError};
use std::time::Duration;

const SCOPE: Scope = Scope {
    operation: Operation::Complete,
    model: ModelAlias::FictionalSmall,
    destination: DestinationId::FictionalPrimary,
};
const ALTERNATE_SCOPE: Scope = Scope {
    operation: Operation::Summarize,
    model: ModelAlias::FictionalLarge,
    destination: DestinationId::FictionalSecondary,
};
const PROMPT: ModelPayload = ModelPayload {
    prompt: "Describe a fictional kelp forest.",
};
static CANARY_IN_TEXT: LazyLock<String> =
    LazyLock::new(|| format!("prefix {FICTIONAL_BYOK_CANARY} suffix"));

fn synthetic(reply: &'static str) -> Broker<SyntheticByokAuthority> {
    synthetic_with_scope(SCOPE, reply)
}

fn synthetic_with_scope(scope: Scope, reply: &'static str) -> Broker<SyntheticByokAuthority> {
    Broker::new(
        scope,
        SyntheticByokAuthority {
            vault: FakeVault::new(),
            sender: FakeSender::new(reply),
        },
    )
}

fn assert_denied_without_io(
    broker: &Broker<SyntheticByokAuthority>,
    permit: &Permit<SyntheticByokAuthority>,
    scope: Scope,
    reason: DispatchFailure,
) {
    let dispatched = broker.dispatch(permit, scope, PROMPT);
    assert_eq!(dispatched.result.err(), Some(reason));
    assert!(matches!(dispatched.audit, AuditEvent::Denied(actual) if actual == reason));
    assert_eq!(broker.authority.vault.reads(), 0);
    assert_eq!(broker.authority.sender.sends(), 0);
}

#[test]
fn equal_generation_and_scope_are_not_authority_for_a_different_broker() {
    let issuer = synthetic("unused reply");
    let receiver = synthetic("unused reply");
    let permit = issuer.issue(5).unwrap();

    assert_denied_without_io(&receiver, &permit, SCOPE, DispatchFailure::WrongBroker);
    assert_eq!(issuer.authority.vault.reads(), 0);
    assert_eq!(issuer.authority.sender.sends(), 0);
}

#[test]
fn renewed_session_does_not_reauthorize_an_older_permit() {
    let broker = synthetic("unused reply");
    let old = broker.issue(5).unwrap();
    broker.revoke();
    broker.begin_next_session();
    let new = broker.issue(5).unwrap();

    assert_denied_without_io(&broker, &old, SCOPE, DispatchFailure::StaleGeneration);
    assert!(broker.dispatch(&new, SCOPE, PROMPT).result.is_ok());
    assert_eq!(broker.authority.vault.reads(), 1);
    assert_eq!(broker.authority.sender.sends(), 1);
}

#[test]
fn mismatched_scope_fields_each_deny_before_vault_or_send() {
    let broker = synthetic("unused reply");
    let permit = broker.issue(5).unwrap();

    for (scope, reason) in [
        (
            Scope {
                operation: Operation::Summarize,
                ..SCOPE
            },
            DispatchFailure::WrongOperation,
        ),
        (
            Scope {
                model: ModelAlias::FictionalLarge,
                ..SCOPE
            },
            DispatchFailure::WrongModel,
        ),
        (
            Scope {
                destination: DestinationId::FictionalSecondary,
                ..SCOPE
            },
            DispatchFailure::WrongDestination,
        ),
    ] {
        assert_denied_without_io(&broker, &permit, scope, reason);
    }
}

#[test]
fn permit_expires_at_the_deadline_before_any_io() {
    let broker = synthetic("unused reply");
    let permit = broker.issue(5).unwrap();

    broker.advance_time_to(5);

    assert_denied_without_io(&broker, &permit, SCOPE, DispatchFailure::Expired);
    assert!(matches!(broker.issue(5), Err(DispatchFailure::Expired)));
}

#[test]
fn revoking_after_issuance_but_before_dispatch_denies_without_io() {
    let broker = synthetic("unused reply");
    let permit = broker.issue(5).unwrap();

    std::thread::scope(|threads| threads.spawn(|| broker.revoke()).join().unwrap());

    assert_denied_without_io(&broker, &permit, SCOPE, DispatchFailure::Revoked);
    assert!(matches!(broker.issue(5), Err(DispatchFailure::Revoked)));
}

#[test]
fn dispatch_first_holds_the_session_lock_through_io_before_revocation() {
    const TIMEOUT: Duration = Duration::from_secs(5);
    let mut broker = synthetic("Fictional synthetic reply.");
    let permit = broker.issue(5).unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    broker.authority.sender.before_record = Some(Box::new(move || {
        entered_tx.send(()).unwrap();
        release_rx
            .lock()
            .unwrap()
            .recv_timeout(TIMEOUT)
            .expect("test did not release fake I/O");
    }));

    std::thread::scope(|threads| {
        let dispatch = threads.spawn(|| broker.dispatch(&permit, SCOPE, PROMPT));
        let entered = entered_rx.recv_timeout(TIMEOUT);
        let dispatch_holds_lock =
            entered.is_ok() && matches!(broker.session.try_lock(), Err(TryLockError::WouldBlock));

        // Always release the sender before revoking or asserting, even on failure.
        let released = release_tx.send(());
        broker.revoke();
        let dispatched = dispatch.join().unwrap();

        entered.expect("dispatch did not reach fake I/O");
        released.expect("could not release fake I/O");
        assert!(dispatch_holds_lock, "session lock was free during fake I/O");
        assert!(dispatched.result.is_ok());
        assert!(matches!(dispatched.audit, AuditEvent::Accepted));
    });

    broker.authority.sender.before_record = None;
    assert_eq!(broker.authority.vault.reads(), 1);
    assert_eq!(broker.authority.sender.sends(), 1);
    let next_dispatch = broker.dispatch(&permit, SCOPE, PROMPT);
    assert_eq!(next_dispatch.result.err(), Some(DispatchFailure::Revoked));
    assert!(matches!(
        next_dispatch.audit,
        AuditEvent::Denied(DispatchFailure::Revoked)
    ));
    assert_eq!(broker.authority.vault.reads(), 1);
    assert_eq!(broker.authority.sender.sends(), 1);
}

#[test]
fn preview_dispatch_uses_a_headerless_sender_without_vault_authority() {
    for scope in [SCOPE, ALTERNATE_SCOPE] {
        let broker = Broker::new(
            scope,
            PreviewAuthority {
                sender: FakeSender::new("Fictional preview reply."),
            },
        );
        let permit = broker.issue(5).unwrap();
        let dispatched = broker.dispatch(&permit, scope, PROMPT);

        assert!(
            matches!(dispatched.result, Ok(output) if output.text == "Fictional preview reply.")
        );
        assert!(matches!(dispatched.audit, AuditEvent::Accepted));
        assert_eq!(broker.authority.sender.sends(), 1);
        let sent = broker.authority.sender.observation().unwrap();
        assert!(sent.scope == scope, "preview sender used the wrong route");
        assert!(sent.payload.prompt == PROMPT.prompt);
        assert!(!sent.saw_authorization);
    }
}

#[test]
fn synthetic_dispatch_sends_canary_only_as_authorization() {
    for scope in [SCOPE, ALTERNATE_SCOPE] {
        let broker = synthetic_with_scope(scope, "Fictional synthetic reply.");
        let permit = broker.issue(5).unwrap();
        broker.advance_time_to(4);

        let bootstrap = broker.bootstrap();
        assert!(bootstrap.scope == scope);
        let dispatched = broker.dispatch(&permit, scope, PROMPT);

        assert!(
            matches!(dispatched.result, Ok(output) if output.text == "Fictional synthetic reply.")
        );
        assert!(matches!(dispatched.audit, AuditEvent::Accepted));
        assert_eq!(broker.authority.vault.reads(), 1);
        assert_eq!(broker.authority.sender.sends(), 1);
        let sent = broker.authority.sender.observation().unwrap();
        assert!(sent.scope == scope, "synthetic sender used the wrong route");
        assert!(sent.payload.prompt == PROMPT.prompt);
        assert!(sent.saw_authorization);
    }
}

#[test]
fn a_prompt_containing_the_known_canary_is_denied_before_any_io() {
    let broker = synthetic("unused reply");
    let permit = broker.issue(5).unwrap();
    let payload = ModelPayload {
        prompt: &CANARY_IN_TEXT,
    };

    let wrong_operation = Scope {
        operation: Operation::Summarize,
        ..SCOPE
    };
    let invalid = broker.dispatch(&permit, wrong_operation, payload);
    assert_eq!(invalid.result.err(), Some(DispatchFailure::WrongOperation));
    assert!(matches!(
        invalid.audit,
        AuditEvent::Denied(DispatchFailure::WrongOperation)
    ));

    let dispatched = broker.dispatch(&permit, SCOPE, payload);
    assert_eq!(
        dispatched.result.err(),
        Some(DispatchFailure::CanaryInPrompt)
    );
    assert!(matches!(
        dispatched.audit,
        AuditEvent::Denied(DispatchFailure::CanaryInPrompt)
    ));
    assert_eq!(broker.authority.vault.reads(), 0);
    assert_eq!(broker.authority.sender.sends(), 0);
    assert!(broker.authority.sender.observation().is_none());
}

#[test]
fn a_complete_fake_reply_reflecting_the_exact_canary_yields_only_a_typed_failure() {
    let broker = synthetic(&CANARY_IN_TEXT);
    let permit = broker.issue(5).unwrap();

    let dispatched = broker.dispatch(&permit, SCOPE, PROMPT);

    assert!(matches!(
        dispatched.result,
        Err(DispatchFailure::ReflectedCanary)
    ));
    assert!(matches!(
        dispatched.audit,
        AuditEvent::OutputRejected(DispatchFailure::ReflectedCanary)
    ));
    assert_eq!(broker.authority.vault.reads(), 1);
    assert_eq!(broker.authority.sender.sends(), 1);
}
