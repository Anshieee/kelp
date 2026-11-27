fn main() {
    const BUNDLE_PIN: &str = "KELP_BUNDLED_RUNTIME_MANIFEST_SHA256";
    println!("cargo:rerun-if-env-changed={BUNDLE_PIN}");
    if std::env::var_os("CARGO_FEATURE_BUNDLED_RUNTIME").is_some() {
        assert!(
            std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
                && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64"),
            "bundled-runtime requires Linux x86-64"
        );
        assert!(
            std::env::var_os("CARGO_FEATURE_LOCAL_DEV").is_none(),
            "bundled-runtime and local-dev are mutually exclusive"
        );
        let pin = std::env::var(BUNDLE_PIN).unwrap_or_default();
        assert!(
            pin.len() == 64
                && pin
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "{BUNDLE_PIN} must be a lowercase SHA-256 digest at build time"
        );
        println!("cargo:rustc-env={BUNDLE_PIN}={pin}");
    }
    tauri_build::build();
}
