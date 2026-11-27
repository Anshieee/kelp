//! Offline inference boundary model. Wired only into the fixture's test build.

mod tests;

use std::marker::PhantomData;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

const FICTIONAL_BYOK_CANARY: &str = "fictional-byok-canary-not-a-credential";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Complete,
    Summarize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelAlias {
    FictionalSmall,
    FictionalLarge,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DestinationId {
    FictionalPrimary,
    FictionalSecondary,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    operation: Operation,
    model: ModelAlias,
    destination: DestinationId,
}

#[derive(Clone, Copy)]
struct ModelPayload {
    prompt: &'static str,
}

struct ModelOutput {
    text: &'static str,
}

struct Bootstrap {
    scope: Scope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchFailure {
    WrongBroker,
    StaleGeneration,
    Revoked,
    WrongOperation,
    WrongModel,
    WrongDestination,
    Expired,
    CanaryInPrompt,
    ReflectedCanary,
}

enum AuditEvent {
    Accepted,
    Denied(DispatchFailure),
    OutputRejected(DispatchFailure),
}

struct Dispatch {
    result: Result<ModelOutput, DispatchFailure>,
    audit: AuditEvent,
}

struct BrokerIdentity;

struct Permit<A> {
    issuer: Arc<BrokerIdentity>,
    generation: u64,
    scope: Scope,
    expires_at: u64,
    authority: PhantomData<fn() -> A>,
}

#[derive(Default)]
struct Session {
    generation: u64,
    revoked: bool,
    now: u64,
}

struct Broker<A> {
    identity: Arc<BrokerIdentity>,
    session: Mutex<Session>,
    // The vetted, fictional scope is immutable for this broker.
    scope: Scope,
    authority: A,
}

impl<A> Broker<A> {
    fn new(scope: Scope, authority: A) -> Self {
        Self {
            identity: Arc::new(BrokerIdentity),
            session: Mutex::new(Session::default()),
            scope,
            authority,
        }
    }

    fn bootstrap(&self) -> Bootstrap {
        Bootstrap { scope: self.scope }
    }

    fn issue(&self, expires_at: u64) -> Result<Permit<A>, DispatchFailure> {
        let session = self.session.lock().unwrap();
        if session.revoked {
            return Err(DispatchFailure::Revoked);
        }
        if session.now >= expires_at {
            return Err(DispatchFailure::Expired);
        }
        Ok(Permit {
            issuer: Arc::clone(&self.identity),
            generation: session.generation,
            scope: self.scope,
            expires_at,
            authority: PhantomData,
        })
    }

    fn revoke(&self) {
        self.session.lock().unwrap().revoked = true;
    }

    fn begin_next_session(&self) {
        let mut session = self.session.lock().unwrap();
        session.generation = session.generation.checked_add(1).unwrap();
        session.revoked = false;
    }

    // The trusted fixture clock uses monotonic ticks, not caller-supplied dispatch time.
    fn advance_time_to(&self, now: u64) {
        let mut session = self.session.lock().unwrap();
        assert!(now >= session.now);
        session.now = now;
    }

    fn validate(
        &self,
        session: &Session,
        permit: &Permit<A>,
        requested: Scope,
    ) -> Result<(), DispatchFailure> {
        if !Arc::ptr_eq(&self.identity, &permit.issuer) {
            return Err(DispatchFailure::WrongBroker);
        }
        if session.generation != permit.generation {
            return Err(DispatchFailure::StaleGeneration);
        }
        if session.revoked {
            return Err(DispatchFailure::Revoked);
        }
        if requested.operation != permit.scope.operation {
            return Err(DispatchFailure::WrongOperation);
        }
        if requested.model != permit.scope.model {
            return Err(DispatchFailure::WrongModel);
        }
        if requested.destination != permit.scope.destination {
            return Err(DispatchFailure::WrongDestination);
        }
        if session.now >= permit.expires_at {
            return Err(DispatchFailure::Expired);
        }
        Ok(())
    }

    fn dispatch_with(
        &self,
        permit: &Permit<A>,
        requested: Scope,
        send: impl FnOnce(Scope) -> Result<ModelOutput, DispatchFailure>,
    ) -> Dispatch {
        // Revocation effective before this critical section prevents all I/O. If
        // dispatch wins the lock, it finishes its synchronous fake I/O before
        // revocation can take effect. No claim about live/async cancellation.
        let session = self.session.lock().unwrap();
        let result = self
            .validate(&session, permit, requested)
            .and_then(|()| send(requested));
        drop(session);
        let audit = match &result {
            Ok(_) => AuditEvent::Accepted,
            Err(reason @ DispatchFailure::ReflectedCanary) => AuditEvent::OutputRejected(*reason),
            Err(reason) => AuditEvent::Denied(*reason),
        };
        Dispatch { result, audit }
    }
}

impl Broker<PreviewAuthority> {
    fn dispatch(
        &self,
        permit: &Permit<PreviewAuthority>,
        scope: Scope,
        payload: ModelPayload,
    ) -> Dispatch {
        self.dispatch_with(permit, scope, |validated_scope| {
            let text = self.authority.sender.send_preview(validated_scope, payload);
            Ok(ModelOutput { text })
        })
    }
}

impl Broker<SyntheticByokAuthority> {
    fn dispatch(
        &self,
        permit: &Permit<SyntheticByokAuthority>,
        scope: Scope,
        payload: ModelPayload,
    ) -> Dispatch {
        self.dispatch_with(permit, scope, |validated_scope| {
            // This is an exact check for a known fixture value, not secret detection.
            if payload.prompt.contains(FICTIONAL_BYOK_CANARY) {
                return Err(DispatchFailure::CanaryInPrompt);
            }
            let canary = self.authority.vault.read();
            let reply = self.authority.sender.send_byok(
                validated_scope,
                payload,
                AuthorizationHeader(canary),
            );
            // Check only the exact known canary in one complete fake reply.
            // This is neither streaming protection nor general secret detection.
            if reply.contains(canary) {
                return Err(DispatchFailure::ReflectedCanary);
            }
            Ok(ModelOutput { text: reply })
        })
    }
}

struct PreviewAuthority {
    sender: FakeSender<PreviewAuthority>,
}

struct SyntheticByokAuthority {
    vault: FakeVault,
    sender: FakeSender<SyntheticByokAuthority>,
}

struct FakeVault {
    reads: AtomicUsize,
}

impl FakeVault {
    fn new() -> Self {
        Self {
            reads: AtomicUsize::new(0),
        }
    }

    fn read(&self) -> &'static str {
        self.reads.fetch_add(1, Ordering::Relaxed);
        FICTIONAL_BYOK_CANARY
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }
}

// Fake credential input is separate from the typed model payload; intentionally
// no Debug or serialization implementation for credential-bearing fixture types.
struct AuthorizationHeader<'a>(&'a str);

struct FakeSender<A> {
    reply: &'static str,
    traffic: Mutex<(usize, Option<SendObservation>)>,
    before_record: Option<Box<dyn Fn() + Send + Sync>>,
    authority: PhantomData<fn() -> A>,
}

impl<A> FakeSender<A> {
    fn new(reply: &'static str) -> Self {
        Self {
            reply,
            traffic: Mutex::new((0, None)),
            before_record: None,
            authority: PhantomData,
        }
    }

    fn record(&self, scope: Scope, payload: ModelPayload, saw_authorization: bool) -> &'static str {
        if let Some(before_record) = &self.before_record {
            before_record();
        }
        let mut traffic = self.traffic.lock().unwrap();
        traffic.0 += 1;
        traffic.1 = Some(SendObservation {
            scope,
            payload,
            saw_authorization,
        });
        self.reply
    }

    fn sends(&self) -> usize {
        self.traffic.lock().unwrap().0
    }

    fn observation(&self) -> Option<SendObservation> {
        self.traffic.lock().unwrap().1
    }
}

impl FakeSender<PreviewAuthority> {
    fn send_preview(&self, scope: Scope, payload: ModelPayload) -> &'static str {
        self.record(scope, payload, false)
    }
}

impl FakeSender<SyntheticByokAuthority> {
    fn send_byok(
        &self,
        scope: Scope,
        payload: ModelPayload,
        authorization_header: AuthorizationHeader<'_>,
    ) -> &'static str {
        // Keep only evidence that the exact fictional value reached the sender.
        let saw_authorization = authorization_header.0 == FICTIONAL_BYOK_CANARY;
        self.record(scope, payload, saw_authorization)
    }
}

#[derive(Clone, Copy)]
struct SendObservation {
    scope: Scope,
    payload: ModelPayload,
    saw_authorization: bool,
}
