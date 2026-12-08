//! App-agnostic, bounded first-run setup flow core.
//!
//! This module owns the decision table for a remembered Linux Local launch.
//! It is deliberately free of Tauri, IPC, environment reads, provider
//! knowledge, storage paths, and threading: the caller serializes actions,
//! authorizes them by originating channel and current status, runs [`SetupFlow`]
//! off the UI thread, and owns the real guarded start (a `LocalSession` that
//! fails closed with [`SetupStatus::ModelAccessUnavailable`] unless a provider
//! contract exists).
//!
//! ## Ordering invariants
//!
//! 1. The package is verified first, on **every** action, before the setup
//!    store is opened. A failed verification returns
//!    [`SetupStatus::RuntimeInvalid`]; there is no fallback, and no state is
//!    read or created.
//! 2. A launch is only attempted after the setup state accepts it. Missing,
//!    corrupt, unreadable, or pin-mismatched state refuses Local before the
//!    runtime starts and is never reset or repaired here.
//! 3. The first marker write happens only after a guarded start succeeds. If
//!    that write fails, the owned session `T` is dropped inside this function
//!    and [`SetupStatus::SaveFailed`] is returned, so no bridge is activated
//!    and the live runtime closes and reaps its child through its own `Drop`.
//! 4. [`SetupFlow::run_guarded`] splits "prepare" from "arm": the prepare
//!    closure produces a still-unarmed guarded launch, the marker is written,
//!    and only then is the arm closure run. A rejected precondition before the
//!    write, a failed write, or a stale/aborting arm all drop the prepared
//!    value without ever arming it. [`SetupFlow::run`] remains the ordinary
//!    single-closure form and keeps its exact previous semantics.
//!
//! ## Remembered pin, not a path
//!
//! The store remembers only the verified manifest SHA-256. Each launch runs
//! `verify` again and passes that freshly verified interpreter path to `start`;
//! a matching marker is never rewritten.
//!
//! ## Status vocabulary
//!
//! [`SetupStatus`] carries exactly the eight statuses the setup UI renders
//! (`choose`, `starting`, `runtime_invalid`, `state_invalid`, `setup_busy`,
//! `model_access_unavailable`, `start_failed`, `save_failed`). `start` failures
//! are returned unchanged, so `model_access_unavailable` and `start_failed`
//! originate in the guarded start and are never invented here.

#![cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    any(test, feature = "bundled-runtime")
))]

use std::path::PathBuf;

use serde::Serialize;

use crate::setup_state::{SetupStateError, SetupStore};

/// The bounded status shown by the setup/recovery surface.
///
/// `Starting` is a UI transition emitted by the caller before work is
/// dispatched; the synchronous core itself never returns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SetupStatus {
    Choose,
    Starting,
    RuntimeInvalid,
    StateInvalid,
    SetupBusy,
    ModelAccessUnavailable,
    StartFailed,
    SaveFailed,
}

/// The commands the setup surface may request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupAction {
    /// Read the current decision; resume a saved matching Local launch.
    Inspect,
    /// First-run Local selection: remember the intent, then guarded start.
    ChooseLocal,
    /// Re-run a pending Local intent, or resume a saved matching marker.
    Retry,
    /// One-launch Hosted selection; never mutates or requires Local state.
    UseHosted,
}

/// What the caller should do next.
///
/// `Local(T)` hands back the successfully started, still-owned guarded
/// session; `Hosted` means the caller may construct the hosted backend after
/// re-checking package validity; `Status` is terminal for this action and must
/// be rendered without side effects.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SetupOutcome<T> {
    Status(SetupStatus),
    Local(T),
    Hosted,
}

/// The decision table's result before any guarded work runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    /// Terminal status; the store was consulted only as the branch requires.
    Status(SetupStatus),
    /// Explicit Hosted selection.
    Hosted,
    /// Run the guarded launch. `remember` says whether the first marker write
    /// must happen between the prepare and arm closures.
    Start { remember: bool },
}

/// Owns the setup store across invocations and the in-memory Local intent.
///
/// `SetupStore` holds the single-writer launch lock for the desktop lifetime,
/// so constructing one flow and reusing it for later actions is required:
/// dropping and reopening would momentarily release the lock and let a second
/// process race the decision.
pub(crate) struct SetupFlow {
    config_dir: PathBuf,
    manifest_sha256: String,
    store: Option<SetupStore>,
    /// Set by `ChooseLocal`, retained across a failed start or save so `Retry`
    /// can re-run the same Local intent without a second explicit choice.
    local_intent: bool,
}

impl SetupFlow {
    /// Build the flow for the application config leaf and the verified
    /// manifest pin. Neither the store nor its directory is touched here.
    pub(crate) fn new(config_dir: PathBuf, manifest_sha256: &str) -> Self {
        Self {
            config_dir,
            manifest_sha256: manifest_sha256.to_string(),
            store: None,
            local_intent: false,
        }
    }

    /// Decide and, when permitted, run one setup action.
    ///
    /// `verify` proves the packaged runtime and yields the freshly verified
    /// interpreter path. `start` performs the guarded Local launch and returns
    /// either the owned session or a bounded status.
    pub(crate) fn run<T>(
        &mut self,
        action: SetupAction,
        verify: impl FnOnce() -> Result<PathBuf, ()>,
        start: impl FnOnce(PathBuf) -> Result<T, SetupStatus>,
    ) -> SetupOutcome<T> {
        self.run_guarded(action, verify, start, |_| Ok(()), |local| Ok(local))
    }

    /// Decide and run one setup action whose guarded launch has a distinct
    /// pre-arm and arm phase.
    ///
    /// `prepare` must return a still-unarmed value (it may already own a live
    /// child and listener, but it must not be serving). If the decision
    /// requires the first marker write, `before_save` is called after
    /// `prepare` and before that write; an error from it drops the prepared
    /// value and writes nothing. The marker write itself happens next, and
    /// only a successful save reaches `arm`. `arm` consumes the prepared value
    /// and returns the armed value, or a bounded failure (it must drop the
    /// prepared value on failure). The prepared value is dropped here on every
    /// path that does not reach the write or does not reach `arm`.
    #[cfg_attr(
        not(all(
            feature = "local-qualification",
            target_os = "linux",
            target_arch = "x86_64"
        )),
        allow(dead_code)
    )]
    pub(crate) fn run_guarded<T, A>(
        &mut self,
        action: SetupAction,
        verify: impl FnOnce() -> Result<PathBuf, ()>,
        prepare: impl FnOnce(PathBuf) -> Result<T, SetupStatus>,
        before_save: impl FnOnce(&T) -> Result<(), SetupStatus>,
        arm: impl FnOnce(T) -> Result<A, SetupStatus>,
    ) -> SetupOutcome<A> {
        // Verification is unconditional and first: no action may inspect,
        // create, or repair setup state for a package that does not verify.
        let runtime = match verify() {
            Ok(runtime) => runtime,
            Err(()) => return SetupOutcome::Status(SetupStatus::RuntimeInvalid),
        };

        match self.plan(action) {
            Decision::Status(status) => SetupOutcome::Status(status),
            Decision::Hosted => SetupOutcome::Hosted,
            Decision::Start { remember } => {
                let prepared = match prepare(runtime) {
                    Ok(prepared) => prepared,
                    Err(status) => return SetupOutcome::Status(status),
                };
                if remember {
                    // The caller's authorization gate runs after the guarded
                    // start and before any filesystem write. A refusal drops
                    // the prepared value unarmed and leaves the marker absent.
                    if let Err(status) = before_save(&prepared) {
                        return SetupOutcome::Status(status);
                    }
                    match self.store().remember_local(&self.manifest_sha256) {
                        Ok(()) => {
                            self.local_intent = false;
                        }
                        Err(_) => {
                            // The prepared value is dropped here, while still
                            // inside the setup transition, so the owned child
                            // closes and reaps before any bridge exists.
                            return SetupOutcome::Status(SetupStatus::SaveFailed);
                        }
                    }
                }
                match arm(prepared) {
                    Ok(armed) => SetupOutcome::Local(armed),
                    Err(status) => SetupOutcome::Status(status),
                }
            }
        }
    }

    /// Open and retain the store on first use. A failure leaves `store` unset
    /// so a later action after the lock is released can try again.
    fn ensure_store(&mut self) -> Result<(), SetupStateError> {
        if self.store.is_none() {
            self.store = Some(SetupStore::open(&self.config_dir)?);
        }
        Ok(())
    }

    fn store(&self) -> &SetupStore {
        self.store.as_ref().expect("setup store is open")
    }

    /// Pure decision table. It opens/reads the store only where the branch
    /// requires it and never starts or arms anything.
    fn plan(&mut self, action: SetupAction) -> Decision {
        match action {
            SetupAction::Inspect => {
                if let Err(error) = self.ensure_store() {
                    return Decision::Status(open_error_status(error));
                }
                let saved = match self.store().load() {
                    Ok(saved) => saved,
                    Err(_) => return Decision::Status(SetupStatus::StateInvalid),
                };
                match saved {
                    // No remembered mode: the surface offers the first-run
                    // choice.
                    None => Decision::Status(SetupStatus::Choose),
                    Some(saved) => {
                        if saved.manifest_sha256 != self.manifest_sha256 {
                            // The package no longer matches the remembered
                            // pin. This is a compatibility error, not a
                            // reset: start is refused.
                            return Decision::Status(SetupStatus::StateInvalid);
                        }
                        // Saved and matching: reverify already happened, start
                        // from the freshly verified path, and never rewrite
                        // the marker.
                        Decision::Start { remember: false }
                    }
                }
            }
            SetupAction::ChooseLocal => {
                if let Err(error) = self.ensure_store() {
                    return Decision::Status(open_error_status(error));
                }
                let saved = match self.store().load() {
                    Ok(saved) => saved,
                    Err(_) => return Decision::Status(SetupStatus::StateInvalid),
                };
                match saved {
                    Some(saved) => {
                        if saved.manifest_sha256 != self.manifest_sha256 {
                            // Corrupt or incompatible remembered state is
                            // never reset implicitly by a Local choice.
                            return Decision::Status(SetupStatus::StateInvalid);
                        }
                        // Already remembered for this exact package; the
                        // marker needs no write, but the intent is still
                        // tracked for a later Retry.
                        self.local_intent = true;
                        Decision::Start { remember: false }
                    }
                    None => {
                        // First Local choice: the intent persists until a
                        // guarded start and the first successful marker write.
                        self.local_intent = true;
                        Decision::Start { remember: true }
                    }
                }
            }
            SetupAction::Retry => {
                if let Err(error) = self.ensure_store() {
                    return Decision::Status(open_error_status(error));
                }
                let saved = match self.store().load() {
                    Ok(saved) => saved,
                    Err(_) => return Decision::Status(SetupStatus::StateInvalid),
                };
                match saved {
                    Some(saved) => {
                        if saved.manifest_sha256 != self.manifest_sha256 {
                            return Decision::Status(SetupStatus::StateInvalid);
                        }
                        Decision::Start { remember: false }
                    }
                    None if self.local_intent => {
                        // The user already asked for Local; rerun that intent
                        // and only now persist it, after the guarded start
                        // succeeds.
                        Decision::Start { remember: true }
                    }
                    // Nothing failed to retry and nothing was chosen: first-run
                    // choice.
                    None => Decision::Status(SetupStatus::Choose),
                }
            }
            SetupAction::UseHosted => {
                // Even an explicitly requested Hosted launch must observe a
                // busy launch lock: another owner is mid-decision and must not
                // be raced.
                match self.ensure_store() {
                    Ok(()) => Decision::Hosted,
                    Err(SetupStateError::Busy) => Decision::Status(SetupStatus::SetupBusy),
                    // Hosted never reads, writes, or repairs the Local marker,
                    // so a non-busy store-open failure (e.g. an existing config
                    // directory with non-private mode) cannot corrupt or
                    // consume Local state. Blocking Hosted here would strand
                    // the user for no safety gain.
                    Err(_) => Decision::Hosted,
                }
            }
        }
    }
}

/// Map store-open failures onto the bounded status vocabulary. Anything that is
/// not the launch lock means the remembered state cannot be trusted or read.
fn open_error_status(error: SetupStateError) -> SetupStatus {
    match error {
        SetupStateError::Busy => SetupStatus::SetupBusy,
        _ => SetupStatus::StateInvalid,
    }
}

#[cfg(test)]
mod tests;
