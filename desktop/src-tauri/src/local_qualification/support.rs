//! Inert identifier, secret, and build-artifact primitives for the local
//! qualification bridge.
//!
//! This module only materialises values the next reviewed bridge slice needs;
//! nothing here is called by ordinary setup, startup, admission, or the
//! runtime. It performs no network, file, environment, clock, log, or
//! persistence access:
//!
//! * [`mint_inference_operation_id`] and [`mint_revocation_operation`] draw 16
//!   bytes from the pinned `ring` system CSPRNG and render exactly canonical
//!   lowercase RFC 4122 UUIDv4. Each result is validated by the frozen
//!   `gateway_wire::GatewayGeneration` canonical-UUIDv4 predicate and returned
//!   as a distinct [`OperationId`], so a caller receives a checked operation
//!   value rather than an arbitrary string. Neither function can mint a
//!   `gateway_wire::AccountId`: accounts stay server-issued.
//! * [`ProviderSecret`] is 32 random bytes rendered as exactly 64 lowercase
//!   hex characters, minted fresh for every bridge launch through
//!   [`mint_provider_secret`] and owned by that launch. Nothing caches it in
//!   this module, so dropping the owned value when the launch ends zeroizes the
//!   rendered hex. It has no `Debug`, `Display`, or `Clone`, and
//!   [`ProviderSecret::matches`] compares exactly 64 candidate bytes from the
//!   reviewed request parser with the vetted `subtle::ConstantTimeEq`
//!   implementation.
//! * [`embedded_profile`] is the only runtime access to the build-pinned
//!   profile: the bytes reach the module solely through the lexical
//!   `include_bytes!` of the authenticated `OUT_DIR` artifact below, are parsed
//!   once behind a `OnceLock`, and are shared as an `Arc`. Parse refusals are
//!   the fixed, payload-free [`ProfileError`] labels.
//!
//! No bearer, access token, gateway generation, or account identifier is
//! accepted or returned by any function here. Errors carry no secret bytes,
//! identifiers, environment values, or paths.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::{Arc, OnceLock};

use ring::rand::{SecureRandom, SystemRandom};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::local_qualification::gateway_wire::GatewayGeneration;
use crate::local_qualification::profile::{ProfileError, QualificationProfile};

/// Exact number of random bytes in one [`ProviderSecret`].
const PROVIDER_SECRET_BYTES: usize = 32;
/// Exact rendered width of one [`ProviderSecret`]: two hex digits per byte.
const PROVIDER_SECRET_HEX_CHARS: usize = PROVIDER_SECRET_BYTES * 2;
/// Exact rendered width of one canonical UUID.
const UUID4_CHARS: usize = 36;
/// Lowercase hexadecimal alphabet shared by every renderer here.
const HEX: [u8; 16] = *b"0123456789abcdef";

/// Fixed, payload-free refusal for the support primitives.
///
/// No variant carries entropy, a rendered identifier, a secret byte, a path, or
/// an environment value, and the derived `Debug` cannot render any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SupportError {
    /// The pinned system CSPRNG refused to produce entropy.
    EntropyUnavailable,
    /// A self-rendered identifier failed the frozen canonical-UUIDv4 parser.
    ///
    /// Unreachable for the renderer in this module; kept as a fixed refusal
    /// instead of a panic so a future rendering change cannot silently publish
    /// a non-canonical role value.
    NonCanonicalIdentifier,
}

impl SupportError {
    /// Stable, non-secret code suitable for logs.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::EntropyUnavailable => "qualification_entropy_unavailable",
            Self::NonCanonicalIdentifier => "qualification_identifier_not_canonical",
        }
    }
}

impl fmt::Display for SupportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for SupportError {}

/// One caller-minted, canonical operation identifier.
///
/// This is the inference `Idempotency-Key` and the self-revocation
/// `operation_id` role, never an account, gateway generation, or bearer. The
/// only constructor is the private validated path in this module; `Debug`
/// renders no identifier value.
pub(crate) struct OperationId(String);

impl OperationId {
    /// The exact accepted spelling.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for OperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OperationId(..)")
    }
}

/// Fill 16 bytes from the pinned system CSPRNG.
fn random_uuid4_bytes() -> Result<[u8; 16], SupportError> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| SupportError::EntropyUnavailable)?;
    Ok(bytes)
}

/// Render 16 entropy bytes as canonical lowercase RFC 4122 UUIDv4.
///
/// The version nibble is forced to `4` and the variant bits to RFC 4122
/// `10xx`. Input is mutated only in this function's local copy.
fn format_uuid4(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    let mut rendered = String::with_capacity(UUID4_CHARS);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            rendered.push('-');
        }
        rendered.push(char::from(HEX[usize::from(byte >> 4)]));
        rendered.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    rendered
}

/// Reject any self-rendered value the frozen canonical-UUIDv4 predicate
/// refuses.
///
/// This is the same predicate `gateway_client::InferenceRequestId` and
/// `gateway_wire::RevocationOperation` delegate to; reusing it here keeps one
/// definition of canonical.
fn validated_operation_id(rendered: String) -> Result<OperationId, SupportError> {
    GatewayGeneration::parse(&rendered).map_err(|_error| SupportError::NonCanonicalIdentifier)?;
    Ok(OperationId(rendered))
}

/// Mint one canonical operation identifier from system entropy.
fn random_operation_id() -> Result<OperationId, SupportError> {
    validated_operation_id(format_uuid4(random_uuid4_bytes()?))
}

/// Mint the caller-side inference request identifier.
///
/// The bridge parses the exact spelling into the frozen
/// `gateway_client::InferenceRequestId` for the `Idempotency-Key`. This is a
/// request identifier, never an account, generation, or bearer.
pub(crate) fn mint_inference_operation_id() -> Result<OperationId, SupportError> {
    random_operation_id()
}

/// Mint the caller-side self-revocation operation identifier.
///
/// Deliberately a distinct name from the inference role and from the
/// server-issued gateway generation, so a call site cannot silently substitute
/// one for the other.
pub(crate) fn mint_revocation_operation() -> Result<OperationId, SupportError> {
    random_operation_id()
}

/// One per-launch provider capability rendered as 64 lowercase hex characters.
///
/// The buffer is zeroized on drop. There is no `Debug`, `Display`, or `Clone`,
/// so the secret cannot be formatted, copied implicitly, or surfaced in
/// diagnostics; [`ProviderSecret::expose_hex`] is the one explicit handoff
/// point for a caller that must pass it to the local sidecar.
pub(crate) struct ProviderSecret {
    hex: Zeroizing<String>,
}

impl ProviderSecret {
    /// Render 32 entropy bytes as exactly 64 lowercase hex characters.
    fn from_entropy(entropy: &[u8; PROVIDER_SECRET_BYTES]) -> Self {
        let mut hex = String::with_capacity(PROVIDER_SECRET_HEX_CHARS);
        for byte in entropy {
            hex.push(char::from(HEX[usize::from(byte >> 4)]));
            hex.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        Self {
            hex: Zeroizing::new(hex),
        }
    }

    /// Generate one fresh secret from the pinned system CSPRNG.
    ///
    /// The intermediate entropy buffer is zeroized on drop as well.
    pub(crate) fn generate() -> Result<Self, SupportError> {
        let mut entropy = Zeroizing::new([0u8; PROVIDER_SECRET_BYTES]);
        SystemRandom::new()
            .fill(entropy.as_mut_slice())
            .map_err(|_| SupportError::EntropyUnavailable)?;
        Ok(Self::from_entropy(&entropy))
    }

    /// The exact canonical 64-character lowercase hex spelling.
    ///
    /// This is the only way to read the secret. Callers must hand it directly
    /// to the sidecar and never log, display, or persist it.
    pub(crate) fn expose_hex(&self) -> &str {
        self.hex.as_str()
    }

    /// Compare one candidate spelling against the full secret.
    ///
    /// The candidate is the raw credential bytes from the reviewed loopback
    /// request parser, never a re-rendered or caller-formatted string. It must
    /// be exactly 64 bytes; only that length is observable from the comparison.
    /// After the fixed-width length check, all 64 bytes are compared with
    /// [`subtle::ConstantTimeEq`], so a matching prefix does not short-circuit
    /// and no per-byte timing is published.
    pub(crate) fn matches(&self, candidate: &[u8]) -> bool {
        if candidate.len() != PROVIDER_SECRET_HEX_CHARS {
            return false;
        }
        self.hex.as_bytes().ct_eq(candidate).into()
    }
}

/// Mint one fresh provider secret owned by exactly one bridge launch.
///
/// Every call draws 32 new bytes from the pinned system CSPRNG. There is no
/// process-static cache and no `'static` borrow: a caller receives an owned
/// [`ProviderSecret`] and dropping it at the end of that launch zeroizes the
/// rendered hex. An entropy refusal is returned to the caller instead of being
/// cached, so a later launch retries rather than inheriting a stale failure.
pub(crate) fn mint_provider_secret() -> Result<ProviderSecret, SupportError> {
    ProviderSecret::generate()
}

/// The authenticated build-profile artifact.
///
/// This lexical `include_bytes!` of Cargo's private `OUT_DIR` is the only way
/// the pinned bytes reach the binary; there is no runtime path, environment
/// variable, or file read.
const EMBEDDED_PROFILE_BYTES: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/kelp-qualification-profile.bin"));

/// Parsed profile cache. `ProfileError` is `Copy`, so refusals stay the fixed
/// labels and are replayed for later callers instead of reparsing.
static EMBEDDED_PROFILE: OnceLock<Result<Arc<QualificationProfile>, ProfileError>> =
    OnceLock::new();

/// Parse the authenticated build artifact once and share it.
///
/// `QualificationProfile` owns the dedicated pinned `reqwest` client, so the
/// `Arc` is the unit shared with a later bridge. Parsing happens exactly once;
/// success and refusal are both cached. Refusals are the typed, payload-free
/// [`ProfileError`] values (`invalid_profile_magic`, `invalid_profile_length`,
/// and so on) and carry no artifact bytes.
pub(crate) fn embedded_profile() -> Result<Arc<QualificationProfile>, ProfileError> {
    match EMBEDDED_PROFILE
        .get_or_init(|| QualificationProfile::from_bytes(EMBEDDED_PROFILE_BYTES).map(Arc::new))
    {
        Ok(profile) => Ok(Arc::clone(profile)),
        Err(error) => Err(*error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_qualification::gateway_wire::RevocationOperation;

    #[test]
    fn fixed_entropy_renders_canonical_lowercase_uuid4() {
        let rendered = format_uuid4([0x00; 16]);
        assert_eq!(rendered, "00000000-0000-4000-8000-000000000000");
        assert_eq!(rendered.len(), UUID4_CHARS);
        assert!(rendered
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f') || byte == b'-'));
        assert_eq!(rendered.as_bytes()[14], b'4');
        assert!(matches!(rendered.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn uuid4_entropy_is_version_and_variant_masked() {
        assert_eq!(
            format_uuid4([0xff; 16]),
            "ffffffff-ffff-4fff-bfff-ffffffffffff"
        );
    }

    #[test]
    fn fixed_entropy_validates_through_every_frozen_identifier_role() {
        let rendered = format_uuid4([0x12; 16]);
        assert_eq!(
            validated_operation_id(rendered.clone())
                .expect("canonical operation")
                .as_str(),
            rendered
        );
        assert_eq!(
            GatewayGeneration::parse(&rendered)
                .expect("frozen generation predicate")
                .as_str(),
            rendered
        );
        assert_eq!(
            RevocationOperation::parse(&rendered)
                .expect("frozen revoke predicate")
                .as_str(),
            rendered
        );
    }

    #[test]
    fn frozen_predicates_refuse_non_canonical_candidates() {
        for raw in [
            "",
            "00000000000040008000000000000000",
            "00000000-0000-4000-8000-00000000000",
            "00000000-0000-4000-8000-0000000000000",
            "00000000-0000-4000-8000-00000000000g",
            "00000000-0000-5000-8000-000000000000",
            "00000000-0000-4000-c000-000000000000",
            "00000000-0000-4000-8000-00000000000E",
            "{00000000-0000-4000-8000-000000000000}",
            "urn:uuid:00000000-0000-4000-8000-000000000000",
        ] {
            assert!(
                GatewayGeneration::parse(raw).is_err(),
                "generation accepted {raw:?}"
            );
            assert!(
                RevocationOperation::parse(raw).is_err(),
                "revoke accepted {raw:?}"
            );
            assert!(
                validated_operation_id(raw.to_owned()).is_err(),
                "operation accepted {raw:?}"
            );
        }
    }

    #[test]
    fn minted_identifiers_are_canonical_and_role_separated() {
        let inference = mint_inference_operation_id().expect("system entropy");
        let revoke = mint_revocation_operation().expect("system entropy");

        assert_eq!(inference.as_str().len(), UUID4_CHARS);
        assert_eq!(revoke.as_str().len(), UUID4_CHARS);
        assert_ne!(inference.as_str(), revoke.as_str());
        assert_eq!(format!("{inference:?}"), "OperationId(..)");
        assert_eq!(
            GatewayGeneration::parse(inference.as_str())
                .expect("minted inference re-parses")
                .as_str(),
            inference.as_str()
        );
        assert_eq!(
            RevocationOperation::parse(revoke.as_str())
                .expect("minted revoke re-parses")
                .as_str(),
            revoke.as_str()
        );
    }

    #[test]
    fn provider_secret_renders_exact_lowercase_hex_width() {
        let zero = ProviderSecret::from_entropy(&[0x00; PROVIDER_SECRET_BYTES]);
        assert_eq!(zero.expose_hex(), "0".repeat(PROVIDER_SECRET_HEX_CHARS));

        let ones = ProviderSecret::from_entropy(&[0xff; PROVIDER_SECRET_BYTES]);
        assert_eq!(ones.expose_hex(), "f".repeat(PROVIDER_SECRET_HEX_CHARS));
        assert_eq!(ones.expose_hex().len(), PROVIDER_SECRET_HEX_CHARS);
        assert!(ones
            .expose_hex()
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')));
    }

    #[test]
    fn provider_secret_matches_only_the_full_exact_width() {
        let secret = ProviderSecret::from_entropy(&[0xab; PROVIDER_SECRET_BYTES]);
        let exact = "ab".repeat(PROVIDER_SECRET_BYTES);
        assert!(secret.matches(exact.as_bytes()));

        let mut last_digit = exact.clone();
        last_digit.replace_range(63..64, "c");
        assert!(!secret.matches(last_digit.as_bytes()));

        let mut first_digit = exact.clone();
        first_digit.replace_range(0..1, "0");
        assert!(!secret.matches(first_digit.as_bytes()));

        assert!(!secret.matches("ab".repeat(PROVIDER_SECRET_BYTES - 1).as_bytes()));
        assert!(!secret.matches("ab".repeat(PROVIDER_SECRET_BYTES + 1).as_bytes()));
        assert!(!secret.matches("AB".repeat(PROVIDER_SECRET_BYTES).as_bytes()));
        assert!(!secret.matches(b""));
        // A 64-byte candidate that is not the secret is refused in full.
        assert!(!secret.matches(&[0u8; PROVIDER_SECRET_HEX_CHARS]));
    }

    #[test]
    fn every_launch_mints_a_distinct_owned_provider_secret() {
        // Regression: a process-static `OnceLock` handed every bridge launch
        // the same `&'static` secret, so a finished launch could never zeroize
        // its credential and a later launch inherited it.
        let first = mint_provider_secret().expect("system entropy");
        let second = mint_provider_secret().expect("system entropy");

        assert_eq!(first.expose_hex().len(), PROVIDER_SECRET_HEX_CHARS);
        assert_eq!(second.expose_hex().len(), PROVIDER_SECRET_HEX_CHARS);
        assert_ne!(first.expose_hex(), second.expose_hex());
        // Each value owns its own zeroizing buffer; neither aliases the other.
        assert!(!std::ptr::eq(&first, &second));
    }

    #[test]
    fn embedded_profile_is_parsed_once_and_shared() {
        let first = embedded_profile().expect("synthetic build artifact parses");
        let second = embedded_profile().expect("cached profile");
        assert!(Arc::ptr_eq(&first, &second));

        let _: &qualification_token_profile::PinnedSigningKey = first.signing_key();
    }

    #[test]
    fn profile_refusals_stay_fixed_payload_free_labels() {
        for (error, expected) in [
            (ProfileError::InvalidMagic, "invalid_profile_magic"),
            (ProfileError::InvalidLength, "invalid_profile_length"),
            (
                ProfileError::InvalidCertificate,
                "invalid_profile_certificate",
            ),
            (ProfileError::InvalidKid, "invalid_profile_kid"),
            (ProfileError::InvalidModulus, "invalid_profile_modulus"),
            (ProfileError::InvalidExponent, "invalid_profile_exponent"),
            (ProfileError::InvalidEndpoint, "invalid_profile_endpoint"),
            (ProfileError::InvalidClient, "invalid_profile_client"),
        ] {
            assert_eq!(error.code(), expected);
        }
    }

    #[test]
    fn support_errors_stay_fixed_payload_free_labels() {
        assert_eq!(
            SupportError::EntropyUnavailable.code(),
            "qualification_entropy_unavailable"
        );
        assert_eq!(
            SupportError::NonCanonicalIdentifier.code(),
            "qualification_identifier_not_canonical"
        );
        assert_eq!(
            format!("{:?}", SupportError::EntropyUnavailable),
            "EntropyUnavailable"
        );
    }
}
