//! Gated, inert linkage for the reviewed local qualification Rust slices.
//!
//! Compiled only for the private `local-qualification` opt-in together with
//! `bundled-runtime` on Linux x86-64. The opt-in build authenticates one
//! caller-supplied public profile file and publishes only those bytes into
//! `OUT_DIR`; the modules below are the already-reviewed pure parsers, the
//! loopback callback listener, the inert support primitives, and the stable
//! reviewed modules for the guard/start seam (`account_launch`,
//! `qualified_access`, `bridge_upstream`, `bridge_connection`, `bridge_server`,
//! `launch_owner`, `native_signin`, `browser_gio`), linked here so the private
//! setup integration can consume them without editing a frozen child module.
//! The `profile` module is a generated `OUT_DIR` declaration (see `build.rs`)
//! whose source is the byte-frozen `profile.rs` prefix plus the exact reviewed
//! Gate 2 tail; that makes `profile::gateway_client` a lexical child of
//! `profile`, the only nesting under which the frozen client can reach the
//! private pinned client, request builder, and `GATEWAY_ORIGIN`. No product
//! source is edited and no builder or client visibility is widened. Neither the
//! ordinary setup/admission path nor the runtime calls any of this linkage:
//! only the private setup-side qualification orchestrator does, and only after
//! an explicit Local selection or an eligible Retry. There is no listener start,
//! browser launch, token exchange, TLS setup, gateway send, adapter, or packaged
//! behavior for `Inspect`, Hosted, or any ordinary path. The provider secret is
//! minted fresh and owned per launch by [`support::mint_provider_secret`], so a
//! later bridge can zeroize it when that launch ends.

// Non-test references keep both optional path dependencies part of the gated
// build without a dead-code allow. The values are not used at runtime.
const _: [&str; 6] = [
    qualification_attempt::ISSUER,
    qualification_attempt::CLIENT_ID,
    qualification_attempt::CALLBACK_PATH,
    qualification_token_profile::ISSUER,
    qualification_token_profile::CLIENT_ID,
    qualification_token_profile::GATEWAY_AUDIENCE,
];

// Reviewed qualification slices. Every module below is compiled and
// unit-tested in this opt-in build. Each is called only through the private
// setup-side orchestrator; ordinary setup, admission, and the runtime never
// reach them. The allowance is scoped to this exact module boundary and is not
// a crate-wide `allow(warnings)`.
//
// The five stable modules for the guard/start seam are linked here:
// `account_launch` reaches `crate::account_storage` through descriptor-relative
// no-follow calls; `qualified_access` consumes the frozen gateway session;
// `bridge_upstream`/`bridge_connection`/`bridge_server` form the loopback bridge
// that only the explicit interactive attempt arms. The nine pinned sources
// below the `reviewed_bridge_sources_match_frozen_digests` test remain an exact
// Gate 2 byte pin, separate from these declarations.
#[allow(dead_code)]
mod account_launch;
#[allow(dead_code)]
mod bridge_connection;
#[allow(dead_code)]
mod bridge_request;
#[allow(dead_code)]
mod bridge_server;
#[allow(dead_code)]
mod bridge_upstream;
// The reviewed single-attempt sign-in core and its Linux GIO browser hand-off.
// Declared here so the setup orchestration can call them without editing a
// frozen child module. They are inert unless the private setup integration
// invokes them; ordinary setup, admission, and the runtime never do.
#[allow(dead_code)]
mod browser_gio;
#[allow(dead_code)]
mod callback_listener;
#[allow(dead_code)]
mod gateway_response;
#[allow(dead_code)]
mod gateway_wire;
#[allow(dead_code)]
mod issuer_wire;
#[allow(dead_code)]
mod launch_owner;
#[allow(dead_code)]
mod native_signin;
// Build-generated declaration only for this opt-in: `#[path = ".../OUT_DIR/
// kelp-qualification-link/profile.rs"] mod profile;`. The target is the frozen
// `profile.rs` bytes plus the exact reviewed private-child tail, so the module
// is still lexically `local_qualification::profile` and keeps its private
// client, builder, and `GATEWAY_ORIGIN`. The declaration lives in Cargo's
// private `OUT_DIR`; this `include!` adds no runtime path or environment read.
include!(concat!(env!("OUT_DIR"), "/kelp-qualification-link.rs"));
#[allow(dead_code)]
mod qualified_access;
#[allow(dead_code)]
mod sidecar_stream;
#[allow(dead_code)]
mod sidecar_wire;
#[allow(dead_code)]
mod sse;
#[allow(dead_code)]
mod support;

// The typed profile surface. `profile` is the generated frozen prefix plus the
// exact reviewed Gate 2 tail, which re-exports the `gateway_client` child's
// typed entry points; keeping one re-export here gives the bridge a stable
// parent surface without editing a frozen child module.
#[allow(dead_code, unused_imports)]
pub(crate) use profile::{
    bootstrap, prepare_gateway_issuer, prepare_issuer, ChatStreamItem, FixedEndpoint,
    GatewayChatBody, GatewayChatStream, GatewayClientError, GatewaySession, InferenceRequestId,
    IssuerTransportError, PreparedIssuer, ProfileError, QualificationProfile,
    VerifiedIssuerSession,
};

// Restrict-only frozen provider alias for the gated qualification supervisor
// variant. The supervisor compares the caller's primary model against this
// exact value before it spawns and never infers the qualification profile from
// it. One guarded re-export of the already-reviewed constant: no module
// declaration, no visibility change, no behavior.
pub(crate) use gateway_wire::MODEL_ALIAS;

// Minimal stable parent surface for the guarded runtime start seam. The values
// are the reviewed types themselves, not wrappers: `ReadyLaunch` owns the
// descriptor-pinned account runtime and `PreparedBridge` owns the bound
// loopback listener and per-launch credential. Nothing here arms either one.
/// The reviewed bridge retirement class is re-exported only so the setup-side
/// stop diagnostic can distinguish the fatal `accept` retirement from an
/// ordinary revoke outcome. No behavior or visibility is widened.
#[allow(dead_code, unused_imports)]
pub(crate) use bridge_server::BridgeServerError;
#[allow(dead_code, unused_imports)]
pub(crate) use bridge_server::PreparedBridge;
#[allow(dead_code, unused_imports)]
pub(crate) use qualified_access::ReadyLaunch;

// The reviewed guard/start seam consumed by the private setup integration. The
// values are the reviewed types themselves: the owner, the opaque prepared and
// revalidated candidates, and the one active stop handle. Nothing here starts a
// browser, binds a listener, or spawns a child by itself.
#[allow(dead_code, unused_imports)]
pub(crate) use bridge_upstream::BridgeCancellation;
#[allow(dead_code, unused_imports)]
pub(crate) use browser_gio::GioBrowserOpener;
#[allow(dead_code, unused_imports)]
pub(crate) use gateway_wire::GatewayRefusal;
#[allow(dead_code, unused_imports)]
pub(crate) use launch_owner::{
    ActivationCandidate, ActiveStopHandle, LaunchError, LaunchOwner, PreparedLaunch,
    SignInAcceptError, StopCompletion, StopReport,
};
#[allow(dead_code, unused_imports)]
pub(crate) use native_signin::{
    sign_in as native_sign_in, BrowserOpener, CallbackFailure, OpenFailure, SignInFailure,
};
#[allow(dead_code, unused_imports)]
pub(crate) use qualified_access::AdmissionError;

// The bridge-readable identifier, secret, and embedded-profile primitives,
// linked but still uncalled. `mint_provider_secret` returns a fresh owned value
// per call, so each bridge launch zeroizes its own credential instead of
// sharing one process-static instance.
#[allow(dead_code, unused_imports)]
pub(crate) use support::{
    embedded_profile, mint_inference_operation_id, mint_provider_secret, mint_revocation_operation,
    OperationId, ProviderSecret, SupportError,
};

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    #[test]
    fn reviewed_issuer_client_and_audience_constants_align() {
        assert_eq!(
            qualification_attempt::ISSUER,
            qualification_token_profile::ISSUER
        );
        assert_eq!(
            qualification_attempt::ISSUER,
            "https://kelp-issuer.test:18443/realms/kelp-preview-qualification"
        );
        assert_eq!(
            qualification_attempt::CLIENT_ID,
            qualification_token_profile::CLIENT_ID
        );
        assert_eq!(
            qualification_token_profile::CLIENT_ID,
            "kelp-linux-qualification"
        );
        assert_eq!(
            qualification_token_profile::GATEWAY_AUDIENCE,
            "urn:kelp:preview:qualification:gateway"
        );
        assert_eq!(qualification_attempt::CALLBACK_PATH, "/oauth/callback");
    }

    #[test]
    fn reviewed_path_crate_sources_match_frozen_digests() {
        for (source, expected) in [
            (
                include_bytes!("../../qualification/attempt/src/lib.rs").as_slice(),
                "ea9538640d77028ca03fba0bdda81243a2cd7a6291eac164e4a7f40d8048e24b",
            ),
            (
                include_bytes!("../../qualification/token/src/lib.rs").as_slice(),
                "5a854118c98df849d5dadbda6bd007dc27ae37f94ec9c354f8b6ad3b682ecfe1",
            ),
        ] {
            assert_eq!(format!("{:x}", Sha256::digest(source)), expected);
        }
    }

    #[test]
    fn reviewed_bridge_sources_match_frozen_digests() {
        // Exactly the nine literal-pinned Gate 2 sources. Eight are linked
        // above; `gateway_client.rs` is linked as the lexical child of the
        // generated `profile` module (see `build.rs`), never edited. Freezing
        // every byte here proves this wiring step added no edit to any of them.
        //
        // Scope note: the five newly declared stable modules (`account_launch`,
        // `qualified_access`, `bridge_upstream`, `bridge_connection`,
        // `bridge_server`) are reviewed sources but are deliberately not part
        // of this Gate 2 pin. Adding their declarations and re-exports must not
        // move any pinned byte, and it does not: this test remains the exact
        // nine-source pin rather than being widened or relaxed.
        let cases = [
            (
                include_bytes!("profile.rs").as_slice(),
                "c1609ae3da9302032623ea42b383b74fd76e93998106e3ef527f423302dffcb8",
            ),
            (
                include_bytes!("profile_issuer.rs").as_slice(),
                "2f539e8d51ed29dfaae27df92e26ac5a8fdce8392fdaee48c4f983a15b04293d",
            ),
            (
                include_bytes!("gateway_client.rs").as_slice(),
                "b92643c1672f1bd36c2be7d9b20d0372778b03283d6c1e2dfaf3ea3caee58107",
            ),
            (
                include_bytes!("gateway_response.rs").as_slice(),
                "9e9413fddca1f7323307672c51bb5e752e558194c37b9268f68481577d09e483",
            ),
            (
                include_bytes!("gateway_wire.rs").as_slice(),
                "63f142b9f854d7a0eaa35b828eb5215da772ac7615ccc31ff1532f77040b48c4",
            ),
            (
                include_bytes!("sse.rs").as_slice(),
                "dafff64ef9afa00713fc42af327ebdb9bb5a83faa09b5d3b54fc01028c0e860a",
            ),
            (
                include_bytes!("issuer_wire.rs").as_slice(),
                "990716ed1071a82c62d880ad99caed958476bb52d6593ffbaab42aa5159feb2d",
            ),
            (
                include_bytes!("callback_listener.rs").as_slice(),
                "927f3e72931d89303aa59acab43b15735ddea35d28c0d3760b8198966abed9b2",
            ),
            (
                include_bytes!("sidecar_wire.rs").as_slice(),
                "73d470cfe98d0bad4df00c2c836772737ebd7f1d11b8e178fbb85181cc9a79cd",
            ),
        ];
        assert_eq!(cases.len(), 9);
        for (source, expected) in cases {
            assert_eq!(format!("{:x}", Sha256::digest(source)), expected);
        }
    }

    #[test]
    fn build_injected_profile_bytes_are_embedded_and_framed() {
        const EMBEDDED: &[u8] =
            include_bytes!(concat!(env!("OUT_DIR"), "/kelp-qualification-profile.bin"));

        assert_eq!(&EMBEDDED[..8], b"KELPQP1\0");
        let mut expected = 16usize;
        for index in 0..4 {
            let offset = 8 + index * 2;
            expected += usize::from(u16::from_be_bytes([EMBEDDED[offset], EMBEDDED[offset + 1]]));
        }
        assert_eq!(expected, EMBEDDED.len());
    }

    /// Exact reviewed Gate 2 tail appended below the frozen `profile.rs`.
    const GATEWAY_CLIENT_TAIL: &str = concat!(
        "\n#[path = \"gateway_client.rs\"]\n",
        "mod gateway_client;\n",
        "pub(crate) use self::gateway_client::{\n",
        "    bootstrap, prepare_gateway_issuer, ChatStreamItem, GatewayChatBody, GatewayChatStream,\n",
        "    GatewayClientError, GatewaySession, InferenceRequestId,\n",
        "};\n",
    );

    #[test]
    fn generated_profile_is_frozen_prefix_plus_exact_reviewed_tail() {
        const COMPOSED: &[u8] = include_bytes!(concat!(
            env!("OUT_DIR"),
            "/kelp-qualification-link/profile.rs"
        ));
        const FROZEN: &[u8] = include_bytes!("profile.rs");

        assert_eq!(FROZEN.len() + GATEWAY_CLIENT_TAIL.len(), COMPOSED.len());
        assert_eq!(&COMPOSED[..FROZEN.len()], FROZEN);
        assert_eq!(&COMPOSED[FROZEN.len()..], GATEWAY_CLIENT_TAIL.as_bytes());
        assert_eq!(
            format!("{:x}", Sha256::digest(COMPOSED)),
            "23b75bf8a1ea4304a306fcb161731c2faa175ebaec4cab54d68e8741cfd55f59"
        );

        // The tail is wiring only: it defines no second gateway origin and no
        // wider visibility. The frozen prefix keeps the single private
        // `GATEWAY_ORIGIN` the child imports through `super::`.
        assert!(!GATEWAY_CLIENT_TAIL.contains("GATEWAY_ORIGIN"));
        let origin_definition = b"const GATEWAY_ORIGIN: &str";
        assert_eq!(
            COMPOSED
                .windows(origin_definition.len())
                .filter(|window| *window == origin_definition)
                .count(),
            1
        );
    }

    #[test]
    fn generated_child_sources_are_byte_identical_copies() {
        assert_eq!(
            include_bytes!(concat!(
                env!("OUT_DIR"),
                "/kelp-qualification-link/profile_issuer.rs"
            ))
            .as_slice(),
            include_bytes!("profile_issuer.rs").as_slice()
        );
        assert_eq!(
            include_bytes!(concat!(
                env!("OUT_DIR"),
                "/kelp-qualification-link/gateway_client.rs"
            ))
            .as_slice(),
            include_bytes!("gateway_client.rs").as_slice()
        );
    }

    #[test]
    fn gateway_client_is_linked_as_a_lexical_child_of_profile() {
        // `type_name` prints the defining module path, so this proves the
        // frozen client compiled as `local_qualification::profile::
        // gateway_client` rather than as a sibling. That nesting is what lets
        // it use `super::GATEWAY_ORIGIN` and `profile`'s private client and
        // `build_request` without widening either.
        assert_eq!(
            std::any::type_name::<crate::local_qualification::profile::GatewaySession>(),
            "kelp_desktop::local_qualification::profile::gateway_client::GatewaySession"
        );
        assert_eq!(
            std::any::type_name::<crate::local_qualification::profile::InferenceRequestId>(),
            "kelp_desktop::local_qualification::profile::gateway_client::InferenceRequestId"
        );

        // The typed linkage is real: the frozen request-id validator and the
        // pure chat-body projector are reachable through the parent re-export.
        let request_id = crate::local_qualification::profile::InferenceRequestId::parse(
            "11111111-2222-4333-8444-555555555555",
        )
        .expect("canonical reviewed request id");
        assert_eq!(request_id.as_str(), "11111111-2222-4333-8444-555555555555");
        assert!(matches!(
            crate::local_qualification::profile::GatewayChatBody::from_provider_request(b"{"),
            Err(crate::local_qualification::profile::GatewayClientError::ChatBody)
        ));

        // The independently reviewed request-head parser is linked inertly.
        assert_eq!(
            crate::local_qualification::bridge_request::MAX_HEAD_BYTES,
            8 * 1024
        );
    }

    #[test]
    fn gateway_linkage_exposes_the_reviewed_typed_entry_points() {
        // The re-exported async entry point is the frozen child's function
        // item, not a wrapper: `type_name_of_val` prints its defining path. It
        // is never called here, so no issuer or gateway I/O happens.
        assert_eq!(
            std::any::type_name_of_val(
                &crate::local_qualification::profile::prepare_gateway_issuer
            ),
            "kelp_desktop::local_qualification::profile::gateway_client::prepare_gateway_issuer"
        );

        // `ProviderSecret::matches` takes the parser's raw byte slice, and a
        // minted secret is an owned value rather than a process-static borrow.
        let secret: crate::local_qualification::ProviderSecret =
            crate::local_qualification::mint_provider_secret().expect("system entropy");
        assert!(secret.matches(secret.expose_hex().as_bytes()));
    }
}
