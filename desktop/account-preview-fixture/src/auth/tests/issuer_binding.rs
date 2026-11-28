use super::*;

const GRANTED_ID: &str = "3f2504e0-4f89-41d3-9a0c-0305e82c3302";
const DENIED_ID: &str = "3f2504e0-4f89-41d3-9a0c-0305e82c3303";

#[derive(Clone, Copy)]
pub(super) enum FixtureAccount {
    Granted,
    Denied,
}

impl FixtureAccount {
    fn account_id(self) -> &'static str {
        match self {
            Self::Granted => GRANTED_ID,
            Self::Denied => DENIED_ID,
        }
    }

    pub(super) fn subject(self) -> &'static str {
        match self {
            Self::Granted => "fixture-granted-subject",
            Self::Denied => "fixture-denied-subject",
        }
    }

    pub(super) fn session_id(self) -> &'static str {
        match self {
            Self::Granted => "fixture-granted-session",
            Self::Denied => "fixture-denied-session",
        }
    }

    fn granted(self) -> bool {
        matches!(self, Self::Granted)
    }
}

pub(super) struct InferenceSession {
    issuer: String,
    subject: String,
    session_id: String,
    access_token: Zeroizing<String>,
    account_id: AccountId,
    capability: Zeroizing<String>,
    deadline: Instant,
    expires_at: i64,
    granted: bool,
}

impl InferenceSession {
    pub(super) fn issue(
        issuer: &str,
        account: FixtureAccount,
        lifetime: Duration,
    ) -> Result<Self, AuthError> {
        let expires_at = epoch_seconds(SystemTime::now() + lifetime).ok_or(AuthError::Internal)?;
        let deadline = Instant::now() + lifetime;
        Ok(Self {
            issuer: issuer.to_owned(),
            subject: account.subject().to_owned(),
            session_id: account.session_id().to_owned(),
            access_token: Zeroizing::new(random_b64()?),
            account_id: AccountId::parse(account.account_id())?,
            capability: Zeroizing::new(random_b64()?),
            deadline,
            expires_at,
            granted: account.granted(),
        })
    }

    pub(super) fn access_token(&self) -> &str {
        &self.access_token
    }
}

// Test-admin provisioning only. No browser credential, subject or session ID
// crosses this boundary. The expiration is Unix seconds for the worker setup.
pub(super) struct InferenceBinding {
    pub(super) account_id: AccountId,
    pub(super) capability: Zeroizing<String>,
    pub(super) expires_at: i64,
    pub(super) granted: bool,
}

fn epoch_seconds(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()
}

impl SyntheticIssuer {
    pub(super) fn for_inference(account: FixtureAccount) -> Self {
        let issuer = Self::new();
        {
            let mut state = issuer.shared.lock().unwrap();
            state.inference_account = Some(account);
            state.access_options.account_id = account.account_id().to_owned();
            if !account.granted() {
                state.access_options.status = "preview_not_enabled";
                state.access_options.include_alias = false;
            }
        }
        issuer
    }

    // This is a lookup of locally issued synthetic state, not remote token
    // introspection. An auth clone shares the original owner's binding.
    pub(super) fn inference_binding(
        &self,
        auth: &SyntheticAuth,
        tokens: &TokenBundle,
    ) -> Option<InferenceBinding> {
        if !Arc::ptr_eq(&auth.inner, &tokens.inner)
            || auth.inner.issuer != self.base.as_str().trim_end_matches('/')
        {
            return None;
        }
        let state = self.shared.lock().unwrap();
        let session = state.inference_session.as_ref()?;
        if session.issuer != auth.inner.issuer
            || !opaque_eq(&session.access_token, &tokens.access_token)
            || !opaque_eq(&session.subject, tokens.subject())
            || !opaque_eq(&session.session_id, tokens.session_id())
        {
            return None;
        }
        let wall_now = SystemTime::now();
        let now = Instant::now();
        let deadline = tokens.expires_at.min(session.deadline);
        if now >= deadline {
            return None;
        }
        let expires_at = if deadline == session.deadline {
            session.expires_at
        } else {
            // Never provision beyond the original wall deadline, even if the
            // local bundle has a tighter monotonic lifetime.
            let local_expiry = wall_now.checked_add(deadline.duration_since(now))?;
            session.expires_at.min(epoch_seconds(local_expiry)?)
        };
        if epoch_seconds(wall_now)? >= expires_at {
            return None;
        }
        Some(InferenceBinding {
            account_id: session.account_id.clone(),
            capability: session.capability.clone(),
            expires_at,
            granted: session.granted,
        })
    }
}

fn binding(
    issuer: &SyntheticIssuer,
    auth: &SyntheticAuth,
    tokens: &TokenBundle,
) -> InferenceBinding {
    issuer
        .inference_binding(auth, tokens)
        .expect("successful fixture exchange must provision a binding")
}

#[test]
fn exchanges_bind_distinct_identities_and_inference_credentials() {
    let granted = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let denied = SyntheticIssuer::for_inference(FixtureAccount::Denied);
    let (granted_auth, granted_tokens) = signed_in(&granted);
    let (denied_auth, denied_tokens) = signed_in(&denied);
    let grant = binding(&granted, &granted_auth, &granted_tokens);
    let denial = binding(&denied, &denied_auth, &denied_tokens);

    assert!(grant.account_id.as_str() == GRANTED_ID);
    assert!(denial.account_id.as_str() == DENIED_ID);
    assert!(grant.granted);
    assert!(!denial.granted);
    assert!(granted_tokens.subject() != denied_tokens.subject());
    assert!(granted_tokens.session_id() != denied_tokens.session_id());
    assert!(!opaque_eq(
        &granted_tokens.access_token,
        &denied_tokens.access_token
    ));
    assert!(!opaque_eq(&grant.capability, &denial.capability));
    for (capability, tokens) in [
        (&grant.capability, &granted_tokens),
        (&denial.capability, &denied_tokens),
    ] {
        assert!(capability.len() == 43);
        assert!(tokens.access_token.len() == 43);
        assert!(!opaque_eq(capability, &tokens.access_token));
        assert!(!opaque_eq(capability, tokens.refresh_token()));
    }
    let cloned_owner = binding(&granted, &granted_auth.clone(), &granted_tokens);
    assert!(opaque_eq(&cloned_owner.capability, &grant.capability));
    assert!(cloned_owner.expires_at == grant.expires_at);
    assert!(grant.expires_at > i64::try_from(unix_now()).unwrap());
    assert!(granted.access_requests().is_empty());
    assert!(denied.access_requests().is_empty());
}

#[test]
fn ui_ready_and_supplied_display_account_do_not_grant_inference() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Denied);
    let (auth, tokens) = signed_in(&issuer);
    assert!(matches!(
        auth.access(&tokens).ok(),
        Some(PreviewAccess::PreviewNotEnabled { account_id, .. }) if account_id.as_str() == DENIED_ID
    ));
    issuer.set_access_status("ready", true);
    issuer.set_account_id(GRANTED_ID);
    let denial = binding(&issuer, &auth, &tokens);
    assert!(!denial.granted);
    assert!(denial.account_id.as_str() == DENIED_ID);

    // Also forge the display before issuance, so the exchange cannot derive
    // the server's grant or account from AccessOptions either.
    let (auth, tokens) = signed_in(&issuer);
    assert!(matches!(
        auth.access(&tokens).ok(),
        Some(PreviewAccess::Ready { account_id, .. }) if account_id.as_str() == GRANTED_ID
    ));
    let denial = binding(&issuer, &auth, &tokens);
    assert!(!denial.granted);
    assert!(denial.account_id.as_str() == DENIED_ID);
}

#[test]
fn rejects_separate_auth_at_same_origin_and_foreign_issuer() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let (auth, tokens) = signed_in(&issuer);
    let _ = binding(&issuer, &auth, &tokens);
    assert!(issuer
        .inference_binding(&make_auth(&issuer), &tokens)
        .is_none());

    let foreign = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    assert!(issuer
        .inference_binding(&make_auth(&foreign), &tokens)
        .is_none());

    // Even the exact live record cannot authorize its original owner at a
    // different fixture origin.
    let record = issuer.shared.lock().unwrap().inference_session.take();
    foreign.shared.lock().unwrap().inference_session = record;
    assert!(foreign.inference_binding(&auth, &tokens).is_none());
    assert!(foreign.access_requests().is_empty());
    assert!(issuer.access_requests().is_empty());
}

#[test]
fn replacement_exchange_invalidates_previous_binding() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let (previous_auth, previous_tokens) = signed_in(&issuer);
    let previous = binding(&issuer, &previous_auth, &previous_tokens);
    let (auth, tokens) = signed_in(&issuer);
    let current = binding(&issuer, &auth, &tokens);
    assert!(!opaque_eq(&previous.capability, &current.capability));
    assert!(issuer
        .inference_binding(&previous_auth, &previous_tokens)
        .is_none());
}

#[test]
fn refuses_missing_or_mismatched_issuer_session_record() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let (auth, tokens) = signed_in(&issuer);
    let _ = binding(&issuer, &auth, &tokens);
    let mut session = issuer
        .shared
        .lock()
        .unwrap()
        .inference_session
        .take()
        .unwrap();
    assert!(issuer.inference_binding(&auth, &tokens).is_none());
    let fields: [fn(&mut InferenceSession) -> &mut String; 4] = [
        |session| &mut session.issuer,
        |session| &mut session.subject,
        |session| &mut session.session_id,
        |session| &mut session.access_token,
    ];
    for field in fields {
        field(&mut session).push('x');
        issuer.shared.lock().unwrap().inference_session = Some(session);
        assert!(issuer.inference_binding(&auth, &tokens).is_none());
        session = issuer
            .shared
            .lock()
            .unwrap()
            .inference_session
            .take()
            .unwrap();
        field(&mut session).pop();
    }
    issuer.shared.lock().unwrap().inference_session = Some(session);
    assert!(issuer.inference_binding(&auth, &tokens).is_some());
}

#[test]
fn refuses_expired_bundle_or_expired_issuer_record() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let (auth, mut tokens) = signed_in(&issuer);
    let _ = binding(&issuer, &auth, &tokens);
    let live = tokens.expires_at;
    tokens.expires_at = Instant::now();
    assert!(issuer.inference_binding(&auth, &tokens).is_none());
    tokens.expires_at = live;
    let mut state = issuer.shared.lock().unwrap();
    let session = state.inference_session.as_mut().unwrap();
    let server_live = session.deadline;
    session.deadline = Instant::now();
    drop(state);
    assert!(issuer.inference_binding(&auth, &tokens).is_none());

    let mut state = issuer.shared.lock().unwrap();
    let session = state.inference_session.as_mut().unwrap();
    session.deadline = server_live;
    session.expires_at = i64::try_from(unix_now()).unwrap();
    drop(state);
    assert!(issuer.inference_binding(&auth, &tokens).is_none());
}

#[test]
fn short_token_lifetime_caps_server_binding() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    issuer.set_token_mode(TokenMode::ExpiryOneSecond);
    let before = Instant::now();
    let (_, tokens) = signed_in(&issuer);
    let state = issuer.shared.lock().unwrap();
    let session = state
        .inference_session
        .as_ref()
        .expect("short session issued");
    assert!(session.deadline >= before + Duration::from_secs(1));
    assert!(session.deadline <= tokens.expires_at);
    assert!(session.expires_at <= i64::try_from(unix_now()).unwrap() + 1);
}

#[test]
fn live_bundle_deadline_caps_projected_worker_expiry() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let (auth, mut tokens) = signed_in(&issuer);
    let (issuer_deadline, issuer_expiry) = {
        let state = issuer.shared.lock().unwrap();
        let session = state.inference_session.as_ref().expect("session issued");
        (session.deadline, session.expires_at)
    };
    tokens.expires_at = Instant::now() + Duration::from_secs(60);
    assert!(tokens.expires_at < issuer_deadline);
    let mono_before = Instant::now();
    let wall_before = SystemTime::now();
    let projected = binding(&issuer, &auth, &tokens);
    let mono_after = Instant::now();
    let wall_after = SystemTime::now();
    // Bracket the wall/monotonic clock samples taken inside the lookup.
    let earliest = epoch_seconds(wall_before + tokens.expires_at.duration_since(mono_after))
        .expect("live bundle wall expiry");
    let latest = epoch_seconds(wall_after + tokens.expires_at.duration_since(mono_before))
        .expect("live bundle wall expiry");
    assert!(latest < issuer_expiry, "issuer expiry must not be the cap");
    assert!(
        (earliest..=latest).contains(&projected.expires_at),
        "worker expiry must match the shorter bundle's projected deadline"
    );
}

#[test]
fn failed_exchange_does_not_replace_live_bearer_or_inference_session() {
    let issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let (auth, tokens) = signed_in(&issuer);
    let before = binding(&issuer, &auth, &tokens);
    issuer.set_token_mode(TokenMode::Malformed);
    let check_failure = |expected_error| {
        let (wrong_auth, attempt, outcome) = begin_flow(&issuer);
        let (result, _) = run_with_browser(&wrong_auth, attempt, move || {
            send_callback(&outcome.location)
        });
        assert_eq!(result.err(), Some(expected_error));
        let after = binding(&issuer, &auth, &tokens);
        assert!(opaque_eq(&before.capability, &after.capability));
        assert!(before.expires_at == after.expires_at);
        assert!(
            matches!(
                auth.access(&tokens),
                Ok(PreviewAccess::Ready { account_id, .. }) if account_id.as_str() == GRANTED_ID
            ),
            "original owner must retain access after {expected_error:?}"
        );
    };
    check_failure(AuthError::TokenResponseMalformed);
    issuer.set_token_mode(TokenMode::Good);
    issuer.set_id_options(IdTokenOptions {
        seed: OTHER_SEED,
        ..IdTokenOptions::default()
    });
    check_failure(AuthError::IdTokenSignature);
}

#[test]
fn default_issuer_does_not_provision_inference() {
    let issuer = SyntheticIssuer::new();
    let (auth, tokens) = signed_in(&issuer);
    assert!(issuer.inference_binding(&auth, &tokens).is_none());
}
