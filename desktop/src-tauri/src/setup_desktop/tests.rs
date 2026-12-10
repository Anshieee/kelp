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

use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::provider_key::ProviderKeys;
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

/// Fake keyring for the setup worker seam. It records keyring reads and can
/// fail them, so every refusal is proven before a fake spawn is reached.
#[derive(Clone, Default)]
struct FakeKeyring {
    entries: Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    loads: Arc<AtomicUsize>,
    fail_load: bool,
}

impl crate::provider_key::Keyring for FakeKeyring {
    fn store(&self, service: &str, key: &str) -> Result<(), String> {
        self.entries
            .lock()
            .expect("fake lock")
            .insert(service.to_owned(), key.to_owned());
        Ok(())
    }

    fn load(&self, service: &str) -> Result<Option<String>, String> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        if self.fail_load {
            return Err("fake keyring failure".to_owned());
        }
        Ok(self
            .entries
            .lock()
            .expect("fake lock")
            .get(service)
            .cloned())
    }

    fn clear(&self, service: &str) -> Result<(), String> {
        self.entries.lock().expect("fake lock").remove(service);
        Ok(())
    }
}

fn setup_keys(dir: &TempDir, metadata: Option<&str>, fail_load: bool) -> ProviderKeys {
    let ring = FakeKeyring {
        fail_load,
        ..FakeKeyring::default()
    };
    ring.entries
        .lock()
        .expect("fake lock")
        .insert("openai".to_owned(), TEST_SETUP_KEY.to_owned());
    let path = dir.path().join("provider-key.json");
    if let Some(metadata) = metadata {
        fs::write(&path, metadata).expect("metadata fixture");
    }
    ProviderKeys::new(Box::new(ring), path)
}

fn configured_setup_keys(dir: &TempDir) -> ProviderKeys {
    setup_keys(
        dir,
        Some(r#"{"service":"openai","base_url":"https://api.openai.com/v1","model":"gpt-4o"}"#),
        false,
    )
}

const TEST_SETUP_KEY: &str = "sk-setup-worker-key-9f3c";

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
        "bridge_hosted_session_generation",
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

/// The setup window is where the user saves the Local provider credential in
/// the OS keyring, so exactly the three provider-key commands are admitted from
/// that origin and refused from every other origin. They are not app commands:
/// the bundled app handler set does not register them at all.
#[test]
fn provider_key_commands_are_dispatched_only_to_the_setup_window() {
    for command in [
        "provider_key_status",
        "provider_key_save",
        "provider_key_forget",
    ] {
        assert_eq!(
            route_command(command, SETUP_LABEL),
            Route::Setup,
            "{command} must be available to the setup window"
        );
        for origin in ["main", "pet", "overlay"] {
            assert_eq!(
                route_command(command, origin),
                Route::Deny,
                "{command} must be refused from {origin}"
            );
        }
    }

    // The allow list is exact: no other provider-shaped name is admitted from
    // the setup window, so this is not a blanket non-setup allow.
    for command in [
        "provider_key",
        "provider_keys",
        "provider_key_delete",
        "provider_key_save_extra",
        "provider_key_status_extra",
    ] {
        assert_eq!(route_command(command, SETUP_LABEL), Route::Deny);
        assert_eq!(route_command(command, "main"), Route::App);
    }
}

/// The provider commands must be registered on the setup handler set and must
/// not appear in the app handler set. Routing alone is not enough: an
/// unregistered command is denied by Tauri after the route says `Setup`.
#[test]
fn the_setup_handler_set_registers_exactly_the_provider_key_commands() {
    let source = include_str!("../setup_desktop.rs");
    let setup_block = handler_block(source, "let setup_invokes:", "];");
    let app_block = handler_block(source, "let app_invokes:", "];");

    for command in SETUP_PROVIDER_COMMANDS {
        assert!(
            setup_block.contains(command),
            "{command} must be registered on the setup handler set"
        );
    }
    assert_eq!(
        setup_block
            .matches("crate::provider_key::provider_key_")
            .count(),
        3,
        "the setup handler set admits exactly the three provider-key commands"
    );
    assert!(
        !app_block.contains("provider_key"),
        "provider-key commands must stay unregistered for main/pet/overlay"
    );
    assert_eq!(
        SETUP_PROVIDER_COMMANDS,
        [
            "provider_key_status",
            "provider_key_save",
            "provider_key_forget"
        ],
        "the setup allow list is exact and ordered"
    );
}

fn handler_block<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let start = source.find(start).expect("handler set start");
    let end = source[start..].find(end).expect("handler set end") + start;
    &source[start..end]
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
fn production_bundled_start_without_a_key_refuses_and_spawns_nothing() {
    let dir = TempDir::new("unavailable");
    let interpreter = dir.path().join("bin/python3.12");
    let keys = setup_keys(&dir, None, false);
    let error = match start_local_session(
        interpreter,
        dir.path(),
        &keys,
        Some(ChooseLocal::new()),
    ) {
        Ok(_) => panic!("production bundled start must fail closed without a key"),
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
    let keys = configured_setup_keys(&dir);
    // No consent: refusal happens before even the keyring read, let alone the
    // local data-root validation or a supervisor spawn.
    let result = start_local_session(
        dir.path().join("bin/python3.12"),
        Path::new("relative-local-data-root"),
        &keys,
        None,
    );
    assert_eq!(result.err(), Some(SetupStatus::ModelAccessUnavailable));
}

/// Exact-fixture acceptance for the verified admission join: the real
/// `SetupDesktop::decide` path, the compiled manifest pin, the real
/// `SetupFlow`, and the production `start_local_session`/`admit_and_launch`
/// denial with no key or explicit consent. The only input is a previously
/// extracted read-only resource root named by `KELP_TEST_BUNDLED_RUNTIME_DIR`;
/// there is no injected verifier, synthetic provider, sidecar spawn, or GUI.
///
/// Ignored by default because the stage is external. The exact invocation fails
/// closed when the variable is absent, relative, or does not match the
/// compiled pin; it never silently skips. It is also excluded from the private
/// `local-qualification` build: that opt-in deliberately routes an explicit
/// Local choice to sign-in instead of the unconfigured admission seam.
#[test]
#[ignore = "requires KELP_TEST_BUNDLED_RUNTIME_DIR=<read-only extracted resource root>"]
#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn verified_desktop_local_action_uses_production_admission() {
    fn expect_status(outcome: SetupOutcome<GuardedLocal>, context: &str) -> SetupStatus {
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
fn worker_start_refuses_without_a_configured_key_and_never_spawns() {
    let dir = TempDir::new("worker no key");
    let keys = setup_keys(&dir, None, false);
    let spawns = Rc::new(Cell::new(0));
    let result = start_local_session_with(
        dir.path().join("bin/python3.12"),
        &keys,
        Some(ChooseLocal::new()),
        {
            let spawns = Rc::clone(&spawns);
            move |_, _: UserKeyAdapter| {
                spawns.set(spawns.get() + 1);
                Ok::<_, RuntimeError>(())
            }
        },
    );
    assert_eq!(result, Err(SetupStatus::ModelAccessUnavailable));
    assert_eq!(spawns.get(), 0);
}

#[test]
fn worker_start_refuses_on_keyring_error_and_never_spawns() {
    let dir = TempDir::new("worker keyring error");
    let keys = setup_keys(
        &dir,
        Some(r#"{"service":"openai","base_url":"https://api.openai.com/v1","model":"gpt-4o"}"#),
        true,
    );
    let spawns = Rc::new(Cell::new(0));
    let result = start_local_session_with(
        dir.path().join("bin/python3.12"),
        &keys,
        Some(ChooseLocal::new()),
        {
            let spawns = Rc::clone(&spawns);
            move |_, _: UserKeyAdapter| {
                spawns.set(spawns.get() + 1);
                Ok::<_, RuntimeError>(())
            }
        },
    );
    assert_eq!(result, Err(SetupStatus::ModelAccessUnavailable));
    assert_eq!(spawns.get(), 0);
}

#[test]
fn worker_start_requires_explicit_choose_local_before_any_spawn() {
    let dir = TempDir::new("worker consent");
    let keys = configured_setup_keys(&dir);
    let spawns = Rc::new(Cell::new(0));
    let result = start_local_session_with(
        dir.path().join("bin/python3.12"),
        &keys,
        None,
        {
            let spawns = Rc::clone(&spawns);
            move |_, _: UserKeyAdapter| {
                spawns.set(spawns.get() + 1);
                Ok::<_, RuntimeError>(())
            }
        },
    );
    assert_eq!(result, Err(SetupStatus::ModelAccessUnavailable));
    assert_eq!(spawns.get(), 0);
}

#[test]
fn worker_start_admits_one_spawn_with_the_key_only_in_the_adapter() {
    let dir = TempDir::new("worker admitted");
    let keys = configured_setup_keys(&dir);
    let spawns = Rc::new(Cell::new(0));
    let result = start_local_session_with(
        dir.path().join("bin/python3.12"),
        &keys,
        Some(ChooseLocal::new()),
        {
            let spawns = Rc::clone(&spawns);
            move |runtime, adapter: UserKeyAdapter| {
                spawns.set(spawns.get() + 1);
                assert_eq!(runtime, dir.path().join("bin/python3.12"));
                assert_eq!(adapter.service(), "openai");
                assert_eq!(adapter.base_url(), "https://api.openai.com/v1");
                assert_eq!(adapter.model(), "gpt-4o");
                assert_eq!(adapter.provider_key().exposing(), TEST_SETUP_KEY);
                Ok::<_, RuntimeError>(())
            }
        },
    );
    assert_eq!(result, Ok(()));
    assert_eq!(spawns.get(), 1, "an admitted choice spawns exactly once");
}

#[test]
fn worker_start_maps_a_launch_failure_to_the_bounded_start_failed_status() {
    let dir = TempDir::new("worker launch failure");
    let keys = configured_setup_keys(&dir);
    let spawns = Rc::new(Cell::new(0));
    let result = start_local_session_with(
        dir.path().join("bin/python3.12"),
        &keys,
        Some(ChooseLocal::new()),
        {
            let spawns = Rc::clone(&spawns);
            move |_, _: UserKeyAdapter| {
                spawns.set(spawns.get() + 1);
                Err::<(), _>(RuntimeError::SidecarStart)
            }
        },
    );
    assert_eq!(result, Err(SetupStatus::StartFailed));
    assert_eq!(spawns.get(), 1, "the one failed launch was attempted and owned");
}

#[test]
#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn setup_state_retains_provider_keys_for_the_worker() {
    let dir = TempDir::new("worker state");
    let state = empty_state(true);
    assert!(state.provider_keys().is_none());
    let keys = configured_setup_keys(&dir);
    state.set_provider_keys_for_test(keys.clone());
    let snapshot = state.provider_keys().expect("worker key state");
    assert_eq!(
        snapshot.load_admission_access().expect("admitted access").model(),
        "gpt-4o"
    );
}

#[test]
fn exit_code_keeps_the_first_nonzero_request() {
    let state = empty_state(true);
    assert_eq!(state.exit_code(), 0);
    state.record_exit_code(0);
    assert_eq!(state.exit_code(), 0, "a zero request is not preserved");
    state.record_exit_code(1);
    assert_eq!(state.exit_code(), 1);
    state.record_exit_code(0);
    assert_eq!(
        state.exit_code(),
        1,
        "a later zero quit must not mask the earlier failure"
    );
    state.record_exit_code(2);
    assert_eq!(
        state.exit_code(),
        1,
        "the first nonzero request stays authoritative"
    );
}

#[test]
fn activation_rollback_only_leaves_the_activating_phase() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());
    assert!(abort_activation_on(&state.phase));
    assert_eq!(
        state.lifecycle(),
        Lifecycle::Setup,
        "a scheduling/publication failure may return to Setup"
    );
    assert!(!abort_activation_on(&state.phase), "no rollback from Setup");
    assert!(state.action_permitted());

    assert!(state.try_begin_activation());
    assert!(state.commit_quit());
    assert!(
        !abort_activation_on(&state.phase),
        "a committed Quit is terminal and is never reopened"
    );
    assert_eq!(state.lifecycle(), Lifecycle::Quit);
}

#[test]
fn a_rejected_worker_spawn_keeps_the_lease_until_the_failure_is_published() {
    let gate = ActionGate::default();
    let lease = gate.try_acquire().expect("first lease");
    let slot = lease_slot(lease);

    // Simulate a thread-spawn rejection: the closure never ran, so the lease is
    // still owned by the slot and must be recovered before status publication.
    let recovered = take_lease(&slot).expect("the untouched lease is returned");
    assert!(
        gate.try_acquire().is_none(),
        "the recovered lease still holds the action gate"
    );
    drop(recovered);
    assert!(
        gate.try_acquire().is_some(),
        "releasing after the failure status frees the gate"
    );
}

#[test]
fn a_poisoned_lease_slot_still_returns_lease_custody() {
    let gate = ActionGate::default();
    let lease = gate.try_acquire().expect("first lease");
    let slot = Arc::new(lease_slot(lease));
    let poisoned = Arc::clone(&slot);
    let _ = std::thread::spawn(move || {
        let _held = poisoned.lock().expect("slot guard");
        panic!("poison lease slot");
    })
    .join();
    assert!(slot.is_poisoned());

    let recovered = take_lease(&slot).expect("poison recovery must preserve the lease");
    assert!(
        gate.try_acquire().is_none(),
        "the recovered lease still holds the action gate"
    );
    drop(recovered);
    assert!(
        gate.try_acquire().is_some(),
        "dropping the recovered lease frees the gate"
    );
}

#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
#[test]
fn a_rejected_registered_spawn_publishes_failure_before_releasing_the_owner() {
    let state = empty_state(true);
    let registration = state.qualification.register_worker();
    let slot = registration_slot(registration);

    // Simulate a thread-spawn rejection: the closure never ran, so the
    // registration is still owned by the slot and must be recovered before the
    // failure status is published and the owner count is released.
    let mut registration =
        take_registration(&slot).expect("the untouched registration is returned");
    assert!(
        state.qualification.owner_outstanding(),
        "the owner must stay registered until the failure is published"
    );
    state.set_status(SetupStatus::StartFailed);
    registration.release();
    assert!(!state.qualification.owner_outstanding());
    assert_eq!(state.status(), SetupStatus::StartFailed);
}

#[cfg(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
))]
#[test]
fn a_poisoned_registration_slot_still_returns_owner_custody() {
    let state = empty_state(true);
    let registration = state.qualification.register_worker();
    let slot = Arc::new(registration_slot(registration));
    let poisoned = Arc::clone(&slot);
    let _ = std::thread::spawn(move || {
        let _held = poisoned.lock().expect("slot guard");
        panic!("poison registration slot");
    })
    .join();
    assert!(slot.is_poisoned());
    assert!(state.qualification.owner_outstanding());

    let mut registration =
        take_registration(&slot).expect("poison recovery must preserve the registration");
    registration.release();
    assert!(!state.qualification.owner_outstanding());
}

#[test]
fn app_commands_are_gated_on_the_active_phase() {
    let state = empty_state(true);
    assert!(!state.activated());
    assert!(state.try_begin_activation());
    assert!(
        !state.activated(),
        "the publication transition must not expose the app surface"
    );
    assert!(state.try_mark_active());
    assert!(state.activated());
    assert!(state.commit_quit());
    assert!(
        !state.activated(),
        "a lost activation never publishes the app surface"
    );
}

/// View-mutating commands need the private readiness flag in addition to
/// `Active`; transport/bridge IPC keeps its existing `Active` gate. This is the
/// actual predicate the invoke handler uses, including the `open_main` window
/// rebuild path that can construct a *visible* main when the label is absent.
#[test]
fn view_commands_require_publication_readiness_but_transport_ipc_does_not() {
    for command in [
        "toggle_overlay",
        "resize_overlay",
        "open_main",
        "debug_computer_card",
    ] {
        assert!(
            is_view_command(command),
            "{command} can touch the app surface"
        );
        assert!(!app_command_permitted(command, true, false));
        assert!(!app_command_permitted(command, false, true));
        assert!(app_command_permitted(command, true, true));
        // Routing is phase-free and unchanged: the readiness check is an
        // admission predicate, not a second command surface.
        assert_eq!(route_command(command, "main"), Route::App);
        assert_eq!(route_command(command, SETUP_LABEL), Route::Deny);
    }

    for command in [
        "bridge_backend",
        "bridge_server_url",
        "bridge_hosted_session_generation",
        "bridge_sign_in",
        "bridge_sign_out",
        "bridge_api",
        "bridge_open_stream",
        "bridge_close_stream",
    ] {
        assert!(!is_view_command(command));
        assert!(
            app_command_permitted(command, true, false),
            "{command} must keep its existing Active gate before the surface is shown"
        );
        assert!(
            !app_command_permitted(command, false, false),
            "{command} must still be denied before Active"
        );
    }
}

/// Readiness is published exactly once, after every configured window show
/// returned. A Quit or a failed publication leaves it unset, so a stale invoke
/// queued before publication cannot show, focus, resize, or rebuild a window.
#[test]
fn surface_readiness_is_set_only_after_a_successful_show() {
    let state = empty_state(true);
    assert!(!state.surface_ready(), "startup is not a published surface");
    assert!(state.try_begin_activation());

    let shown = std::cell::Cell::new(false);
    let publication = publish_app_surface(
        &state,
        || {
            assert!(!state.surface_ready(), "build precedes readiness");
            Ok(())
        },
        |_| {
            assert!(!state.surface_ready(), "effects precede readiness");
            Ok(())
        },
        |_| {
            assert!(!state.surface_ready(), "show precedes readiness");
            shown.set(true);
        },
        |_| {},
    );

    assert_eq!(publication, PublishOutcome::Published);
    assert!(shown.get());
    assert!(state.surface_ready());
    assert!(app_command_permitted(
        "open_main",
        state.activated(),
        state.surface_ready()
    ));

    // Quit detected during the hidden build: no show, no readiness.
    let state = empty_state(true);
    assert!(state.try_begin_activation());
    let publication = publish_app_surface(
        &state,
        || {
            assert!(state.commit_quit());
            Ok(())
        },
        |_| panic!("effects must not run after a detected Quit"),
        |_| panic!("a quitting publication must not show a window"),
        |_| {},
    );
    assert_eq!(publication, PublishOutcome::Quit);
    assert!(!state.surface_ready());
    assert!(!app_command_permitted(
        "open_main",
        state.activated(),
        state.surface_ready()
    ));

    // Effect failure: the surface is destroyed and readiness stays closed.
    let state = empty_state(true);
    assert!(state.try_begin_activation());
    let publication = publish_app_surface(
        &state,
        || Ok(()),
        |_| Err(()),
        |_| panic!("a failed publication must not show a window"),
        |_| {},
    );
    assert_eq!(publication, PublishOutcome::Failed);
    assert!(!state.surface_ready());
    assert!(!app_command_permitted(
        "open_main",
        state.activated(),
        state.surface_ready()
    ));
}

/// The production seam that builds configured app windows must observe the
/// `Active` phase before it is called. This simulates the earliest possible
/// app load/IPC: the probe runs exactly where `create_app_windows_hidden` runs
/// in `publish_app_surface`, so a reordering that builds first fails here.
#[test]
fn publication_commits_active_before_building_any_app_window() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());

    let built = std::cell::Cell::new(false);
    let publication = publish_app_surface(
        &state,
        || {
            assert!(
                state.activated(),
                "an app window was built while Route::App was still gated"
            );
            built.set(true);
            Ok(())
        },
        |_| Ok(()),
        |_| {},
        |_| {},
    );

    assert!(built.get());
    assert_eq!(publication, PublishOutcome::Published);
    assert!(state.activated());
}

#[test]
fn publication_after_quit_builds_nothing() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());
    assert!(state.commit_quit());

    let built = std::cell::Cell::new(false);
    let shown = std::cell::Cell::new(false);
    let publication = publish_app_surface(
        &state,
        || {
            built.set(true);
            Ok(())
        },
        |_| Ok(()),
        |_| shown.set(true),
        |_| {},
    );

    assert_eq!(publication, PublishOutcome::Quit);
    assert!(!built.get(), "no app window may be built after Quit");
    assert!(!shown.get(), "no app window may be shown after Quit");
    assert!(!state.activated());
}

/// A terminal effect failure must route the built surface through the cleanup
/// closure, never show it, commit Quit, publish the bounded failure status, and
/// record the first nonzero exit code before the caller exits. The injected
/// drop probe proves the cleanup closure ran exactly once; it does not assert
/// native GTK window destruction.
#[test]
fn a_terminal_publication_failure_invokes_cleanup_and_commits_quit() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());

    let drops = Arc::new(AtomicUsize::new(0));
    let shown = std::cell::Cell::new(false);
    let publication = publish_app_surface(
        &state,
        || Ok(DropProbe(Arc::clone(&drops))),
        |_| Err(()),
        |_| shown.set(true),
        drop,
    );

    assert_eq!(publication, PublishOutcome::Failed);
    assert!(!shown.get(), "a failed publication must not show a window");
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "built window must be freed"
    );
    assert_eq!(state.lifecycle(), Lifecycle::Quit, "setup cannot reopen");
    assert_eq!(state.status(), SetupStatus::StartFailed);
    assert_eq!(
        state.exit_code(),
        1,
        "terminal failure records its nonzero code before the caller exits"
    );
}

#[test]
fn an_earlier_nonzero_exit_code_survives_a_terminal_publication_failure() {
    let state = empty_state(true);
    state.record_exit_code(7);
    assert!(state.try_begin_activation());

    let publication = publish_app_surface(
        &state,
        || Ok(DropProbe(Arc::new(AtomicUsize::new(0)))),
        |_| Err(()),
        |_| panic!("a failed publication must not show a window"),
        drop,
    );

    assert_eq!(publication, PublishOutcome::Failed);
    assert_eq!(
        state.exit_code(),
        7,
        "the first nonzero request stays authoritative"
    );
}

/// A Quit that lands during hidden construction must be detected before any
/// effects run: the built surface is handed to the cleanup closure, it is
/// never shown, the phase stays terminal `Quit`, and no later activation can
/// reopen Setup. The drop probe covers the closure routing, not native window
/// destruction.
#[test]
fn publication_detects_quit_during_build_and_cleans_up_without_showing() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());

    let drops = Arc::new(AtomicUsize::new(0));
    let effects = std::cell::Cell::new(false);
    let shown = std::cell::Cell::new(false);
    let publication = publish_app_surface(
        &state,
        || {
            assert!(state.activated(), "the build seam is the Active phase");
            assert!(
                state.commit_quit(),
                "simulate Quit committing during hidden construction"
            );
            Ok(DropProbe(Arc::clone(&drops)))
        },
        |_| {
            effects.set(true);
            Ok(())
        },
        |_| shown.set(true),
        drop,
    );

    assert_eq!(publication, PublishOutcome::Quit);
    assert!(!effects.get(), "effects must not run after a detected Quit");
    assert!(!shown.get(), "no window may be shown after a detected Quit");
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "the cleanup closure must receive the built surface"
    );
    assert_eq!(state.lifecycle(), Lifecycle::Quit);
    assert!(!state.action_permitted(), "Setup must not reopen");
    assert!(!state.try_begin_activation(), "no new generation can start");
}

/// A Quit that lands during effect installation is checked again immediately
/// before show: the built surface is handed to cleanup and never becomes
/// visible. The drop probe covers the closure routing, not native window
/// destruction.
#[test]
fn publication_detects_quit_during_effects_and_cleans_up_before_showing() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());

    let drops = Arc::new(AtomicUsize::new(0));
    let effects = std::cell::Cell::new(false);
    let shown = std::cell::Cell::new(false);
    let publication = publish_app_surface(
        &state,
        || Ok(DropProbe(Arc::clone(&drops))),
        |_| {
            effects.set(true);
            assert!(
                state.commit_quit(),
                "simulate Quit committing during effects"
            );
            Ok(())
        },
        |_| shown.set(true),
        drop,
    );

    assert_eq!(publication, PublishOutcome::Quit);
    assert!(effects.get(), "the effect seam ran before the quit check");
    assert!(
        !shown.get(),
        "no window may be shown after a Quit detected at the pre-show check"
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(state.lifecycle(), Lifecycle::Quit);
    assert!(!state.action_permitted(), "Setup must not reopen");
}

/// The production completion functions keep their `ActionLease` while the
/// publication decision and all cleanup run. The helper must never release the
/// gate itself.
#[test]
fn publication_keeps_the_action_gate_through_decision_and_cleanup() {
    let state = empty_state(true);
    assert!(state.try_begin_activation());
    let lease = state.gate.try_acquire().expect("publication lease");

    let held = std::cell::Cell::new(true);
    let still_held = || held.set(held.get() && state.gate.try_acquire().is_none());
    let publication = publish_app_surface(
        &state,
        || {
            still_held();
            Ok(())
        },
        |_| {
            still_held();
            Ok(())
        },
        |_| still_held(),
        |_| {},
    );

    assert_eq!(publication, PublishOutcome::Published);
    assert!(held.get(), "the gate stayed leased through every step");
    assert!(
        state.gate.is_active(),
        "the publication helper must not release the lease"
    );
    drop(lease);
    assert!(
        state.gate.try_acquire().is_some(),
        "the caller releases the lease after cleanup"
    );
}

/// Publication keeps each configured window's identity and options while
/// forcing it hidden. The dormant overlay stays invisible; the pet's and
/// main window's configured visibility is restored only after success.
///
/// These flags do not prove native keyboard focus: the effective focus after
/// hidden creation plus `show()` is compositor/WM-owned. See the private
/// compositor acceptance documented on `show_app_windows`; this test only
/// pins the configured flags and the no-blanket-focus contract.
#[test]
fn publication_hides_configured_windows_without_changing_their_identity() {
    let pet: WindowConfig = serde_json::from_value(json!({
        "label": "pet",
        "url": "pet.html",
        "visible": true,
        "focus": true,
        "alwaysOnTop": true,
        "skipTaskbar": true
    }))
    .expect("pet window config");
    let overlay: WindowConfig = serde_json::from_value(json!({
        "label": "overlay",
        "url": "overlay.html",
        "visible": false,
        "focus": true
    }))
    .expect("overlay window config");

    for original in [pet, overlay] {
        let (hidden, originally_visible) = hidden_for_publication(&original);
        assert!(!hidden.visible, "publication always builds hidden");
        assert_eq!(hidden.label, original.label);
        assert_eq!(hidden.url, original.url);
        assert_eq!(hidden.focus, original.focus);
        assert_eq!(hidden.always_on_top, original.always_on_top);
        assert_eq!(hidden.skip_taskbar, original.skip_taskbar);
        assert_eq!(originally_visible, original.visible);
    }

    // Publication must not invent a focus priority; native focus after the
    // hidden-to-shown transition is covered only by the private compositor
    // acceptance documented on `show_app_windows`.
    assert!(
        !include_str!("../setup_desktop.rs").contains(".set_focus("),
        "publication must not blanket-focus any app window"
    );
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

/// Helpers for the retained-consent tests.
///
/// They drive `SetupDesktop::decide_with` with an injected package verifier and
/// the real `start_local_session_with` admission seam, so the fake launcher
/// proves whether admission was reached without a package tree or a child
/// process.
#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn consent_state(dir: &TempDir) -> SetupDesktop {
    let state = SetupDesktop::new(Box::new(|| None), Vec::new(), true);
    state.apply_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("data")),
    );
    state.set_provider_keys_for_test(configured_setup_keys(dir));
    state
}

#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn decide_through_admission(
    state: &SetupDesktop,
    action: SetupAction,
    observed_consent: &Rc<Cell<Option<bool>>>,
    spawns: &Rc<Cell<usize>>,
    fail_launch: bool,
) -> SetupOutcome<()> {
    let observed_consent = Rc::clone(observed_consent);
    let spawns = Rc::clone(spawns);
    state.decide_with(
        action,
        |_| Ok(PathBuf::from("/verified/bin/python3.12")),
        move |runtime, _data, keys, consent| {
            observed_consent.set(Some(consent.is_some()));
            start_local_session_with(runtime, keys, consent, move |_, _: UserKeyAdapter| {
                spawns.set(spawns.get() + 1);
                if fail_launch {
                    Err(RuntimeError::SidecarStart)
                } else {
                    Ok(())
                }
            })
        },
    )
}

#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn status_of(outcome: SetupOutcome<()>) -> SetupStatus {
    match outcome {
        SetupOutcome::Status(status) => status,
        SetupOutcome::Local(_) => panic!("expected a bounded status, got a Local session"),
        SetupOutcome::Hosted => panic!("expected a bounded status, got Hosted"),
    }
}

#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn describe(outcome: &SetupOutcome<()>) -> String {
    match outcome {
        SetupOutcome::Status(status) => format!("status {status:?}"),
        SetupOutcome::Local(_) => "a Local session".to_owned(),
        SetupOutcome::Hosted => "Hosted".to_owned(),
    }
}

/// An explicit Local choice that fails must still be retryable without a second
/// explicit choice: `Retry` reuses the retained consent, so admission reaches
/// the launcher instead of denying with `model_access_unavailable`.
#[test]
#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn retry_after_a_local_intent_failure_carries_consent_into_admission() {
    let dir = TempDir::new("retry local consent");
    let state = consent_state(&dir);
    let observed = Rc::new(Cell::new(None));
    let spawns = Rc::new(Cell::new(0));

    // The explicit Local choice admits exactly one (fake) spawn and then fails,
    // so no marker is written and the surface offers Retry.
    let outcome =
        decide_through_admission(&state, SetupAction::ChooseLocal, &observed, &spawns, true);
    assert_eq!(
        observed.get(),
        Some(true),
        "an explicit ChooseLocal must carry consent"
    );
    assert_eq!(
        spawns.get(),
        1,
        "the admitted choice attempts exactly one spawn"
    );
    assert_eq!(status_of(outcome), SetupStatus::StartFailed);
    assert!(
        !dir.path().join("config/local-setup.json").exists(),
        "a failed start must not write the remembered marker"
    );
    assert!(
        state.local_choice_retained(),
        "the explicit Local choice must survive the failed start"
    );

    // Retry reuses that retained choice. Without it the admission authority
    // refuses with model_access_unavailable before the launcher and spawns
    // nothing.
    let outcome = decide_through_admission(&state, SetupAction::Retry, &observed, &spawns, true);
    assert_eq!(
        observed.get(),
        Some(true),
        "Retry after a Local intent must reuse the explicit consent"
    );
    assert_eq!(
        spawns.get(),
        2,
        "Retry must reach admission rather than deny with model_access_unavailable"
    );
    assert_eq!(status_of(outcome), SetupStatus::StartFailed);
}

/// Hosted and Quit both drop the retained Local choice. A later Retry still
/// re-runs the pending flow intent, but with no consent, so admission refuses
/// before any spawn.
#[test]
#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn retry_after_hosted_or_quit_has_no_local_consent() {
    // Hosted explicitly replaces the pending Local intent.
    let dir = TempDir::new("hosted drops consent");
    let state = consent_state(&dir);
    let observed = Rc::new(Cell::new(None));
    let spawns = Rc::new(Cell::new(0));
    let outcome =
        decide_through_admission(&state, SetupAction::ChooseLocal, &observed, &spawns, true);
    assert_eq!(status_of(outcome), SetupStatus::StartFailed);
    assert!(state.local_choice_retained());

    let hosted = state.decide_with(
        SetupAction::UseHosted,
        |_| Ok(PathBuf::from("/verified/bin/python3.12")),
        |_, _, _, _| -> Result<(), SetupStatus> { panic!("Hosted must not launch Local") },
    );
    assert_eq!(describe(&hosted), "Hosted");
    assert!(
        !state.local_choice_retained(),
        "an explicit Hosted choice must drop the retained Local choice"
    );

    let outcome = decide_through_admission(&state, SetupAction::Retry, &observed, &spawns, true);
    assert_eq!(
        observed.get(),
        Some(false),
        "Retry after Hosted must not invent consent"
    );
    assert_eq!(
        spawns.get(),
        1,
        "no second spawn may happen without consent"
    );
    assert_eq!(
        status_of(outcome),
        SetupStatus::ModelAccessUnavailable,
        "admission must refuse the consentless retry"
    );

    // Quit is terminal and also drops it.
    let dir = TempDir::new("quit drops consent");
    let state = consent_state(&dir);
    let observed = Rc::new(Cell::new(None));
    let spawns = Rc::new(Cell::new(0));
    let outcome =
        decide_through_admission(&state, SetupAction::ChooseLocal, &observed, &spawns, true);
    assert_eq!(status_of(outcome), SetupStatus::StartFailed);
    assert!(state.local_choice_retained());
    assert!(state.commit_quit());

    assert!(
        !state.local_choice_retained(),
        "a committed Quit must drop the retained Local choice"
    );
    let outcome = decide_through_admission(&state, SetupAction::Retry, &observed, &spawns, true);
    assert_eq!(
        observed.get(),
        Some(false),
        "Retry after Quit must not invent consent"
    );
    assert_eq!(spawns.get(), 1, "no spawn may happen after Quit");
    assert_eq!(status_of(outcome), SetupStatus::ModelAccessUnavailable);
}

/// Status reads and a fresh Inspect never create consent: only an explicit
/// `ChooseLocal` can, and nothing here may reach a launcher.
#[test]
#[cfg(not(all(
    feature = "local-qualification",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn status_and_inspect_never_grant_local_consent() {
    let dir = TempDir::new("inspect no consent");
    let state = consent_state(&dir);
    assert!(!state.local_choice_retained());
    assert_eq!(
        state.status(),
        SetupStatus::Starting,
        "the status command is a pure atomic read"
    );
    assert!(!state.local_choice_retained());

    // A fresh Inspect opens the store, finds no marker, and offers the
    // first-run choice without inventing consent.
    let inspected = state.decide_with(
        SetupAction::Inspect,
        |_| Ok(PathBuf::from("/verified/bin/python3.12")),
        |_, _, _, _| -> Result<(), SetupStatus> { panic!("Inspect must not launch Local") },
    );
    assert_eq!(describe(&inspected), "status Choose");
    assert!(
        !state.local_choice_retained(),
        "Inspect must never create consent"
    );

    // A Retry with nothing failed and nothing chosen is still the first-run
    // choice: no launcher runs and no consent exists.
    let observed = Rc::new(Cell::new(None));
    let spawns = Rc::new(Cell::new(0));
    let outcome = decide_through_admission(&state, SetupAction::Retry, &observed, &spawns, true);
    assert_eq!(status_of(outcome), SetupStatus::Choose);
    assert_eq!(
        observed.get(),
        None,
        "a first-run Retry must not reach the admission seam"
    );
    assert_eq!(spawns.get(), 0);
    assert!(!state.local_choice_retained());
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
    assert!(
        setup.contains("admit_and_launch(")
            && setup.contains("UserKeyAdmission::new(keys, consent)"),
        "bundled admission must use the user-key authority"
    );
    assert!(
        !setup.contains("KELP_PROVIDER_API_KEY"),
        "a provider key must never enter the bundled setup shell by name"
    );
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

// ---------------------------------------------------------------------------
// Private Local supervisor state leaf
// ---------------------------------------------------------------------------

/// Serializes the tests that change the process-wide umask. Each one restores
/// the previous value through `UmaskGuard`, so the window is a single test body.
static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Restore the process umask on drop, including on a panic.
struct UmaskGuard(libc::mode_t);

impl UmaskGuard {
    fn set(mode: libc::mode_t) -> Self {
        Self(unsafe { libc::umask(mode) })
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        unsafe {
            libc::umask(self.0);
        }
    }
}

fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("metadata for {path:?}: {error}"))
        .mode()
        & 0o7777
}

/// The shared application data directory as Tauri/WebKitGTK leave it on a fresh
/// home with the default umask.
fn shared_data_dir(dir: &TempDir, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let data = dir.path().join("ai.kelp.desktop");
    fs::create_dir(&data).expect("shared app data directory");
    fs::set_permissions(&data, fs::Permissions::from_mode(mode)).expect("shared directory mode");
    data
}

#[test]
fn local_state_root_is_a_private_leaf_not_the_shared_app_data_dir() {
    let dir = TempDir::new("private leaf");
    let data = shared_data_dir(&dir, 0o755);

    let root = private_local_state_root(&data).expect("a fresh leaf under a 0755 parent");

    assert_eq!(root, data.join("local-state"));
    assert_ne!(
        root, data,
        "the shared webview directory is not the state root"
    );
    assert_eq!(mode_of(&root), 0o700, "the created leaf must be private");
    assert_eq!(
        mode_of(&data),
        0o755,
        "the shared directory keeps the mode it already had"
    );
}

#[test]
fn default_umask_shared_parent_creates_a_private_state_leaf() {
    let _serialized = UMASK_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = TempDir::new("default umask");
    let _umask = UmaskGuard::set(0o022);
    let data = dir.path().join("ai.kelp.desktop");
    fs::create_dir(&data).expect("shared app data directory");
    assert_eq!(
        mode_of(&data),
        0o755,
        "the fixture must reproduce the default-umask shared directory"
    );

    let root = private_local_state_root(&data).expect("fresh leaf under a default-umask parent");

    assert_eq!(root, data.join("local-state"));
    assert_eq!(
        mode_of(&root),
        0o700,
        "a default umask must not leave the state leaf readable by others"
    );
}

#[test]
fn existing_public_state_leaf_is_narrowed_to_private() {
    let dir = TempDir::new("existing leaf");
    let data = shared_data_dir(&dir, 0o755);
    let leaf = data.join("local-state");
    fs::create_dir(&leaf).expect("existing leaf");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&leaf, fs::Permissions::from_mode(0o755)).expect("leaf mode");
    let sentinel = leaf.join("keep.txt");
    fs::write(&sentinel, b"state").expect("sentinel");

    let root = private_local_state_root(&data).expect("an existing owned directory is narrowed");

    assert_eq!(root, leaf);
    assert_eq!(mode_of(&root), 0o700, "the leaf must end private");
    assert_eq!(
        fs::read(&sentinel).expect("contents preserved"),
        b"state",
        "narrowing must not disturb existing contents"
    );
    assert_eq!(mode_of(&data), 0o755, "the parent is never modified");
}

#[test]
fn symlinked_state_leaf_is_refused() {
    let dir = TempDir::new("symlink leaf");
    let data = shared_data_dir(&dir, 0o755);
    let target = dir.path().join("elsewhere");
    fs::create_dir(&target).expect("link target");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).expect("target mode");
    std::os::unix::fs::symlink(&target, data.join("local-state")).expect("leaf symlink");

    assert_eq!(
        private_local_state_root(&data),
        Err(RuntimeError::InvalidStateDir),
        "a symlinked leaf must be a fixed refusal"
    );
    assert_eq!(
        mode_of(&target),
        0o700,
        "a refused leaf must not be repaired through the link"
    );
}

#[test]
fn non_directory_state_leaf_is_refused() {
    let dir = TempDir::new("file leaf");
    let data = shared_data_dir(&dir, 0o755);
    let leaf = data.join("local-state");
    fs::write(&leaf, b"not a directory").expect("leaf file");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&leaf, fs::Permissions::from_mode(0o600)).expect("file mode");

    assert_eq!(
        private_local_state_root(&data),
        Err(RuntimeError::InvalidStateDir),
        "a non-directory leaf must be a fixed refusal"
    );
    assert_eq!(fs::read(&leaf).expect("still a file"), b"not a directory");
}

/// A leaf owned by another user must never be adopted or chmodded. Only a root
/// test process can hand a directory to a foreign uid, so this test skips with
/// a stated reason elsewhere; the refusal itself is the same fixed error.
#[test]
fn foreign_owned_state_leaf_is_refused() {
    let dir = TempDir::new("foreign leaf");
    let data = shared_data_dir(&dir, 0o755);
    let leaf = data.join("local-state");
    fs::create_dir(&leaf).expect("existing leaf");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&leaf, fs::Permissions::from_mode(0o755)).expect("leaf mode");

    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skipping foreign-owner case: changing a directory owner requires root");
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(leaf.as_os_str().as_bytes()).expect("leaf name");
    assert_eq!(unsafe { libc::chown(name.as_ptr(), 65534, 65534) }, 0);

    assert_eq!(
        private_local_state_root(&data),
        Err(RuntimeError::InvalidStateDir),
        "a foreign-owned leaf must be a fixed refusal"
    );
    assert_eq!(
        mode_of(&leaf),
        0o755,
        "a foreign-owned leaf must never be chmodded"
    );
}

/// The setup path itself must prepare the private leaf: the launcher is handed
/// the shared application data directory, and the observable side effect of a
/// reachable Local start is the private `local-state` leaf. With the shared
/// directory as the state root the supervisor would refuse it and create
/// nothing, so this is the regression this fix is pinned against.
///
/// The interpreter is absolute but absent, so the supervisor validates the
/// prepared root and then fails to exec without creating a child. The status is
/// the same bounded `start_failed` either way; only the prepared root differs.
#[test]
fn setup_launcher_prepares_the_private_leaf_before_spawning() {
    let dir = TempDir::new("setup launcher leaf");
    let data = shared_data_dir(&dir, 0o755);
    let keys = configured_setup_keys(&dir);

    let status = start_local_session(
        data.join("bin/python3.12"),
        &data,
        &keys,
        Some(ChooseLocal::new()),
    )
    .err()
    .expect("an absent interpreter cannot start a Local session");
    assert_eq!(status, SetupStatus::StartFailed);

    let leaf = data.join("local-state");
    assert_eq!(
        mode_of(&leaf),
        0o700,
        "the setup path must prepare the private leaf, not the shared directory"
    );
    assert_eq!(
        mode_of(&data),
        0o755,
        "the shared webview directory must stay the shared webview directory"
    );
    assert!(
        !data.join("local-runtime-v1").exists(),
        "no child or runtime state may exist after a refused exec"
    );
}
