//! Test-only stream fixture for one fictional ASCII canary.

// Its first byte occurs nowhere else in the marker.
const CANARY: &str = "KELP_SYNTHETIC_STREAM_CANARY";
// Brackets cannot be part of this marker, so replacement cannot join fragments into it.
const REPLACEMENT: &str = "[filtered]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Terminal {
    Success,
    Cancelled,
    Failed,
}

#[derive(Clone, PartialEq, Eq)]
enum Event {
    Text(String),
    Terminal(Terminal),
}

#[derive(Default)]
struct StreamBoundary {
    // Only the length of the unresolved proper prefix is carried across deltas.
    pending: usize,
    closed: bool,
    // In-memory stand-ins for the live UI, stored message and persisted event log.
    live: Vec<Event>,
    assistant_message: String,
    event_log: Vec<Event>,
}

impl StreamBoundary {
    fn push_delta(&mut self, delta: &str) {
        if self.closed {
            return;
        }
        let safe = self.filter_delta(delta);
        if !safe.is_empty() {
            self.assistant_message.push_str(&safe);
            self.record(Event::Text(safe));
        }
    }

    fn filter_delta(&mut self, delta: &str) -> String {
        let marker = CANARY.as_bytes();
        let mut safe = String::new();
        for ch in delta.chars() {
            if ch == char::from(marker[self.pending]) {
                self.pending += 1;
                if self.pending == marker.len() {
                    safe.push_str(REPLACEMENT);
                    self.pending = 0;
                }
            } else {
                // Nothing inside the prior prefix can start a new match.
                safe.push_str(&CANARY[..self.pending]);
                self.pending = 0;
                if ch == char::from(marker[0]) {
                    self.pending = 1;
                } else {
                    safe.push(ch);
                }
            }
        }
        safe
    }

    fn finish(&mut self, outcome: Terminal) {
        if self.closed {
            return;
        }
        // Do not release an unresolved candidate, even on success.
        self.pending = 0;
        self.closed = true;
        self.record(Event::Terminal(outcome));
    }

    fn record(&mut self, event: Event) {
        self.live.push(event.clone());
        self.event_log.push(event);
    }

    /// A cursor is the number of already consumed records (including terminal events).
    fn replay_from(&self, cursor: usize) -> &[Event] {
        self.event_log.get(cursor..).unwrap_or_default()
    }
}

mod replay_journal;
mod tests;
pub(crate) mod worker_protocol;
