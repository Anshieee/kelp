//! Fixture-only reconnect view over one in-flight stream. Not a production
//! transport, resume mechanism, or durable cursor.
//!
//! A fresh reader carries the caller's asserted scope and is accepted only if
//! it matches the trusted [`Binding`] captured when the fixture stream starts.
//! A detach returns an opaque [`Checkpoint`] that carries a private per-stream
//! [`Arc`] identity and a consumed offset. Resuming requires both a fresh
//! [`Claim`] for the actual binding and pointer equality with that identity, so
//! a valid checkpoint cannot be reconnected under another signed-in account,
//! another stream, or a replacement stream with identical metadata.
//!
//! A checkpoint may be retried: a caller may resume a previously consumed
//! offset. The cursor promises no repeat within a single view as it advances;
//! it does not promise global exactly-once across concurrent views and there
//! is no per-poll authorization or revocation claim. Reading releases only
//! already-filtered [`Event`] records, so a partially matched marker is never
//! exposed.

use super::super::replay_journal::Scope;
use super::super::{Event, StreamBoundary};
use std::sync::Arc;

/// Fixed errors deliberately carry no ID, text, or record content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReaderError {
    /// A scope ID is malformed; no binding, claim or checkpoint was created.
    InvalidScope,
    /// The claim names a different account, launch or request.
    Scope,
    /// The checkpoint belongs to a different fixture stream.
    Stale,
    /// The consumed position is ahead of the records currently available.
    Cursor,
    /// No fixture stream has started, so there is nothing to read.
    Unbound,
}

/// Trusted snapshot of the owner context a stream started under, plus the
/// private identity that distinguishes this stream from every other one, even
/// across adapter instances with identical metadata.
pub(super) struct Binding {
    scope: [String; 3],
    stream: Arc<()>,
}

impl Binding {
    pub(super) fn new(account: &str, launch: &str, request: &str) -> Result<Self, ReaderError> {
        // Reuse the journal's exact scope-shape validation.
        Scope::new(account, launch, request).map_err(|_| ReaderError::InvalidScope)?;
        Ok(Self {
            scope: [account.to_owned(), launch.to_owned(), request.to_owned()],
            stream: Arc::new(()),
        })
    }

    fn admits_scope(&self, scope: Scope<'_>) -> Result<(), ReaderError> {
        let bound = Scope::new(&self.scope[0], &self.scope[1], &self.scope[2])
            .map_err(|_| ReaderError::InvalidScope)?;
        if scope != bound {
            return Err(ReaderError::Scope);
        }
        Ok(())
    }

    fn admits_stream(&self, stream: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.stream, stream)
    }
}

/// A caller's assertion about the stream it wants to open or resume. It
/// borrows the caller's own trusted context; the fixture compares it against
/// [`Binding`] at each open and resume.
pub(super) struct Claim<'a> {
    scope: Scope<'a>,
}

impl<'a> Claim<'a> {
    pub(super) fn new(
        account: &'a str,
        launch: &'a str,
        request: &'a str,
    ) -> Result<Self, ReaderError> {
        Ok(Self {
            scope: Scope::new(account, launch, request).map_err(|_| ReaderError::InvalidScope)?,
        })
    }
}

/// Opaque in-fixture position. Fields are private, so a checkpoint can only
/// come from a live reader of this adapter; it is not a wire format. It holds
/// no account metadata: the stream identity already binds the exact scope.
pub(super) struct Checkpoint {
    stream: Arc<()>,
    cursor: usize,
}

/// One live view. Dropping it loses only the position; the stream is
/// untouched, which is what makes detach and reconnect observable.
pub(super) struct ActiveReader {
    stream: Arc<()>,
    cursor: usize,
}

impl ActiveReader {
    /// Open a fresh view at the start of the stream.
    pub(super) fn start(binding: &Binding, claim: Claim<'_>) -> Result<Self, ReaderError> {
        binding.admits_scope(claim.scope)?;
        Ok(Self {
            stream: Arc::clone(&binding.stream),
            cursor: 0,
        })
    }

    /// Resume from a checkpoint the caller may retry. The fresh claim is
    /// checked against the actual binding, the checkpoint must identify
    /// exactly this stream, and `consumed` is the number of records currently
    /// available. A previously consumed offset is allowed.
    pub(super) fn resume(
        binding: &Binding,
        claim: Claim<'_>,
        checkpoint: &Checkpoint,
        consumed: usize,
    ) -> Result<Self, ReaderError> {
        if !binding.admits_stream(&checkpoint.stream) {
            return Err(ReaderError::Stale);
        }
        binding.admits_scope(claim.scope)?;
        if checkpoint.cursor > consumed {
            return Err(ReaderError::Cursor);
        }
        Ok(Self {
            stream: Arc::clone(&checkpoint.stream),
            cursor: checkpoint.cursor,
        })
    }

    /// Return the suffix after the consumed position and advance to the end of
    /// what was just released. The exact end is valid and empty while the
    /// worker is still pending; a position past the available records is
    /// rejected without releasing anything. Scope is not re-evaluated here.
    pub(super) fn poll<'s>(
        &mut self,
        binding: &Binding,
        stream: &'s StreamBoundary,
    ) -> Result<&'s [Event], ReaderError> {
        if !binding.admits_stream(&self.stream) {
            return Err(ReaderError::Stale);
        }
        let consumed = stream.replay_from(0).len();
        if self.cursor > consumed {
            return Err(ReaderError::Cursor);
        }
        let events = stream.replay_from(self.cursor);
        self.cursor = consumed;
        Ok(events)
    }

    pub(super) fn detach(self) -> Checkpoint {
        Checkpoint {
            stream: self.stream,
            cursor: self.cursor,
        }
    }

    pub(super) fn cursor(&self) -> usize {
        self.cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_rejects_a_checkpoint_ahead_of_the_records() {
        let mut stream = StreamBoundary::default();
        stream.push_delta("Hello, ");
        let binding = Binding::new("account-a", "launch-a", "request-a").expect("binding");
        let claim = Claim::new("account-a", "launch-a", "request-a").expect("claim");
        let mut reader = ActiveReader::start(&binding, claim).expect("start");
        let first = reader.poll(&binding, &stream).expect("first poll");
        assert!(first == [Event::Text("Hello, ".to_owned())].as_slice());

        let mut checkpoint = reader.detach();
        // Descendant module: forge an ahead position without public API.
        checkpoint.cursor = 2;
        let claim = Claim::new("account-a", "launch-a", "request-a").expect("claim");
        assert!(
            ActiveReader::resume(&binding, claim, &checkpoint, 1).err()
                == Some(ReaderError::Cursor)
        );
    }
}
