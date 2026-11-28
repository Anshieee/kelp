//! Focused tests for the bundled setup/recovery shell without a live display.
//!
//! They cover the substantive invariants that do not need a webview: exact
//! invoke routing and denial, the cheap status/lease state machine, the quit
//! completion order, bounded start error mapping, the production "no provider
//! access" refusal, the structural no-environment-authority constraint, and
//! the ignored exact-fixture test for the verified admission join through
//! `SetupDesktop::decide`. The runtime lifecycle acceptance lives in
//! `local_runtime/tests.rs` and also requires the extracted package.

use super::*;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::setup_flow::{SetupAction, SetupFlow, SetupOutcome, SetupStatus};
use crate::setup_state::SetupStore;

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kelp setup desktop {label} {}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        ));
        fs::create_dir_all(&path).expect("create temp root");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("temp mode");
        Self(path)
    }
}

impl TempDir {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn setup_commands_are_dispatched_only_to_the_setup_window() {
    for command in [
        "setup_status",
        "setup_choose_local",
        "setup_retry",
        "setup_use_hosted",
        "setup_quit",
    ] {
        assert_eq!(route_command(command, SETUP_LABEL), Route::Setup);
        for origin in ["main", "pet", "overlay"] {
            assert_eq!(
                route_command(command, origin),
                Route::Deny,
                "{command} must be refused from {origin}"
            );
        }
    }
}

#[test]
fn desktop_commands_are_refused_from_the_setup_window() {
    for command in [
        "toggle_overlay",
        "resize_overlay",
        "open_main",
        "debug_computer_card",
        "bridge_server_url",
        "bridge_backend",
        "bridge_sign_in",
        "bridge_sign_out",
        "bridge_api",
        "bridge_open_stream",
        "bridge_close_stream",
    ] {
        assert_eq!(route_command(command, SETUP_LABEL), Route::Deny);
        for origin in ["main", "pet", "overlay"] {
            assert_eq!(route_command(command, origin), Route::App);
        }
    }
}

#[test]
fn unknown_commands_are_denied_in_setup_and_fall_through_otherwise() {
    assert_eq!(route_command("not_a_command", SETUP_LABEL), Route::Deny);
    assert_eq!(route_command("not_a_command", "main"), Route::App);
    // A setup-prefixed name is never treated as an app command elsewhere.
    assert_eq!(route_command("setup_bogus", "main"), Route::Deny);
}

#[test]
fn the_eight_statuses_round_trip_and_serialize_exactly() {
    let expected = [
        (SetupStatus::Choose, "choose"),
        (SetupStatus::Starting, "starting"),
        (SetupStatus::RuntimeInvalid, "runtime_invalid"),
        (SetupStatus::StateInvalid, "state_invalid"),
        (SetupStatus::SetupBusy, "setup_busy"),
        (
            SetupStatus::ModelAccessUnavailable,
            "model_access_unavailable",
        ),
        (SetupStatus::StartFailed, "start_failed"),
        (SetupStatus::SaveFailed, "save_failed"),
    ];
    assert_eq!(expected.len(), STATUS_CODES.len());
    for (status, wire) in expected {
        assert_eq!(status_from_code(status_code(status)), status);
        assert_eq!(
            serde_json::to_value(status).expect("serialize status"),
            json!(wire)
        );
    }
}

#[test]
fn unknown_status_codes_fail_closed_to_state_invalid() {
    assert_eq!(status_from_code(200), SetupStatus::StateInvalid);
}

#[test]
fn action_lease_is_exclusive_and_releases_on_drop() {
    let gate = ActionGate::default();
    let first = gate.try_acquire().expect("first lease");
    assert!(gate.try_acquire().is_none(), "second lease must be refused");
    drop(first);
    assert!(gate.try_acquire().is_some(), "lease must release on drop");
}

#[test]
fn status_reads_stay_available_while_an_action_holds_the_flow() {
    let state = empty_state(false);
    let _flow = state.flow.lock().expect("flow");
    let _held_action = state.gate.try_acquire().expect("action lease");
    // The UI can still read and reflect the busy state without waiting on the
    // flow mutex or the action lease.
    state.set_status(SetupStatus::SetupBusy);
    assert_eq!(state.status(), SetupStatus::SetupBusy);
}

#[derive(Debug)]
struct DropProbe(Arc<AtomicUsize>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn empty_state(verified_initial: bool) -> SetupDesktop {
    SetupDesktop::new(Box::new(|| None), Vec::new(), verified_initial)
}

#[test]
fn initial_verification_failure_wins_over_unresolvable_paths() {
    let state = empty_state(false);
    state.apply_paths(None, None);
    assert_eq!(
        state.status(),
        SetupStatus::RuntimeInvalid,
        "a bad package stays runtime_invalid even when config/data are unavailable"
    );

    let state = empty_state(true);
    state.apply_paths(None, None);
    assert_eq!(
        state.status(),
        SetupStatus::StateInvalid,
        "a good package with unresolved paths is a state error"
    );
}

#[test]
fn verification_precedes_config_state_errors_on_every_action() {
    let dir = TempDir::new("verify-before-state");
    let root = dir.path().to_path_buf();
    let state = SetupDesktop::new(Box::new(move || Some(root.clone())), Vec::new(), true);
    // An existing but non-runtime root: verification fails even though the
    // config and data paths are also unresolved.
    state.apply_paths(None, None);
    assert_eq!(state.status(), SetupStatus::StateInvalid);
    match state.decide(SetupAction::Inspect) {
        SetupOutcome::Status(SetupStatus::RuntimeInvalid) => {}
        other => panic!(
            "invalid package must win over state errors: {}",
            match other {
                SetupOutcome::Status(status) => format!("{status:?}"),
                SetupOutcome::Local(_) => "local session".to_string(),
                SetupOutcome::Hosted => "hosted".to_string(),
            }
        ),
    }
}

#[test]
fn missing_data_does_not_mask_a_package_failure_with_an_open_flow() {
    let dir = TempDir::new("verify-before-data");
    let config = dir.path().join("config");
    let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
    state.apply_paths(Some(config), None);
    assert_eq!(state.status(), SetupStatus::StateInvalid);
    match state.decide(SetupAction::Inspect) {
        SetupOutcome::Status(SetupStatus::RuntimeInvalid) => {}
        other => panic!(
            "package verification must precede the missing data error: {}",
            match other {
                SetupOutcome::Status(status) => format!("{status:?}"),
                SetupOutcome::Local(_) => "local session".to_string(),
                SetupOutcome::Hosted => "hosted".to_string(),
            }
        ),
    }
}

#[test]
fn resource_resolution_is_recomputed_for_every_action() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let state = SetupDesktop::new(
        Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            None
        }),
        Vec::new(),
        false,
    );
    state.apply_paths(None, None);

    assert!(matches!(
        state.decide(SetupAction::Inspect),
        SetupOutcome::Status(SetupStatus::RuntimeInvalid)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        state.decide(SetupAction::Retry),
        SetupOutcome::Status(SetupStatus::RuntimeInvalid)
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the resource directory must be resolved again for each action"
    );
}

#[test]
fn poisoned_flow_mutex_fails_closed_without_unwrapping() {
    let state = Arc::new(empty_state(true));
    let poisoned = Arc::clone(&state);
    let result = std::thread::spawn(move || {
        let _guard = poisoned.flow.lock().expect("flow guard");
        panic!("poison the flow mutex");
    })
    .join();
    assert!(result.is_err());
    assert!(state.flow.is_poisoned());
    assert!(
        lock_flow(&state.flow).is_none(),
        "a poisoned flow must be treated as unavailable, not unwrapped"
    );
}

#[test]
fn a_losing_action_keeps_the_global_starting_status() {
    let state = empty_state(true);
    state.set_status(SetupStatus::Starting);
    let _first = state.gate.try_acquire().expect("first lease");
    match begin_action(&state) {
        ActionStart::Current => {}
        ActionStart::Started(_) => panic!("a second in-process action must lose"),
    }
    assert_eq!(
        state.status(),
        SetupStatus::Starting,
        "lease contention is not the on-disk SetupBusy status"
    );
}

#[test]
fn activation_and_quit_gate_new_actions() {
    let state = empty_state(true);
    assert!(state.action_permitted());
    assert!(state.try_begin_activation());
    assert!(!state.action_permitted());
    assert!(!state.try_begin_activation(), "no second activation");
    assert!(state.try_mark_active());
    assert!(!state.action_permitted());
    assert!(!state.try_begin_activation(), "active is one-way");
    assert!(state.commit_quit(), "an active app can still be quit");
    assert_eq!(state.lifecycle(), Lifecycle::Quit);
}

#[test]
fn quit_winning_before_commit_drops_the_pending_session_and_blocks_activation() {
    let state = empty_state(true);
    assert!(state.commit_quit());
    let drops = Arc::new(AtomicUsize::new(0));
    let pending = DropProbe(Arc::clone(&drops));
    assert!(begin_activation(&state, pending).is_none());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(!state.try_mark_active());
    assert_eq!(state.lifecycle(), Lifecycle::Quit);
}

#[test]
fn activation_commit_then_quit_never_marks_active_or_activates_twice() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());
    assert!(state.commit_quit());
    assert!(
        !state.try_mark_active(),
        "Quit that lands after the commit must not be overwritten by Active"
    );
    assert!(!state.try_begin_activation());
    assert_eq!(state.lifecycle(), Lifecycle::Quit);
}

#[test]
fn quit_completion_drops_the_owned_session_before_exit() {
    let drops = Arc::new(AtomicUsize::new(0));
    match completion(SetupOutcome::Local(DropProbe(Arc::clone(&drops))), true) {
        Completion::Exit => {}
        other => panic!("quit must win over activation, got {other:?}"),
    }
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    let drops = Arc::new(AtomicUsize::new(0));
    match completion(SetupOutcome::Local(DropProbe(Arc::clone(&drops))), false) {
        Completion::ActivateLocal(probe) => drop(probe),
        other => panic!("expected activation, got {other:?}"),
    }
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn completion_preserves_bounded_statuses() {
    match completion::<()>(SetupOutcome::Status(SetupStatus::SaveFailed), false) {
        Completion::Status(SetupStatus::SaveFailed) => {}
        other => panic!("unexpected completion {other:?}"),
    }
    match completion::<()>(SetupOutcome::Hosted, false) {
        Completion::ActivateHosted => {}
        other => panic!("unexpected completion {other:?}"),
    }
}

#[test]
fn start_errors_map_to_exactly_two_bounded_statuses() {
    assert_eq!(
        start_error_status(RuntimeError::ModelAccessUnavailable),
        SetupStatus::ModelAccessUnavailable
    );
    for error in [
        RuntimeError::UnknownBackend,
        RuntimeError::LocalUnsupported,
        RuntimeError::MissingPython,
        RuntimeError::InvalidPython,
        RuntimeError::MissingStateDir,
        RuntimeError::InvalidStateDir,
        RuntimeError::MissingProviderBaseUrl,
        RuntimeError::InvalidProviderBaseUrl,
        RuntimeError::InvalidPrimaryModel,
        RuntimeError::SidecarStart,
        RuntimeError::Transport,
        RuntimeError::GuardProbe,
    ] {
        assert_eq!(start_error_status(error), SetupStatus::StartFailed);
    }
}

#[test]
fn production_bundled_start_has_no_provider_access_and_spawns_nothing() {
    let dir = TempDir::new("unavailable");
    let interpreter = dir.path().join("bin/python3.12");
    let error = match start_local_session(interpreter, dir.path()) {
        Ok(_) => panic!("production bundled start must fail closed"),
        Err(status) => status,
    };
    assert_eq!(error, SetupStatus::ModelAccessUnavailable);
    assert!(
        !dir.path().join("local-runtime-v1").exists(),
        "no supervisor state root may be created"
    );
}

#[test]
fn production_admission_refuses_before_validating_the_local_data_root() {
    let dir = TempDir::new("admission before local data");
    let result = start_local_session(
        dir.path().join("bin/python3.12"),
        Path::new("relative-local-data-root"),
    );
    assert_eq!(result.err(), Some(SetupStatus::ModelAccessUnavailable));
}

/// Exact-fixture acceptance for the verified admission join: the real
/// `SetupDesktop::decide` path, the compiled manifest pin, the real
/// `SetupFlow`, and the production `start_local_session`/`admit_and_launch`
/// denial. The only input is a previously extracted read-only resource root
/// named by `KELP_TEST_BUNDLED_RUNTIME_DIR`; there is no injected verifier,
/// synthetic provider, sidecar spawn, or GUI/window.
///
/// Ignored by default because the stage is external. The exact invocation fails
/// closed when the variable is absent, relative, or does not match the
/// compiled pin; it never silently skips.
#[test]
#[ignore = "requires KELP_TEST_BUNDLED_RUNTIME_DIR=<read-only extracted resource root>"]
fn verified_desktop_local_action_uses_production_admission() {
    fn expect_status(outcome: SetupOutcome<LocalSession>, context: &str) -> SetupStatus {
        match outcome {
            SetupOutcome::Status(status) => status,
            SetupOutcome::Local(_) => panic!("{context} unexpectedly started a Local session"),
            SetupOutcome::Hosted => panic!("{context} unexpectedly returned Hosted"),
        }
    }

    let root = std::env::var_os("KELP_TEST_BUNDLED_RUNTIME_DIR").unwrap_or_else(|| {
        panic!(
            "KELP_TEST_BUNDLED_RUNTIME_DIR must name the extracted resource root; \
             this ignored test fails closed instead of skipping"
        )
    });
    let root = PathBuf::from(root);
    assert!(root.is_absolute(), "runtime fixture root must be absolute");

    // The compiled pin, never a test-supplied digest, must verify the stage.
    let interpreter = crate::bundled_runtime::verify_resource_dir(&root, BUNDLED_MANIFEST_PIN)
        .expect("the exact bundled runtime fixture must verify against the compiled pin");
    assert_eq!(
        interpreter,
        root.join("brain/linux-x86_64/bin/python3.12"),
        "verification must return the packaged interpreter"
    );

    // The staged tree is mounted read-only. Opening the existing manifest for
    // writing proves that without creating or modifying anything.
    let manifest = root.join("brain/linux-x86_64/runtime-manifest.json");
    let error = fs::OpenOptions::new()
        .write(true)
        .open(&manifest)
        .expect_err("the staged runtime fixture must be mounted read-only");
    assert_eq!(
        error.raw_os_error(),
        Some(libc::EROFS),
        "the fixture must be on a read-only filesystem: {error}"
    );

    let dir = TempDir::new("verified admission");
    let config = dir.path().join("config");
    let data = dir.path().join("data");
    // Mirror the production startup probe: initial verification happens once
    // through the same helper, and every action must resolve and reverify
    // the current resource root.
    let verified_initial = verify_runtime_root(Some(&root)).is_ok();
    assert!(
        verified_initial,
        "the fixture must pass the production startup probe"
    );
    let selected_root = Arc::new(Mutex::new(root.clone()));
    let resolver_root = Arc::clone(&selected_root);
    let state = SetupDesktop::new(
        Box::new(move || Some(resolver_root.lock().expect("resolver lock").clone())),
        Vec::new(),
        verified_initial,
    );
    state.apply_paths(Some(config.clone()), Some(data.clone()));
    assert_eq!(state.status(), SetupStatus::Starting);

    let assert_no_marker_or_data = |context: &str| {
        let mut entries: Vec<_> = fs::read_dir(&config)
            .expect("config directory")
            .map(|entry| entry.expect("config entry").file_name())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("local-setup.lock")],
            "{context}: only the launch lock may exist, with no marker or temp file"
        );
        match fs::symlink_metadata(&data) {
            Err(error) => assert_eq!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "{context}: local data root must stay absent: {error}"
            ),
            Ok(_) => panic!("{context}: local data root must not be created"),
        }
    };

    // Fresh first run: verification succeeds, the store opens empty, and the
    // surface is offered the first-run choice.
    assert_eq!(
        expect_status(state.decide(SetupAction::Inspect), "fresh Inspect"),
        SetupStatus::Choose
    );
    assert_no_marker_or_data("fresh Inspect");

    // First Local choice reaches the production admission seam and is denied.
    assert_eq!(
        expect_status(state.decide(SetupAction::ChooseLocal), "ChooseLocal"),
        SetupStatus::ModelAccessUnavailable
    );
    assert_no_marker_or_data("ChooseLocal");

    // Retry must not reuse the previously verified interpreter.
    let empty_root = dir.path().join("empty-resources");
    fs::create_dir(&empty_root).expect("create empty resource root");
    *selected_root.lock().expect("resolver lock") = empty_root;
    assert_eq!(
        expect_status(
            state.decide(SetupAction::Retry),
            "Retry with missing runtime"
        ),
        SetupStatus::RuntimeInvalid
    );
    assert_no_marker_or_data("Retry with missing runtime");

    // Restoring the pinned root lets Retry reach the same admission callback.
    *selected_root.lock().expect("resolver lock") = root;
    assert_eq!(
        expect_status(state.decide(SetupAction::Retry), "Retry after restore"),
        SetupStatus::ModelAccessUnavailable
    );
    assert_no_marker_or_data("Retry after restore");

    // Explicit Hosted still bypasses Local admission, even after a denied Local
    // intent, and neither writes nor consumes Local state.
    match state.decide(SetupAction::UseHosted) {
        SetupOutcome::Hosted => {}
        SetupOutcome::Status(status) => panic!("explicit Hosted was refused with {status:?}"),
        SetupOutcome::Local(_) => panic!("explicit Hosted must not start a Local session"),
    }
    assert_no_marker_or_data("UseHosted");
    assert_eq!(
        expect_status(
            state.decide(SetupAction::Retry),
            "Retry after Hosted decision"
        ),
        SetupStatus::ModelAccessUnavailable
    );
    assert_no_marker_or_data("Retry after Hosted decision");
}

#[test]
fn setup_flow_never_returns_hosted_for_an_invalid_package() {
    let dir = TempDir::new("invalid-package");
    let config = dir.path().join("config");
    let mut flow = SetupFlow::new(config.clone(), DIGEST);
    let outcome = flow.run(
        SetupAction::UseHosted,
        || Err(()),
        |_| -> Result<(), SetupStatus> { panic!("start must not run") },
    );
    assert!(matches!(
        outcome,
        SetupOutcome::Status(SetupStatus::RuntimeInvalid)
    ));
    assert!(!config.exists(), "state is untouched before verification");
}

#[test]
fn setup_flow_never_returns_hosted_while_the_lock_is_busy() {
    let dir = TempDir::new("busy");
    let config = dir.path().join("config");
    fs::create_dir_all(&config).expect("config leaf");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).expect("config mode");
    let _held = SetupStore::open(&config).expect("hold launch lock");

    let mut flow = SetupFlow::new(config, DIGEST);
    let outcome = flow.run(
        SetupAction::UseHosted,
        || Ok(PathBuf::from("/verified/bin/python3.12")),
        |_| -> Result<(), SetupStatus> { panic!("start must not run") },
    );
    assert!(matches!(
        outcome,
        SetupOutcome::Status(SetupStatus::SetupBusy)
    ));
}

#[test]
fn setup_flow_returns_hosted_only_after_a_successful_verification() {
    let dir = TempDir::new("hosted");
    let config = dir.path().join("config");
    let mut flow = SetupFlow::new(config, DIGEST);
    let outcome = flow.run(
        SetupAction::UseHosted,
        || Ok(PathBuf::from("/verified/bin/python3.12")),
        |_| -> Result<(), SetupStatus> { panic!("hosted must not start Local") },
    );
    assert!(matches!(outcome, SetupOutcome::Hosted));
    assert!(
        !dir.path().join("config/local-setup.json").exists(),
        "one-launch Hosted must not write a setup marker"
    );
}

/// Structural guard: the bundled shell must not read the backend selector, the
/// environment-selected Local configuration, or any KELP_* variable, and the
/// bundled branch in `main` must run before the default selector.
#[test]
fn bundled_shell_has_no_environment_authority() {
    let setup = include_str!("../setup_desktop.rs");
    for forbidden in [
        "from_env",
        "select_backend",
        "KELP_DESKTOP_BACKEND",
        "KELP_LOCAL_",
        "KELP_PROVIDER",
        "env!(\"KELP_LOCAL",
        "std::env::var(",
        "std::env::var_os(",
    ] {
        assert!(
            !setup.contains(forbidden),
            "bundled setup shell must not contain {forbidden}"
        );
    }
    assert!(setup.contains("admit_and_launch(") && setup.contains("&mut UnconfiguredAdmission,"));
    assert!(
        setup.contains("layout.appdir = None"),
        "AppImage APPDIR must never select the resource root"
    );
    assert!(
        setup.contains("layout.appimage = None"),
        "APPIMAGE must never select the resource root"
    );
    assert!(
        !setup.contains("LocalProviderAccess::synthetic"),
        "the synthetic fixture must not be referenced outside cfg(test)"
    );
    assert!(
        !setup.contains("spawn_gaze_emitter"),
        "the bundled path must not start the legacy pointer poll"
    );

    let main = include_str!("../main.rs");
    let emitter = main
        .find("fn spawn_gaze_emitter")
        .expect("legacy gaze emitter");
    let attribute = &main[emitter.saturating_sub(220)..emitter];
    assert!(
        attribute.contains("cfg(not(all(") && attribute.contains("feature = \"bundled-runtime\""),
        "the legacy gaze emitter must be compiled out of the bundled path"
    );
    let check = main
        .find("setup_desktop::handle_check_flag")
        .expect("bundled check branch");
    let run = main.find("setup_desktop::run").expect("bundled run branch");
    let select = main
        .find("local_runtime::select_backend()")
        .expect("default selector");
    assert!(check < select, "check must precede the default selector");
    assert!(
        run < select,
        "bundled run must precede the default selector"
    );
}
