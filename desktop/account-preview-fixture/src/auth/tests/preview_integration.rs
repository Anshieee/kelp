use super::*;
use crate::stream_boundary::worker_protocol::{
    validate_worker_context, verify_bound_preview_round_trip, Account as WorkerAccount,
};
use std::env;
use std::ffi::OsStr;

const GRANTED_PROFILE: &str = "/work/browser-preview-granted";
const DENIED_PROFILE: &str = "/work/browser-preview-denied";

fn browser_worker_selected(selection: Option<&OsStr>) -> bool {
    selection == Some(OsStr::new("1"))
}

fn validate_browser_worker_context() -> Result<(), &'static str> {
    if !browser_worker_selected(env::var_os("KELP_PREVIEW_BROWSER_WORKER_PRIVATE_NS").as_deref()) {
        return Err("combined browser-worker harness is not explicitly selected");
    }
    // This includes the worker opt-in, the fixed /work/home and /work/worker,
    // the fixed Python paths, and the display and bus exclusions.
    validate_worker_context()?;
    if env::var_os("XDG_RUNTIME_DIR").as_deref() != Some(OsStr::new(PRIVATE_RUNTIME_DIR))
        || !Path::new(PRIVATE_RUNTIME_DIR).is_dir()
        || !matches!(Path::new("/home").try_exists(), Ok(false))
        || !matches!(Path::new("/run/user").try_exists(), Ok(false))
        || !Path::new(FIXED_CHROMIUM).is_file()
        || [
            "DBUS_STARTER_ADDRESS",
            "DBUS_STARTER_BUS_TYPE",
            "AT_SPI_BUS_ADDRESS",
            "GNOME_KEYRING_CONTROL",
        ]
        .iter()
        .any(|key| env::var_os(key).is_some())
        || ![GRANTED_PROFILE, DENIED_PROFILE]
            .iter()
            .all(|profile| matches!(Path::new(profile).try_exists(), Ok(false)))
    {
        return Err("combined browser-worker harness lacks a private browser context");
    }
    Ok(())
}

#[test]
fn combined_browser_worker_selection_requires_exact_opt_in() {
    assert!(!browser_worker_selected(None));
    for invalid in ["", "0", "true", "01", "1 "] {
        assert!(!browser_worker_selected(Some(OsStr::new(invalid))));
    }
    assert!(browser_worker_selected(Some(OsStr::new("1"))));
}

#[test]
#[ignore = "requires parent-owned isolated Chromium and Python worker with no display or DBus"]
fn ignored_isolated_preview_gateway_round_trip() {
    validate_browser_worker_context().expect("private combined harness");

    let granted_issuer = SyntheticIssuer::for_inference(FixtureAccount::Granted);
    let denied_issuer = SyntheticIssuer::for_inference(FixtureAccount::Denied);
    let (granted_auth, granted_tokens, granted_ui) =
        run_browser_flow(&granted_issuer, GRANTED_PROFILE);
    let (denied_auth, denied_tokens, denied_ui) = run_browser_flow(&denied_issuer, DENIED_PROFILE);

    // UI is evidence of two different sign-ins, not authority for the worker.
    assert!(
        matches!(
            (granted_ui, denied_ui),
            (
                PreviewAccess::Ready { account_id: ready, .. },
                PreviewAccess::PreviewNotEnabled { account_id: disabled, .. },
            ) if ready != disabled
        ),
        "expected distinct ready and ungranted Access verdicts"
    );

    let grant = granted_issuer
        .inference_binding(&granted_auth, &granted_tokens)
        .expect("granted browser owner must resolve its own issuer binding");
    let denial = denied_issuer
        .inference_binding(&denied_auth, &denied_tokens)
        .expect("ungranted browser owner must resolve its own issuer binding");
    assert!(grant.granted && !denial.granted, "wrong issuer grant state");
    assert!(
        grant.account_id != denial.account_id,
        "issuer accounts must differ"
    );
    assert!(
        !opaque_eq(&grant.capability, &denial.capability),
        "issuer capabilities must differ"
    );
    for capability in [&grant.capability, &denial.capability] {
        for bundle in [&granted_tokens, &denied_tokens] {
            assert!(
                !opaque_eq(capability, &bundle.access_token)
                    && !opaque_eq(capability, bundle.refresh_token()),
                "worker authority must be independent of browser credentials"
            );
        }
    }

    verify_bound_preview_round_trip(
        WorkerAccount::from_issuer_binding(
            &grant.account_id,
            &grant.capability,
            grant.expires_at,
            grant.granted,
        ),
        WorkerAccount::from_issuer_binding(
            &denial.account_id,
            &denial.capability,
            denial.expires_at,
            denial.granted,
        ),
    )
    .expect("browser-bound worker scenario");
}
