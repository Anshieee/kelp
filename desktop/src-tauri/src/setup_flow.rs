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
        // Verification is unconditional and first: no action may inspect,
        // create, or repair setup state for a package that does not verify.
        let runtime = match verify() {
            Ok(runtime) => runtime,
            Err(()) => return SetupOutcome::Status(SetupStatus::RuntimeInvalid),
        };

        match action {
            SetupAction::Inspect => self.inspect(runtime, start),
            SetupAction::ChooseLocal => self.choose_local(runtime, start),
            SetupAction::Retry => self.retry(runtime, start),
            SetupAction::UseHosted => self.use_hosted(),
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

    fn inspect<T>(
        &mut self,
        runtime: PathBuf,
        start: impl FnOnce(PathBuf) -> Result<T, SetupStatus>,
    ) -> SetupOutcome<T> {
        if let Err(error) = self.ensure_store() {
            return SetupOutcome::Status(open_error_status(error));
        }
        let saved = match self.store().load() {
            Ok(saved) => saved,
            Err(_) => return SetupOutcome::Status(SetupStatus::StateInvalid),
        };

        match saved {
            // No remembered mode: the surface offers the first-run choice.
            None => SetupOutcome::Status(SetupStatus::Choose),
            Some(saved) => {
                if saved.manifest_sha256 != self.manifest_sha256 {
                    // The package no longer matches the remembered pin. This
                    // is a compatibility error, not a reset: start is refused.
                    return SetupOutcome::Status(SetupStatus::StateInvalid);
                }
                // Saved and matching: reverify already happened, start from the
                // freshly verified path, and never rewrite the marker.
                run_start(runtime, start)
            }
        }
    }

    fn choose_local<T>(
        &mut self,
        runtime: PathBuf,
        start: impl FnOnce(PathBuf) -> Result<T, SetupStatus>,
    ) -> SetupOutcome<T> {
        if let Err(error) = self.ensure_store() {
            return SetupOutcome::Status(open_error_status(error));
        }
        let saved = match self.store().load() {
            Ok(saved) => saved,
            Err(_) => return SetupOutcome::Status(SetupStatus::StateInvalid),
        };

        match saved {
            Some(saved) => {
                if saved.manifest_sha256 != self.manifest_sha256 {
                    // Corrupt or incompatible remembered state is never reset
                    // implicitly by a Local choice.
                    return SetupOutcome::Status(SetupStatus::StateInvalid);
                }
                // Already remembered for this exact package; the marker needs
                // no write, but the intent is still tracked for a later Retry.
                self.local_intent = true;
                run_start(runtime, start)
            }
            None => {
                // First Local choice: the intent persists until a guarded
                // start and the first successful marker write.
                self.local_intent = true;
                self.start_and_remember(runtime, start)
            }
        }
    }

    fn retry<T>(
        &mut self,
        runtime: PathBuf,
        start: impl FnOnce(PathBuf) -> Result<T, SetupStatus>,
    ) -> SetupOutcome<T> {
        if let Err(error) = self.ensure_store() {
            return SetupOutcome::Status(open_error_status(error));
        }
        let saved = match self.store().load() {
            Ok(saved) => saved,
            Err(_) => return SetupOutcome::Status(SetupStatus::StateInvalid),
        };

        match saved {
            Some(saved) => {
                if saved.manifest_sha256 != self.manifest_sha256 {
                    return SetupOutcome::Status(SetupStatus::StateInvalid);
                }
                run_start(runtime, start)
            }
            None if self.local_intent => {
                // The user already asked for Local; rerun that intent and only
                // now persist it, after the guarded start succeeds.
                self.start_and_remember(runtime, start)
            }
            // Nothing failed to retry and nothing was chosen: first-run choice.
            None => SetupOutcome::Status(SetupStatus::Choose),
        }
    }

    fn use_hosted<T>(&mut self) -> SetupOutcome<T> {
        // Even an explicitly requested Hosted launch must observe a busy
        // launch lock: another owner is mid-decision and must not be raced.
        match self.ensure_store() {
            Ok(()) => SetupOutcome::Hosted,
            Err(SetupStateError::Busy) => SetupOutcome::Status(SetupStatus::SetupBusy),
            // Hosted never reads, writes, or repairs the Local marker, so a
            // non-busy store-open failure (e.g. an existing config directory
            // with non-private mode) cannot corrupt or consume Local state.
            // Blocking Hosted here would strand the user for no safety gain.
            Err(_) => SetupOutcome::Hosted,
        }
    }

    /// Guarded start followed by the first marker write.
    ///
    /// On success the owned session is returned. On a save failure the session
    /// is dropped here, while still inside the setup transition, so its
    /// `Drop` can close and reap the child before any bridge is activated.
    fn start_and_remember<T>(
        &mut self,
        runtime: PathBuf,
        start: impl FnOnce(PathBuf) -> Result<T, SetupStatus>,
    ) -> SetupOutcome<T> {
        let local = match start(runtime) {
            Ok(local) => local,
            Err(status) => return SetupOutcome::Status(status),
        };

        let remembered = self.store().remember_local(&self.manifest_sha256);
        match remembered {
            Ok(()) => {
                self.local_intent = false;
                SetupOutcome::Local(local)
            }
            Err(_) => {
                drop(local);
                SetupOutcome::Status(SetupStatus::SaveFailed)
            }
        }
    }
}

fn run_start<T>(
    runtime: PathBuf,
    start: impl FnOnce(PathBuf) -> Result<T, SetupStatus>,
) -> SetupOutcome<T> {
    match start(runtime) {
        Ok(local) => SetupOutcome::Local(local),
        Err(status) => SetupOutcome::Status(status),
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
