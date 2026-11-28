//! Offline, test-only model of desktop account-session publication.
//! This module does not verify identities or issue credentials.

use std::sync::Arc;
use std::time::Instant;

struct AttemptHandle(Arc<()>);

struct AccountSession {
    expires_at: Instant,
    // Synthetic identity only; tests observe when the owned session is dropped.
    _identity: Arc<()>,
}

// Only the test descendant constructs a value. Publication consumes it.
struct VerifiedCompletion {
    attempt: AttemptHandle,
    session: AccountSession,
}

#[derive(Default)]
struct AccountSessionSlot {
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Pending {
        identity: Arc<()>,
        deadline: Instant,
    },
    SignedIn(AccountSession),
}

impl AccountSessionSlot {
    fn begin(&mut self, deadline: Instant, now: Instant) -> Option<AttemptHandle> {
        if deadline <= now {
            return None;
        }
        match &self.state {
            State::Pending { deadline, .. } if now < *deadline => return None,
            State::SignedIn(session) if now < session.expires_at => return None,
            _ => {}
        }

        let identity = Arc::new(());
        let handle = AttemptHandle(Arc::clone(&identity));
        self.state = State::Pending { identity, deadline };
        Some(handle)
    }

    fn publish(&mut self, completion: VerifiedCompletion, now: Instant) -> bool {
        // Check identity first: even an expired unrelated pending attempt is not ours to clear.
        let Some(deadline) = self.matching_deadline(&completion.attempt) else {
            return false;
        };
        if now >= deadline || now >= completion.session.expires_at {
            self.state = State::Empty;
            return false;
        }

        self.state = State::SignedIn(completion.session);
        true
    }

    fn cancel(&mut self, attempt: &AttemptHandle) -> bool {
        if self.matching_deadline(attempt).is_none() {
            return false;
        }
        self.state = State::Empty;
        true
    }

    fn current(&mut self, now: Instant) -> Option<&AccountSession> {
        if matches!(&self.state, State::SignedIn(session) if now >= session.expires_at) {
            self.state = State::Empty;
        }
        match &self.state {
            State::SignedIn(session) => Some(session),
            _ => None,
        }
    }

    /// Invalidates local state only; this is not remote revocation.
    fn clear(&mut self) {
        self.state = State::Empty;
    }

    fn matching_deadline(&self, attempt: &AttemptHandle) -> Option<Instant> {
        match &self.state {
            State::Pending { identity, deadline } if Arc::ptr_eq(identity, &attempt.0) => {
                Some(*deadline)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "account_session/tests.rs"]
mod tests;
