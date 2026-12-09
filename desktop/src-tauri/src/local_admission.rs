//! Bounded admission for a freshly verified bundled Local interpreter.
//!
//! Production bundled startup has no ambient authority: the only admissible
//! provider credential is the user's own key in the OS keyring, reached through
//! [`ProviderKeys`]. The explicit `ChooseLocal` setup action is the only consent
//! token; neither verification nor a remembered marker can substitute for it.
//! The key is read after consent and handed to the launcher in a non-`Debug`
//! wrapper. No key material is ever put in an admission error, a status, or a
//! webview value.

// The setup shell is compiled only with `bundled-runtime`; plain test and
// `local-dev` builds still compile this module but never construct its
// admission authority.
#![cfg_attr(not(feature = "bundled-runtime"), allow(dead_code))]

use std::path::PathBuf;

use crate::provider_key::{ProviderKeys, UserKeyAdapter};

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

/// The explicit first-run Local choice. This is the only consent the bundled
/// admission authority accepts. The private field prevents any other module
/// from manufacturing consent without calling this constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChooseLocal(());

impl ChooseLocal {
    pub(crate) fn new() -> Self {
        Self(())
    }
}

/// Metadata-visible provider session. It is non-secret and is rebuilt from the
/// metadata file for every attempt, never cached from an earlier launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalKeySession {
    service: String,
}

impl LocalKeySession {
    #[allow(dead_code)]
    pub(crate) fn service(&self) -> &str {
        &self.service
    }
}

/// The grant rechecked in the same attempt. Still non-secret: it says which
/// configured service this launch would use, not what its credential is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UserKeyGrant {
    service: String,
}

impl UserKeyGrant {
    #[allow(dead_code)]
    pub(crate) fn service(&self) -> &str {
        &self.service
    }
}

/// Admission authority backed by the OS keyring store managed on the bundled
/// setup path. `consent` is supplied only by an explicit `ChooseLocal` action.
pub(crate) struct UserKeyAdmission<'a> {
    keys: &'a ProviderKeys,
    consent: Option<ChooseLocal>,
}

impl<'a> UserKeyAdmission<'a> {
    pub(crate) fn new(keys: &'a ProviderKeys, consent: Option<ChooseLocal>) -> Self {
        Self { keys, consent }
    }
}

impl LocalAdmissionSource for UserKeyAdmission<'_> {
    type Session = LocalKeySession;
    type Grant = UserKeyGrant;
    type ReadyAdapter = UserKeyAdapter;

    fn current_session(&mut self) -> Option<Self::Session> {
        // Validation happens before consent and before any keyring call: an
        // unknown service, a missing field, or a malformed URL/model is not a
        // session at all.
        self.keys
            .admission_metadata()
            .ok()
            .map(|metadata| LocalKeySession {
                service: metadata.service,
            })
    }

    fn eligible_grant(&mut self, session: &Self::Session) -> Option<Self::Grant> {
        let metadata = self.keys.admission_metadata().ok()?;
        (metadata.service == session.service).then_some(UserKeyGrant {
            service: metadata.service,
        })
    }

    fn has_current_text_consent(&mut self, _: &Self::Session, _: &Self::Grant) -> bool {
        self.consent == Some(ChooseLocal(()))
    }

    fn prepare_adapter(
        &mut self,
        session: &Self::Session,
        grant: &Self::Grant,
    ) -> Result<Self::ReadyAdapter, ()> {
        // Recheck consent at the point of the only keyring read. Even a caller
        // that bypassed the ordered checks cannot turn a key into an adapter
        // without the explicit user action.
        if self.consent != Some(ChooseLocal(())) || session.service != grant.service {
            return Err(());
        }
        let access = self.keys.load_admission_access().map_err(|_| ())?;
        if access.service() != grant.service {
            return Err(());
        }
        Ok(UserKeyAdapter::new(access))
    }
}

#[cfg(test)]
mod tests;
