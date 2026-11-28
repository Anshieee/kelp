use super::*;
use std::sync::Weak;
use std::time::Duration;

struct Timeline(Instant);

impl Timeline {
    fn new() -> Self {
        Self(Instant::now())
    }

    fn at(&self, ticks: u64) -> Instant {
        self.0 + Duration::from_millis(ticks)
    }
}

fn completion(attempt: &AttemptHandle, expires_at: Instant) -> (VerifiedCompletion, Weak<()>) {
    let identity = Arc::new(());
    let observer = Arc::downgrade(&identity);
    let completion = VerifiedCompletion {
        attempt: AttemptHandle(Arc::clone(&attempt.0)),
        session: AccountSession {
            expires_at,
            _identity: identity,
        },
    };
    (completion, observer)
}

#[test]
fn first_completion_publishes_and_duplicate_cannot_replace_it() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    assert!(slot.current(t.at(0)).is_none());
    let attempt = slot.begin(t.at(10), t.at(0)).expect("begin first attempt");
    assert!(slot.current(t.at(1)).is_none());
    let (first, first_identity) = completion(&attempt, t.at(20));
    let (duplicate, duplicate_identity) = completion(&attempt, t.at(30));

    assert!(slot.publish(first, t.at(9)));
    assert!(!slot.publish(duplicate, t.at(9)));
    assert!(duplicate_identity.upgrade().is_none());
    assert!(first_identity.upgrade().is_some());
    assert!(slot.current(t.at(19)).is_some());
    assert!(slot.current(t.at(20)).is_none());
    assert!(first_identity.upgrade().is_none());
}

#[test]
fn begin_refuses_deadlines_at_or_before_now() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();

    assert!(slot.begin(t.at(0), t.at(1)).is_none());
    assert!(slot.begin(t.at(1), t.at(1)).is_none());
    assert!(slot.begin(t.at(2), t.at(1)).is_some());
}

#[test]
fn begin_refuses_live_pending_or_signed_in_state() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    let attempt = slot.begin(t.at(10), t.at(0)).expect("begin first attempt");
    let (verified, _) = completion(&attempt, t.at(20));

    assert!(slot.begin(t.at(11), t.at(9)).is_none());
    assert!(slot.publish(verified, t.at(9)));
    assert!(slot.begin(t.at(30), t.at(19)).is_none());
    assert!(slot.current(t.at(19)).is_some());
}

#[test]
fn foreign_attempt_with_same_deadline_cannot_publish_or_cancel() {
    let t = Timeline::new();
    let mut source = AccountSessionSlot::default();
    let mut target = AccountSessionSlot::default();
    let foreign = source.begin(t.at(10), t.at(0)).expect("begin source");
    let local = target.begin(t.at(10), t.at(0)).expect("begin target");
    let (wrong_slot, discarded) = completion(&foreign, t.at(20));
    let (source_verified, _) = completion(&foreign, t.at(20));
    let (target_verified, _) = completion(&local, t.at(20));

    assert!(!target.cancel(&foreign));
    assert!(!target.publish(wrong_slot, t.at(1)));
    assert!(discarded.upgrade().is_none());
    assert!(target.publish(target_verified, t.at(1)));
    assert!(source.publish(source_verified, t.at(1)));
}

#[test]
fn cancellation_before_publication_discards_late_completion() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    let attempt = slot.begin(t.at(10), t.at(0)).expect("begin attempt");
    let (late, discarded) = completion(&attempt, t.at(20));

    assert!(slot.cancel(&attempt));
    assert!(!slot.cancel(&attempt));
    assert!(!slot.publish(late, t.at(1)));
    assert!(discarded.upgrade().is_none());
    assert!(slot.current(t.at(1)).is_none());
    assert!(slot.begin(t.at(10), t.at(1)).is_some());
}

#[test]
fn publication_before_cancellation_keeps_session() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    let attempt = slot.begin(t.at(10), t.at(0)).expect("begin attempt");
    let (verified, identity) = completion(&attempt, t.at(20));

    assert!(slot.publish(verified, t.at(1)));
    assert!(!slot.cancel(&attempt));
    assert!(slot.current(t.at(1)).is_some());
    assert!(identity.upgrade().is_some());
}

#[test]
fn begin_at_old_attempt_deadline_replaces_only_expired_pending() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    let old = slot.begin(t.at(10), t.at(0)).expect("begin old attempt");
    let (late, discarded) = completion(&old, t.at(10));
    let new = slot
        .begin(t.at(20), t.at(10))
        .expect("replace expired attempt");
    let (verified, _) = completion(&new, t.at(30));

    assert!(!slot.cancel(&old));
    assert!(!slot.publish(late, t.at(10)));
    assert!(discarded.upgrade().is_none());
    assert!(slot.publish(verified, t.at(10)));
}

#[test]
fn stale_completion_leaves_even_an_expired_newer_attempt_untouched() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    let old = slot.begin(t.at(10), t.at(0)).expect("begin old attempt");
    let (late, _) = completion(&old, t.at(30));
    assert!(slot.cancel(&old));
    let new = slot.begin(t.at(20), t.at(1)).expect("begin new attempt");

    assert!(!slot.publish(late, t.at(20)));
    assert!(slot.cancel(&new), "the newer identity must still match");
}

#[test]
fn matching_completion_at_or_after_attempt_deadline_retires_attempt() {
    let t = Timeline::new();
    for now in [t.at(10), t.at(11)] {
        let mut slot = AccountSessionSlot::default();
        let attempt = slot.begin(t.at(10), t.at(0)).expect("begin attempt");
        let (late, discarded) = completion(&attempt, t.at(20));
        assert!(slot.begin(t.at(20), t.at(9)).is_none());

        assert!(!slot.publish(late, now));
        assert!(discarded.upgrade().is_none());
        assert!(!slot.cancel(&attempt), "matched expired attempt is retired");
        assert!(slot.current(now).is_none());
        assert!(slot.begin(t.at(20), now).is_some());
    }
}

#[test]
fn matching_completion_at_or_after_session_expiry_allows_retry() {
    let t = Timeline::new();
    for now in [t.at(10), t.at(11)] {
        let mut slot = AccountSessionSlot::default();
        let attempt = slot.begin(t.at(20), t.at(0)).expect("begin attempt");
        let (expired_candidate, discarded) = completion(&attempt, t.at(10));

        assert!(!slot.publish(expired_candidate, now));
        assert!(discarded.upgrade().is_none());
        assert!(slot.current(now).is_none());
        let retry = slot
            .begin(t.at(20), now)
            .expect("retry while deadline lives");
        let (verified, _) = completion(&retry, t.at(30));
        assert!(slot.publish(verified, now));
    }
}

#[test]
fn begin_can_drop_expired_session_without_current_first() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    let attempt = slot.begin(t.at(10), t.at(0)).expect("begin attempt");
    let (verified, identity) = completion(&attempt, t.at(20));
    assert!(slot.publish(verified, t.at(1)));

    let retry = slot
        .begin(t.at(30), t.at(20))
        .expect("replace expired session");
    assert!(identity.upgrade().is_none());
    let (verified, _) = completion(&retry, t.at(40));
    assert!(slot.publish(verified, t.at(20)));
}

#[test]
fn clear_invalidates_pending_and_drops_signed_in_session() {
    let t = Timeline::new();
    let mut slot = AccountSessionSlot::default();
    let old = slot.begin(t.at(10), t.at(0)).expect("begin old attempt");
    let (late, discarded) = completion(&old, t.at(20));
    slot.clear();
    assert!(!slot.cancel(&old));

    let new = slot.begin(t.at(10), t.at(1)).expect("begin new attempt");
    let (verified, identity) = completion(&new, t.at(20));
    assert!(!slot.publish(late, t.at(2)));
    assert!(discarded.upgrade().is_none());
    assert!(slot.publish(verified, t.at(2)));

    slot.clear();
    slot.clear();
    assert!(identity.upgrade().is_none());
    assert!(slot.current(t.at(2)).is_none());
    assert!(slot.begin(t.at(10), t.at(2)).is_some());
}
