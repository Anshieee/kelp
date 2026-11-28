//! Bounded admission for a freshly verified bundled Local interpreter.

#[cfg(feature = "bundled-runtime")]
use std::convert::Infallible;
use std::path::PathBuf;

/// Internal, payload-free reasons to refuse Local before launching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionDenial {
    NoSession,
    NoGrant,
    ConsentRequired,
    AdapterUnavailable,
}

/// Admission refusal and an error from an attempted launch are distinct.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartError<E> {
    Denied(AdmissionDenial),
    Launch(E),
}

/// Rust-owned authority consulted anew for each Local attempt.
pub(crate) trait LocalAdmissionSource {
    type Session;
    type Grant;
    type ReadyAdapter;

    fn current_session(&mut self) -> Option<Self::Session>;
    fn eligible_grant(&mut self, session: &Self::Session) -> Option<Self::Grant>;
    fn has_current_text_consent(&mut self, session: &Self::Session, grant: &Self::Grant) -> bool;
    fn prepare_adapter(
        &mut self,
        session: &Self::Session,
        grant: &Self::Grant,
    ) -> Result<Self::ReadyAdapter, ()>;
}

/// Pass the verified interpreter and owned adapter to the one-shot guarded
/// launcher only after every admission step succeeds.
pub(crate) fn admit_and_launch<S: LocalAdmissionSource, T, E>(
    interpreter: PathBuf,
    source: &mut S,
    launch: impl FnOnce(PathBuf, S::ReadyAdapter) -> Result<T, E>,
) -> Result<T, StartError<E>> {
    let session = source
        .current_session()
        .ok_or(StartError::Denied(AdmissionDenial::NoSession))?;
    let grant = source
        .eligible_grant(&session)
        .ok_or(StartError::Denied(AdmissionDenial::NoGrant))?;
    if !source.has_current_text_consent(&session, &grant) {
        return Err(StartError::Denied(AdmissionDenial::ConsentRequired));
    }
    let adapter = source
        .prepare_adapter(&session, &grant)
        .map_err(|()| StartError::Denied(AdmissionDenial::AdapterUnavailable))?;
    launch(interpreter, adapter).map_err(StartError::Launch)
}

/// The packaged shell has no configured admission authority or ready adapter.
#[cfg(feature = "bundled-runtime")]
pub(crate) struct UnconfiguredAdmission;

#[cfg(feature = "bundled-runtime")]
impl LocalAdmissionSource for UnconfiguredAdmission {
    type Session = Infallible;
    type Grant = Infallible;
    type ReadyAdapter = Infallible;

    fn current_session(&mut self) -> Option<Self::Session> {
        None
    }

    fn eligible_grant(&mut self, session: &Self::Session) -> Option<Self::Grant> {
        match *session {}
    }

    fn has_current_text_consent(&mut self, session: &Self::Session, _: &Self::Grant) -> bool {
        match *session {}
    }

    fn prepare_adapter(
        &mut self,
        session: &Self::Session,
        _: &Self::Grant,
    ) -> Result<Self::ReadyAdapter, ()> {
        match *session {}
    }
}

#[cfg(test)]
mod tests;
