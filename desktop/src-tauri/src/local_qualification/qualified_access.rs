//! Authenticated qualification admission: one exact `Ready` observation to one
//! descriptor-pinned install handle.
//!
//! [`ReadyLaunch::prepare`] is the only constructor. It takes the exact
//! [`GatewaySession`] produced by a completed native sign-in, performs exactly
//! one authenticated `GET /desktop/v1/access` through
//! [`GatewaySession::access`] under the caller's absolute deadline and one-way
//! cancellation flag, and then:
//!
//! * admits only [`GatewayAccess::Ready`], retaining the exact policy version
//!   the gateway reported;
//! * returns one fixed, payload-free refusal for
//!   [`GatewayAccess::PreviewNotEnabled`], [`GatewayAccess::PreviewExpired`],
//!   [`GatewayAccess::ConsentRequired`] and [`GatewayAccess::ServicePaused`].
//!   A non-`Ready` status never reaches the filesystem: the policy version
//!   those three variants carry is ignored, never copied, compared, retained,
//!   or rendered;
//! * on the exact `Ready` branch only, calls
//!   [`PreparedAccountRuntime::prepare`] with the launcher's trusted absolute
//!   app-data path and the session's own
//!   [`AccountId`](crate::local_qualification::gateway_wire::AccountId).
//!
//! # Deadline, cancellation, and drop
//!
//! The admission gate is biased in one fixed order: cancellation, then the
//! absolute deadline, then the access future. It is checked before any request
//! work, again after the access observation returns, again before the bounded
//! synchronous path walk, and again after that walk. If cancellation or the
//! deadline wins the race, `tokio::select!` drops the in-flight access future,
//! so no request is retried, re-armed, or allowed to outlive the decision. A
//! result observed exactly at the deadline (`now >= deadline`) or after
//! cancellation is refused rather than published.
//!
//! # Handoff
//!
//! [`ReadyLaunch::path_for_spawn`] exposes only the existing
//! [`PreparedAccountRuntime::path_for_spawn`] read-only, descriptor-revalidated
//! path for the immediate pre-handshake supervisor spawn. It creates nothing,
//! follows no symlink, repairs nothing, and returns one content-free
//! [`AdmissionError::Storage`] on any refusal. The walk is bounded in syscall
//! count, not in wall time: it performs one fixed reopen-and-compare sequence
//! and takes no timer. The future supervisor takes that path and must
//! revalidate it again at the point it uses it; this method makes no same-UID
//! confinement and no atomic-handoff claim.
//!
//! [`ReadyLaunch::revalidate_for_install`] consumes the value, performs a new
//! typed access read under a fresh deadline and cancellation source, and
//! refuses [`AdmissionError::PolicyChanged`] unless the access is still exactly
//! `Ready` for the exact retained policy version. Only that successful path
//! returns the distinct opaque [`RevalidatedLaunch`]; a refusal drops the
//! session, the retained descriptors, and the policy version together. The
//! same call revalidates the retained descriptors read-only against the same
//! path identity, and the returned value keeps those descriptors alive for the
//! bridge handoff. The walk is bounded in syscall count, not wall time, and
//! the handoff is not atomic: the outer owner must also validate the current
//! attempt identity and a fresh activation phase at that same instant.
//!
//! [`RevalidatedLaunch::into_gateway_session`] is the only bridge handoff and
//! exists only on the type produced by a successful
//! [`ReadyLaunch::revalidate_for_install`]. It is consuming, so a caller
//! cannot both retain the descriptor hold and give the session to the bridge.
//! [`RevalidatedLaunch::path_for_spawn`] exposes the same read-only
//! descriptor-revalidated path for a supervisor handoff; it is likewise
//! bounded in syscall count rather than wall time, and the supervisor must
//! revalidate the path again at the point it uses it.
//! The four retained descriptors live as long as the value, so the supervisor
//! spawn never reopens a path string. One launch belongs to one session
//! generation: the exact immutable [`GatewaySession`] already pins that
//! generation, so no redundant counter is added. The caller must still require
//! the live access observation and its own fresh outer attempt before the
//! install. The value is never cached by account, shared across generations,
//! or reused after it ends.
//!
//! # Out of scope
//!
//! No consent acknowledgement ([`GatewaySession::accept_text_consent`] is never
//! called), no bootstrap, no revoke, no session retry, no listener, no browser,
//! no database, no socket, no gateway mutation of any kind. No account
//! identifier, policy version, bearer, path, inode, or OS error detail is
//! persisted, logged, or placed in an error or `Debug` rendering.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fmt;
use std::path::Path;

use tokio::time::Instant;

use crate::local_qualification::account_launch::{AccountLaunchError, PreparedAccountRuntime};
use crate::local_qualification::bridge_upstream::BridgeCancellation;
use crate::local_qualification::gateway_wire::{GatewayAccess, GatewayRefusal, PolicyVersion};
use crate::local_qualification::profile::{GatewayClientError, GatewaySession};

/// One fixed qualification admission refusal.
///
/// Every variant is payload-free: no account identifier, policy version,
/// bearer, path, inode, mode, status text, or OS error text can reach a caller
/// through `Display` or `Debug`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionError {
    /// The caller's one-way cancellation flag was observed set.
    Cancelled,
    /// The absolute monotonic deadline had already elapsed. Also carries the
    /// frozen client's own request timeout.
    DeadlineExpired,
    /// The authenticated access request could not reach or complete with the
    /// gateway for a non-timeout transport reason.
    Transport,
    /// The verified session's signed access expiry is no longer in the future,
    /// or a live access read returned the frozen `401 session_expired` refusal.
    SessionExpired,
    /// A live access read returned the frozen `401 invalid_token` refusal; the
    /// exact session credential is no longer accepted. This is distinct from a
    /// local signed-expiry observation.
    InvalidSession,
    /// A live access read returned the frozen `503 service_unavailable`
    /// refusal. No grant, consent, or policy state was observed.
    ServiceUnavailable,
    /// The system clock could not supply a non-negative UTC epoch.
    ClockUnavailable,
    /// `access` reported no live preview grant.
    PreviewNotEnabled,
    /// `access` reported an expired preview grant.
    PreviewExpired,
    /// `access` reported missing or stale text consent. Consent is never
    /// recorded here.
    ConsentRequired,
    /// `access` reported the service paused.
    ServicePaused,
    /// A revalidating access read no longer names the exact retained policy
    /// version.
    PolicyChanged,
    /// The account runtime descriptors or their read-only revalidation
    /// refused. Never carries a path or OS detail.
    Storage,
    /// Any other frozen client or wire refusal, collapsed to one fixed class.
    Gateway,
}

impl AdmissionError {
    /// The stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "admission_cancelled",
            Self::DeadlineExpired => "admission_deadline_expired",
            Self::Transport => "admission_transport",
            Self::SessionExpired => "admission_session_expired",
            Self::InvalidSession => "admission_invalid_session",
            Self::ServiceUnavailable => "admission_service_unavailable",
            Self::ClockUnavailable => "admission_clock_unavailable",
            Self::PreviewNotEnabled => "admission_preview_not_enabled",
            Self::PreviewExpired => "admission_preview_expired",
            Self::ConsentRequired => "admission_consent_required",
            Self::ServicePaused => "admission_service_paused",
            Self::PolicyChanged => "admission_policy_changed",
            Self::Storage => "admission_storage",
            Self::Gateway => "admission_gateway",
        }
    }
}

impl fmt::Display for AdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for AdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "AdmissionError({})", self.code())
    }
}

impl std::error::Error for AdmissionError {}

/// One admitted qualification launch before the final install revalidation.
///
/// Private fields only: the exact authenticated session, the descriptor-pinned
/// account runtime, and the exact `Ready` policy version. The value is not
/// `Clone`, exposes no session getter and no policy getter, and keeps its
/// descriptors open until it is dropped, used for the immediate
/// [`ReadyLaunch::path_for_spawn`] observation, or consumed by
/// [`ReadyLaunch::revalidate_for_install`].
pub(crate) struct ReadyLaunch {
    session: GatewaySession,
    runtime: PreparedAccountRuntime,
    policy_version: PolicyVersion,
}

impl fmt::Debug for ReadyLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ReadyLaunch(..)")
    }
}

impl ReadyLaunch {
    /// Authenticate admission once and prepare the exact account runtime leaf.
    ///
    /// `app_data` is the trusted absolute app-data directory path prepared by
    /// the qualification launcher; it is never derived from the environment or
    /// the current directory. The access read is the frozen
    /// [`GatewaySession::access`] call under `deadline` and `cancel.flag()`.
    pub(crate) async fn prepare(
        session: GatewaySession,
        app_data: &Path,
        deadline: Instant,
        cancel: &BridgeCancellation,
    ) -> Result<Self, AdmissionError> {
        gate(deadline, Instant::now(), cancel.is_cancelled())?;
        let access =
            await_access(session.access(deadline, cancel.flag()), deadline, cancel).await?;
        gate(deadline, Instant::now(), cancel.is_cancelled())?;
        let policy_version = decide(&access, None)?;
        // The access document is not retained: only the exact `Ready` version
        // is kept, and a non-`Ready` version never leaves this scope.
        drop(access);

        // Only the exact `Ready` branch above can reach the filesystem, and
        // the bounded synchronous walk is framed by two fresh gate checks.
        gate(deadline, Instant::now(), cancel.is_cancelled())?;
        let runtime =
            PreparedAccountRuntime::prepare(app_data, session.account_id()).map_err(map_storage)?;
        gate(deadline, Instant::now(), cancel.is_cancelled())?;

        Ok(Self {
            session,
            runtime,
            policy_version,
        })
    }

    /// Revalidate the retained descriptors read-only for the immediate
    /// pre-handshake supervisor spawn.
    ///
    /// The walk reopens the stored path without following symlinks and compares
    /// the fresh identities with the retained ones. It is bounded in syscall
    /// count, not wall time, and takes no timer. This is not a confinement or
    /// atomic-handoff guarantee: the supervisor takes the returned path and
    /// must revalidate it again at the point it uses it.
    pub(crate) fn path_for_spawn(&self) -> Result<&Path, AdmissionError> {
        self.runtime.path_for_spawn().map_err(map_storage)
    }

    /// Consume the value and produce the only final bridge handoff.
    ///
    /// Performs one new typed access read under the fresh `deadline` and
    /// `cancel`, and succeeds only when the access is still exactly `Ready` for
    /// the exact original policy version and the retained descriptors still
    /// name the same path identity read-only. It returns the distinct opaque
    /// [`RevalidatedLaunch`]; any refusal drops the session, the descriptors,
    /// and the retained policy together. The caller must additionally validate
    /// the current attempt identity and a fresh activation phase atomically at
    /// the install point.
    pub(crate) async fn revalidate_for_install(
        self,
        deadline: Instant,
        cancel: &BridgeCancellation,
    ) -> Result<RevalidatedLaunch, AdmissionError> {
        gate(deadline, Instant::now(), cancel.is_cancelled())?;
        let access = await_access(
            self.session.access(deadline, cancel.flag()),
            deadline,
            cancel,
        )
        .await?;
        gate(deadline, Instant::now(), cancel.is_cancelled())?;
        decide(&access, Some(&self.policy_version))?;
        drop(access);
        gate(deadline, Instant::now(), cancel.is_cancelled())?;

        self.runtime.path_for_spawn().map_err(map_storage)?;
        gate(deadline, Instant::now(), cancel.is_cancelled())?;

        let ReadyLaunch {
            session,
            runtime,
            policy_version: _,
        } = self;
        Ok(RevalidatedLaunch { session, runtime })
    }
}

/// The distinct opaque value produced only by a successful final
/// [`ReadyLaunch::revalidate_for_install`].
///
/// Private fields only: the exact authenticated session and the same
/// descriptor-pinned account runtime. There is no constructor, no raw accessor,
/// and no `Clone`; [`RevalidatedLaunch::into_gateway_session`] is the only way
/// to obtain the exact session. Keeping the runtime here preserves the
/// descriptor hold across the bridge handoff.
pub(crate) struct RevalidatedLaunch {
    session: GatewaySession,
    runtime: PreparedAccountRuntime,
}

impl fmt::Debug for RevalidatedLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RevalidatedLaunch(..)")
    }
}

impl RevalidatedLaunch {
    /// Revalidate the retained descriptors read-only for the supervisor
    /// handoff.
    ///
    /// The walk is bounded in syscall count, not wall time, and takes no timer.
    /// The supervisor takes this path and must revalidate it again at the point
    /// it uses it; there is no same-UID confinement or atomic-handoff claim.
    pub(crate) fn path_for_spawn(&self) -> Result<&Path, AdmissionError> {
        self.runtime.path_for_spawn().map_err(map_storage)
    }

    /// Consume the value and hand the exact session to the existing bridge.
    ///
    /// This is the only consumer that ends the descriptor hold. It exists only
    /// on the value produced by a successful
    /// [`ReadyLaunch::revalidate_for_install`], so a bridge handoff cannot skip
    /// the fresh access and path revalidation. Scope is limited to the parent
    /// qualification module because the product has no wider consumer.
    pub(in crate::local_qualification) fn into_gateway_session(self) -> GatewaySession {
        self.session
    }
}

/// The single access decision shared by [`ReadyLaunch::prepare`] and
/// [`ReadyLaunch::revalidate_for_install`].
///
/// `expected` is `None` for the first observation and `Some` for a
/// revalidation that must still name the exact retained version. Only `Ready`
/// is admitted; the policy version carried by the three non-`Ready` variants
/// is deliberately ignored.
fn decide(
    access: &GatewayAccess,
    expected: Option<&PolicyVersion>,
) -> Result<PolicyVersion, AdmissionError> {
    match access {
        GatewayAccess::Ready {
            text_policy_version,
        } => {
            if let Some(expected) = expected {
                if expected != text_policy_version {
                    return Err(AdmissionError::PolicyChanged);
                }
            }
            Ok(text_policy_version.clone())
        }
        GatewayAccess::PreviewNotEnabled => Err(AdmissionError::PreviewNotEnabled),
        GatewayAccess::PreviewExpired => Err(AdmissionError::PreviewExpired),
        GatewayAccess::ConsentRequired { .. } => Err(AdmissionError::ConsentRequired),
        GatewayAccess::ServicePaused { .. } => Err(AdmissionError::ServicePaused),
    }
}

/// The biased cancellation-then-deadline admission gate.
///
/// Cancellation is observed first so a launch that was both cancelled and
/// timed out reports the cancellation. `now >= deadline` is expired; there is
/// no grace interval.
fn gate(deadline: Instant, now: Instant, cancelled: bool) -> Result<(), AdmissionError> {
    if cancelled {
        return Err(AdmissionError::Cancelled);
    }
    if now >= deadline {
        return Err(AdmissionError::DeadlineExpired);
    }
    Ok(())
}

/// Run one access future under the biased cancellation and deadline race.
///
/// The pre-check refuses before the future is first polled; the biased
/// `select!` drops the future when cancellation or the deadline wins; the
/// post-check refuses a value observed at or after the boundary.
async fn await_access<F>(
    access: F,
    deadline: Instant,
    cancel: &BridgeCancellation,
) -> Result<GatewayAccess, AdmissionError>
where
    F: std::future::Future<Output = Result<GatewayAccess, GatewayClientError>>,
{
    gate(deadline, Instant::now(), cancel.is_cancelled())?;
    let observed = tokio::select! {
        biased;
        () = cancel.wait() => return Err(AdmissionError::Cancelled),
        () = tokio::time::sleep_until(deadline) => {
            return Err(AdmissionError::DeadlineExpired);
        }
        result = access => result.map_err(map_client_error)?,
    };
    gate(deadline, Instant::now(), cancel.is_cancelled())?;
    Ok(observed)
}

/// Map one frozen client failure onto a fixed admission class.
///
/// The top-level protocol outcomes keep their reviewed distinctions:
/// cancellation, deadline/timeout, local and gateway session expiry, a
/// distinct invalid session credential, a distinct unavailable service, and
/// non-timeout transport failure never collapse into one another. Every other
/// refusal, wire, response, body, or surface failure stays the one collapsed
/// protocol class.
fn map_client_error(error: GatewayClientError) -> AdmissionError {
    match error {
        GatewayClientError::Cancelled => AdmissionError::Cancelled,
        GatewayClientError::DeadlineExpired | GatewayClientError::RequestTimedOut => {
            AdmissionError::DeadlineExpired
        }
        GatewayClientError::AccessExpired
        | GatewayClientError::Refused(GatewayRefusal::SessionExpired) => {
            AdmissionError::SessionExpired
        }
        GatewayClientError::Refused(GatewayRefusal::InvalidToken) => AdmissionError::InvalidSession,
        GatewayClientError::Refused(GatewayRefusal::ServiceUnavailable) => {
            AdmissionError::ServiceUnavailable
        }
        GatewayClientError::ClockUnavailable => AdmissionError::ClockUnavailable,
        GatewayClientError::ConnectFailed | GatewayClientError::TransportFailed => {
            AdmissionError::Transport
        }
        _ => AdmissionError::Gateway,
    }
}

/// Map one fixed account-launch refusal onto the content-free admission class.
fn map_storage(_error: AccountLaunchError) -> AdmissionError {
    AdmissionError::Storage
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::Cell;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::local_qualification::gateway_response::GatewayResponseError;
    use crate::local_qualification::gateway_wire::{
        GatewayAccess, GatewayRefusal, GatewayWireError, PolicyVersion,
    };

    const VERSION: &str = "2026-11-01.preview.text.v1";
    const VERSION_LATER: &str = "2026-12-01.preview.text.v2";
    const ACCOUNT: &str = "84a0fe28-a0f3-47d8-b220-11ad5cabaf95";

    fn version(raw: &str) -> PolicyVersion {
        PolicyVersion::parse(raw).expect("canonical reviewed policy version")
    }

    fn ready(raw: &str) -> GatewayAccess {
        GatewayAccess::Ready {
            text_policy_version: version(raw),
        }
    }

    #[test]
    fn only_exact_ready_is_admitted_and_each_other_status_keeps_its_own_refusal() {
        assert_eq!(decide(&ready(VERSION), None), Ok(version(VERSION)));

        assert_eq!(
            decide(&GatewayAccess::PreviewNotEnabled, None),
            Err(AdmissionError::PreviewNotEnabled)
        );
        assert_eq!(
            decide(&GatewayAccess::PreviewExpired, None),
            Err(AdmissionError::PreviewExpired)
        );
        assert_eq!(
            decide(
                &GatewayAccess::ConsentRequired {
                    text_policy_version: version(VERSION),
                },
                None,
            ),
            Err(AdmissionError::ConsentRequired)
        );
        assert_eq!(
            decide(
                &GatewayAccess::ServicePaused {
                    text_policy_version: version(VERSION),
                },
                None,
            ),
            Err(AdmissionError::ServicePaused)
        );
    }

    #[test]
    fn ready_with_a_different_original_policy_is_refused_as_changed() {
        let original = version(VERSION);

        // The exact same `Ready` version is the only admitted revalidation.
        assert_eq!(
            decide(&ready(VERSION), Some(&original)),
            Ok(version(VERSION))
        );
        assert_eq!(
            decide(&ready(VERSION_LATER), Some(&original)),
            Err(AdmissionError::PolicyChanged)
        );

        // A matching policy never rescues a non-`Ready` status.
        assert_eq!(
            decide(
                &GatewayAccess::ConsentRequired {
                    text_policy_version: version(VERSION),
                },
                Some(&original),
            ),
            Err(AdmissionError::ConsentRequired)
        );
        assert_eq!(
            decide(
                &GatewayAccess::ServicePaused {
                    text_policy_version: version(VERSION),
                },
                Some(&original),
            ),
            Err(AdmissionError::ServicePaused)
        );
    }

    #[test]
    fn gate_is_biased_to_cancellation_then_the_deadline_with_no_grace() {
        let now = Instant::now();
        let live = now + Duration::from_secs(30);
        let late = now - Duration::from_secs(1);

        assert_eq!(gate(live, now, false), Ok(()));
        assert_eq!(gate(live, now, true), Err(AdmissionError::Cancelled));
        assert_eq!(gate(late, now, false), Err(AdmissionError::DeadlineExpired));
        // Cancellation is polled first, so it wins when both are set.
        assert_eq!(gate(late, now, true), Err(AdmissionError::Cancelled));
        // Exactly at the deadline is expired; there is no grace interval.
        assert_eq!(gate(now, now, false), Err(AdmissionError::DeadlineExpired));
    }

    #[test]
    fn authenticated_client_failures_map_to_fixed_admission_classes() {
        assert_eq!(
            map_client_error(GatewayClientError::Cancelled),
            AdmissionError::Cancelled
        );
        assert_eq!(
            map_client_error(GatewayClientError::DeadlineExpired),
            AdmissionError::DeadlineExpired
        );
        assert_eq!(
            map_client_error(GatewayClientError::RequestTimedOut),
            AdmissionError::DeadlineExpired
        );
        assert_eq!(
            map_client_error(GatewayClientError::AccessExpired),
            AdmissionError::SessionExpired
        );
        assert_eq!(
            map_client_error(GatewayClientError::ClockUnavailable),
            AdmissionError::ClockUnavailable
        );
        assert_eq!(
            map_client_error(GatewayClientError::ConnectFailed),
            AdmissionError::Transport
        );
        assert_eq!(
            map_client_error(GatewayClientError::TransportFailed),
            AdmissionError::Transport
        );
        assert_eq!(
            map_client_error(GatewayClientError::UnreadableBody),
            AdmissionError::Gateway
        );
        assert_eq!(
            map_client_error(GatewayClientError::SurfaceMismatch),
            AdmissionError::Gateway
        );
    }

    #[test]
    fn refused_and_malformed_client_outcomes_keep_distinct_fixed_classes() {
        for (error, expected) in [
            (
                GatewayClientError::Refused(GatewayRefusal::SessionExpired),
                AdmissionError::SessionExpired,
            ),
            (
                GatewayClientError::Refused(GatewayRefusal::InvalidToken),
                AdmissionError::InvalidSession,
            ),
            (
                GatewayClientError::Refused(GatewayRefusal::ServiceUnavailable),
                AdmissionError::ServiceUnavailable,
            ),
            // Every other protocol refusal stays the one collapsed class.
            (
                GatewayClientError::Refused(GatewayRefusal::InvalidRequest),
                AdmissionError::Gateway,
            ),
            (
                GatewayClientError::Refused(GatewayRefusal::PreviewNotEnabled),
                AdmissionError::Gateway,
            ),
            // Malformed framing and bodies are protocol failures, not
            // transport, cancellation, or deadline outcomes.
            (
                GatewayClientError::Wire(GatewayWireError::MalformedJson),
                AdmissionError::Gateway,
            ),
            (
                GatewayClientError::Response(GatewayResponseError::MalformedLength),
                AdmissionError::Gateway,
            ),
            (GatewayClientError::UnreadableBody, AdmissionError::Gateway),
        ] {
            assert_eq!(map_client_error(error), expected, "{error:?}");
        }
    }

    #[test]
    fn refusals_are_one_fixed_code_without_versions_accounts_or_labels() {
        let errors = [
            AdmissionError::Cancelled,
            AdmissionError::DeadlineExpired,
            AdmissionError::Transport,
            AdmissionError::SessionExpired,
            AdmissionError::InvalidSession,
            AdmissionError::ServiceUnavailable,
            AdmissionError::ClockUnavailable,
            AdmissionError::PreviewNotEnabled,
            AdmissionError::PreviewExpired,
            AdmissionError::ConsentRequired,
            AdmissionError::ServicePaused,
            AdmissionError::PolicyChanged,
            AdmissionError::Storage,
            AdmissionError::Gateway,
        ];
        for error in errors {
            let code = error.code();
            assert!(code.starts_with("admission_"), "{code}");
            assert!(
                code.bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_'),
                "{code}"
            );
            assert_eq!(format!("{error}"), code);
            assert_eq!(format!("{error:?}"), format!("AdmissionError({code})"));
            assert!(!code.contains("ready"), "{code}");
        }

        // A status-carried version is never rendered with its refusal.
        let consent = decide(
            &GatewayAccess::ConsentRequired {
                text_policy_version: version(VERSION),
            },
            None,
        )
        .expect_err("consent is refused");
        let rendered = format!("{consent} {consent:?}");
        assert!(!rendered.contains(VERSION));
        assert!(!rendered.contains(VERSION_LATER));
        assert!(!rendered.contains(ACCOUNT));
    }

    #[tokio::test]
    async fn cancellation_before_start_refuses_without_polling_the_access_future() {
        let cancel = BridgeCancellation::new();
        cancel.request_cancel();
        let polled = Cell::new(false);
        let access = async {
            polled.set(true);
            Ok(GatewayAccess::PreviewNotEnabled)
        };

        assert_eq!(
            await_access(access, Instant::now() + Duration::from_secs(30), &cancel).await,
            Err(AdmissionError::Cancelled)
        );
        assert!(!polled.get(), "the access future must not be polled");
    }

    #[tokio::test]
    async fn elapsed_deadline_refuses_without_polling_the_access_future() {
        let cancel = BridgeCancellation::new();
        let polled = Cell::new(false);
        let access = async {
            polled.set(true);
            Ok(GatewayAccess::PreviewNotEnabled)
        };

        assert_eq!(
            await_access(access, Instant::now() - Duration::from_secs(1), &cancel).await,
            Err(AdmissionError::DeadlineExpired)
        );
        assert!(!polled.get(), "the access future must not be polled");
    }

    #[tokio::test]
    async fn an_admitted_access_inside_the_window_is_returned_exactly() {
        let cancel = BridgeCancellation::new();
        let outcome = await_access(
            async { Ok(ready(VERSION)) },
            Instant::now() + Duration::from_secs(30),
            &cancel,
        )
        .await;

        assert_eq!(outcome, Ok(ready(VERSION)));
    }

    #[tokio::test]
    async fn a_client_failure_inside_the_window_keeps_its_fixed_class() {
        let cancel = BridgeCancellation::new();
        let outcome = await_access(
            async { Err(GatewayClientError::AccessExpired) },
            Instant::now() + Duration::from_secs(30),
            &cancel,
        )
        .await;

        assert_eq!(outcome, Err(AdmissionError::SessionExpired));
    }

    #[tokio::test]
    async fn a_deadline_expiring_in_flight_drops_the_pending_future() {
        let cancel = BridgeCancellation::new();
        let access = std::future::pending::<Result<GatewayAccess, GatewayClientError>>();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            await_access(access, Instant::now() + Duration::from_millis(20), &cancel),
        )
        .await;

        assert_eq!(outcome, Ok(Err(AdmissionError::DeadlineExpired)));
    }

    #[tokio::test]
    async fn a_cancellation_in_flight_ends_the_wait_and_drops_the_pending_future() {
        let cancel = Arc::new(BridgeCancellation::new());
        let trigger = Arc::clone(&cancel);
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            trigger.request_cancel();
        });

        let access = std::future::pending::<Result<GatewayAccess, GatewayClientError>>();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            await_access(access, Instant::now() + Duration::from_secs(30), &cancel),
        )
        .await;
        canceller.await.expect("cancellation task");

        assert_eq!(outcome, Ok(Err(AdmissionError::Cancelled)));
    }
}
