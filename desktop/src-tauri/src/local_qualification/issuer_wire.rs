//! Pure validation of the three issuer wire documents for the local
//! qualification slice.
//!
//! This module is a parser, not an authority. It accepts caller-supplied bytes
//! and either refuses them with a fixed, payload-free error or returns the
//! minimum non-secret values a later exchange step needs. It performs no I/O:
//! no request, socket, TLS handshake, browser launch, callback, token POST,
//! JWKS fetch, DNS lookup, clock read, file read, environment read, logging or
//! persistence. It never decides identity, never grants anything, and never
//! returns or trusts a URL: [`check_discovery`] returns `()` and every endpoint
//! it accepts is one of the compile-time constants below.
//!
//! # Documents
//!
//! * [`check_discovery`] validates the frozen OIDC discovery document
//!   (contract §2.1): the exact issuer, the exact authorization, token, JWKS
//!   and IdP-logout endpoints, the authorization-code response type, the
//!   `authorization_code` grant, PKCE `S256`, advertised RS256 ID-token signing
//!   and literal RFC 9207 `iss` response support (`true`, not `"true"` or `1`).
//!   These are exactly the fields the frozen research probe
//!   `keycloak-google-preview/qualification_interop.py` validates, plus the
//!   advertised RS256 ID-token signing algorithm that contract §4.1 requires.
//! * [`parse_eligible_jwks`] validates the pinned `jwks_uri` document and
//!   yields the one eligible public RSA RS256 candidate as canonical unsigned
//!   big-endian minimal `(kid, n, e)` bytes. A caller must still compare all
//!   three exactly against its reviewed build pin before any sign-in; this
//!   module never selects a key by a token's `kid`, never treats `x5c`/`x5u`/
//!   `x5t` as a trust root, and refuses ambiguity instead of choosing.
//! * [`parse_token_response`] validates the authorization-code token response
//!   envelope and returns the ID and access tokens in [`Zeroizing`] strings for
//!   a future verifier. It requires distinct, bounded, compact-JWS-shaped ASCII
//!   values and an exact `token_type` of `Bearer`; it rejects any
//!   `refresh_token` member (including `null`) and any non-zero
//!   `refresh_expires_in`. It does not verify signatures, claims, nonce or
//!   expiry, and it never treats response metadata as authority.
//!
//! # Wire hardening
//!
//! Every entry point refuses inputs larger than [`MAX_WIRE_BYTES`] and parses
//! strict RFC 8259 JSON that must be one UTF-8 object, optionally surrounded
//! by JSON whitespace.
//! A duplicate member name is refused at any nesting level, including inside
//! members these validators ignore, because a later consumer could interpret
//! the other value. Depth, member counts, array items, member-name length and
//! string length are all bounded. No error, `Display` or `Debug` output carries
//! input bytes, URLs, identifiers, claims or key material.
//!
//! # Out of scope
//!
//! Actual HTTPS transport, TLS root validation, nonce/one-time-state
//! consumption, RS256 signature verification, claim validation, token
//! lifetime authority, account/session installation and any refresh flow
//! remain with the caller. Positive unit tests below use synthetic, explicitly
//! non-secret documents; no request is sent and no credential is produced.

#![forbid(unsafe_code)]

use std::fmt;

use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, Engine, GeneralPurpose, GeneralPurposeConfig};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use zeroize::Zeroizing;

/// Pinned qualification issuer (exact, no trailing-slash drift).
pub(crate) const ISSUER: &str = "https://kelp-issuer.test:18443/realms/kelp-preview-qualification";
/// Exact authorization endpoint advertised below the pinned issuer.
pub(crate) const AUTHORIZATION_ENDPOINT: &str =
    "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/protocol/openid-connect/auth";
/// Exact token endpoint advertised below the pinned issuer.
pub(crate) const TOKEN_ENDPOINT: &str =
    "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/protocol/openid-connect/token";
/// Exact JWKS endpoint advertised below the pinned issuer.
pub(crate) const JWKS_URI: &str =
    "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/protocol/openid-connect/certs";
/// Exact IdP SSO logout endpoint. It is validated as discovery metadata only
/// and is never used as gateway revocation.
pub(crate) const END_SESSION_ENDPOINT: &str =
    "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/protocol/openid-connect/logout";

/// Hard upper bound for one wire document.
pub(crate) const MAX_WIRE_BYTES: usize = 64 * 1024;
/// Maximum accepted JSON nesting below the root value.
const MAX_JSON_DEPTH: usize = 8;
/// Maximum accepted members in one JSON object.
const MAX_OBJECT_MEMBERS: usize = 64;
/// Maximum accepted items in one JSON array.
const MAX_ARRAY_ITEMS: usize = 64;
/// Maximum accepted JSON member-name length.
const MAX_MEMBER_NAME_BYTES: usize = 64;
/// Maximum accepted JSON string value length.
///
/// Kept above [`MAX_TOKEN_BYTES`] so an oversized token is refused by its own
/// class rather than by the generic string bound.
const MAX_STRING_BYTES: usize = 32 * 1024;
/// Maximum accepted JWKS entries. The frozen profile expects exactly one.
const MAX_KEYS: usize = 16;
/// Maximum accepted `kid` length, matching the reviewed key validator.
const MAX_KID_BYTES: usize = 256;
/// Smallest accepted RSA modulus, matching `ring`'s 2048-bit floor.
const MIN_MODULUS_BYTES: usize = 256;
/// Largest accepted RSA modulus, matching `ring`'s 8192-bit ceiling.
const MAX_MODULUS_BYTES: usize = 1024;
/// Smallest accepted RSA modulus size in bits.
const MIN_RSA_BITS: usize = 2_048;
/// Largest accepted RSA modulus size in bits.
const MAX_RSA_BITS: usize = 8_192;
/// Largest accepted RSA exponent encoding (`2^32 - 1`).
const MAX_EXPONENT_BYTES: usize = 4;
/// Maximum accepted compact JWS length in bytes (ASCII).
const MAX_TOKEN_BYTES: usize = 16_384;

/// RSA private or multi-prime JWK members that must never appear.
const PRIVATE_KEY_MEMBERS: [&str; 8] = ["d", "p", "q", "dp", "dq", "qi", "oth", "k"];

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free refusal for one issuer wire document.
///
/// No variant carries input bytes, member values, URLs, identifiers, claims or
/// key material, and neither `Display` nor `Debug` renders any.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IssuerWireError {
    /// The input exceeds [`MAX_WIRE_BYTES`].
    InputTooLarge,
    /// The input is not one strict JSON UTF-8 document within the bounds, or
    /// the root value is not an object.
    MalformedJson,
    /// A JSON object repeated a member name at some nesting level.
    DuplicateMember,
    /// The discovery `issuer` is not the exact pinned issuer.
    InvalidDiscoveryIssuer,
    /// A discovery endpoint is not its exact pinned URL.
    InvalidDiscoveryEndpoint,
    /// Discovery does not advertise the code response type, the
    /// authorization-code grant, PKCE S256, or RS256 ID-token signing.
    UnsupportedDiscoveryFlow,
    /// Discovery does not advertise literal RFC 9207 `iss` support.
    MissingIssuerParameter,
    /// The JWKS document has no usable `keys` array or entry.
    MalformedJwks,
    /// Some JWKS entry contains RSA private or multi-prime material.
    PrivateKeyMaterial,
    /// A JWKS entry carries a key attribute this profile cannot accept
    /// (`kty`, `use`, `alg`, a `key_ops` set other than verify-only, or a
    /// malformed `kid`).
    UnsupportedKey,
    /// An otherwise eligible key's `kid`, modulus or exponent is malformed or
    /// outside the reviewed RSA bounds.
    InvalidKeyComponent,
    /// Zero or more than one eligible key, or a repeated `kid`.
    AmbiguousKey,
    /// The token response is not the expected closed envelope, or a token is
    /// missing, oversized, non-ASCII or not compact-JWS-shaped.
    MalformedTokenResponse,
    /// The token response is an OAuth error document rather than a grant.
    TokenErrorResponse,
    /// The token response contains a `refresh_token` member.
    RefreshTokenPresent,
    /// The token response contains a non-zero or non-integer
    /// `refresh_expires_in`.
    RefreshMetadataPresent,
    /// `token_type` is absent or is not exactly `Bearer`.
    UnsupportedTokenType,
    /// The ID and access tokens are byte-identical.
    TokenClassConflict,
}

impl IssuerWireError {
    /// Stable, non-secret code suitable for logs or transport.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::InputTooLarge => "input_too_large",
            Self::MalformedJson => "malformed_json",
            Self::DuplicateMember => "duplicate_member",
            Self::InvalidDiscoveryIssuer => "invalid_discovery_issuer",
            Self::InvalidDiscoveryEndpoint => "invalid_discovery_endpoint",
            Self::UnsupportedDiscoveryFlow => "unsupported_discovery_flow",
            Self::MissingIssuerParameter => "missing_issuer_parameter",
            Self::MalformedJwks => "malformed_jwks",
            Self::PrivateKeyMaterial => "private_key_material",
            Self::UnsupportedKey => "unsupported_key",
            Self::InvalidKeyComponent => "invalid_key_component",
            Self::AmbiguousKey => "ambiguous_key",
            Self::MalformedTokenResponse => "malformed_token_response",
            Self::TokenErrorResponse => "token_error_response",
            Self::RefreshTokenPresent => "refresh_token_present",
            Self::RefreshMetadataPresent => "refresh_metadata_present",
            Self::UnsupportedTokenType => "unsupported_token_type",
            Self::TokenClassConflict => "token_class_conflict",
        }
    }
}

impl fmt::Display for IssuerWireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for IssuerWireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "IssuerWireError({})", self.code())
    }
}

impl std::error::Error for IssuerWireError {}

// ---------------------------------------------------------------------------
// Bounded, duplicate-aware JSON
// ---------------------------------------------------------------------------

/// Minimal JSON tree that records duplicate object members instead of silently
/// collapsing them. Unknown members are retained only so bounds can be checked.
enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(Zeroizing<String>),
    Array(Vec<Json>),
    Object {
        members: Vec<(String, Json)>,
        duplicate: bool,
    },
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonVisitor)
    }
}

struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = Json;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a bounded JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Json::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Json::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Json::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Json::Number(serde_json::Number::from(value)))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Json::Number(serde_json::Number::from(value)))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        serde_json::Number::from_f64(value)
            .map(Json::Number)
            .ok_or_else(|| E::custom("non-finite JSON number"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Json::String(Zeroizing::new(value.to_owned())))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Json::String(Zeroizing::new(value)))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<Json>()? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut members: Vec<(String, Json)> = Vec::new();
        let mut duplicate = false;
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value::<Json>()?;
            if members.iter().any(|(name, _)| name == &key) {
                duplicate = true;
            } else {
                members.push((key, value));
            }
        }
        Ok(Json::Object { members, duplicate })
    }
}

fn check_bounds(value: &Json, depth: usize) -> Result<(), IssuerWireError> {
    if depth > MAX_JSON_DEPTH {
        return Err(IssuerWireError::MalformedJson);
    }
    match value {
        Json::Null | Json::Bool(_) | Json::Number(_) => Ok(()),
        Json::String(text) => {
            if text.len() > MAX_STRING_BYTES {
                Err(IssuerWireError::MalformedJson)
            } else {
                Ok(())
            }
        }
        Json::Array(items) => {
            if items.len() > MAX_ARRAY_ITEMS {
                return Err(IssuerWireError::MalformedJson);
            }
            for item in items {
                check_bounds(item, depth + 1)?;
            }
            Ok(())
        }
        Json::Object { members, duplicate } => {
            if *duplicate {
                return Err(IssuerWireError::DuplicateMember);
            }
            if members.len() > MAX_OBJECT_MEMBERS {
                return Err(IssuerWireError::MalformedJson);
            }
            for (name, member) in members {
                if name.is_empty() || name.len() > MAX_MEMBER_NAME_BYTES {
                    return Err(IssuerWireError::MalformedJson);
                }
                check_bounds(member, depth + 1)?;
            }
            Ok(())
        }
    }
}

/// Bound, parse and require one strict JSON object root.
fn parse_root_object(bytes: &[u8]) -> Result<Vec<(String, Json)>, IssuerWireError> {
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(IssuerWireError::InputTooLarge);
    }
    let value: Json = serde_json::from_slice(bytes).map_err(|_| IssuerWireError::MalformedJson)?;
    check_bounds(&value, 0)?;
    match value {
        Json::Object { members, duplicate } => {
            if duplicate {
                Err(IssuerWireError::DuplicateMember)
            } else {
                Ok(members)
            }
        }
        _ => Err(IssuerWireError::MalformedJson),
    }
}

fn member<'a>(members: &'a [(String, Json)], name: &str) -> Option<&'a Json> {
    members
        .iter()
        .find(|(member_name, _)| member_name == name)
        .map(|(_, value)| value)
}

fn require_exact_string(
    members: &[(String, Json)],
    name: &str,
    expected: &str,
    error: IssuerWireError,
) -> Result<(), IssuerWireError> {
    match member(members, name) {
        Some(Json::String(value)) if value.as_str() == expected => Ok(()),
        _ => Err(error),
    }
}

/// Require a non-empty string array that contains `expected`.
fn require_advertised(
    members: &[(String, Json)],
    name: &str,
    expected: &str,
    error: IssuerWireError,
) -> Result<(), IssuerWireError> {
    let items = match member(members, name) {
        Some(Json::Array(items)) if !items.is_empty() => items,
        _ => return Err(error),
    };
    let mut found = false;
    for item in items {
        match item {
            Json::String(value) if value.as_str() == expected => found = true,
            Json::String(_) => {}
            _ => return Err(error),
        }
    }
    if found {
        Ok(())
    } else {
        Err(error)
    }
}

// ---------------------------------------------------------------------------
// Strict canonical unpadded base64url
// ---------------------------------------------------------------------------

fn is_base64url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

/// Decode one strict, canonical, unpadded base64url value.
///
/// The alphabet is exactly `A-Z a-z 0-9 - _`; padding, whitespace, `+`/`/`,
/// empty input, a one-mod-four length and non-zero trailing bits are refused.
/// The decoded value must re-encode to exactly the input, so no alternate
/// encoding passes.
fn base64url_decode(
    value: &str,
    max_bytes: usize,
    error: IssuerWireError,
) -> Result<Vec<u8>, IssuerWireError> {
    if value.is_empty() || !value.bytes().all(is_base64url_byte) || value.len() % 4 == 1 {
        return Err(error);
    }
    let engine = GeneralPurpose::new(
        &URL_SAFE,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_padding_mode(DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(false),
    );
    let decoded = engine.decode(value).map_err(|_| error)?;
    if decoded.len() > max_bytes {
        return Err(error);
    }
    if engine.encode(&decoded) != value {
        return Err(error);
    }
    Ok(decoded)
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Validate the exact pinned discovery document and return nothing.
///
/// A URL is never returned or retained: the caller cannot obtain an endpoint
/// from this function, and every accepted endpoint is one of the constants in
/// this module. Only an all-or-nothing `()` result crosses the boundary.
pub(crate) fn check_discovery(document: &[u8]) -> Result<(), IssuerWireError> {
    let members = parse_root_object(document)?;

    require_exact_string(
        &members,
        "issuer",
        ISSUER,
        IssuerWireError::InvalidDiscoveryIssuer,
    )?;
    for (name, expected) in [
        ("authorization_endpoint", AUTHORIZATION_ENDPOINT),
        ("token_endpoint", TOKEN_ENDPOINT),
        ("jwks_uri", JWKS_URI),
        ("end_session_endpoint", END_SESSION_ENDPOINT),
    ] {
        require_exact_string(
            &members,
            name,
            expected,
            IssuerWireError::InvalidDiscoveryEndpoint,
        )?;
    }

    for (name, expected) in [
        ("response_types_supported", "code"),
        ("grant_types_supported", "authorization_code"),
        ("code_challenge_methods_supported", "S256"),
        ("id_token_signing_alg_values_supported", "RS256"),
    ] {
        require_advertised(
            &members,
            name,
            expected,
            IssuerWireError::UnsupportedDiscoveryFlow,
        )?;
    }

    match member(&members, "authorization_response_iss_parameter_supported") {
        Some(Json::Bool(true)) => Ok(()),
        _ => Err(IssuerWireError::MissingIssuerParameter),
    }
}

// ---------------------------------------------------------------------------
// JWKS
// ---------------------------------------------------------------------------

/// One eligible, non-secret public RSA RS256 verification candidate.
///
/// The values are canonical unsigned big-endian minimal bytes, exactly as the
/// build-profile blob stores them. This is a candidate, not trust: the caller
/// must compare `kid`, modulus and exponent exactly against its reviewed pin
/// before sign-in. Deliberately no `Debug`, `Clone`, `Copy` or `Serialize`.
pub(crate) struct EligibleKey {
    kid: String,
    modulus: Vec<u8>,
    exponent: Vec<u8>,
}

impl EligibleKey {
    /// Bounded printable-ASCII key identifier advertised by the JWKS.
    pub(crate) fn kid(&self) -> &str {
        &self.kid
    }

    /// Canonical unsigned big-endian minimal RSA modulus.
    pub(crate) fn modulus(&self) -> &[u8] {
        &self.modulus
    }

    /// Canonical unsigned big-endian minimal RSA exponent.
    pub(crate) fn exponent(&self) -> &[u8] {
        &self.exponent
    }
}

/// Validate the pinned JWKS document and yield exactly one eligible public key.
///
/// Eligibility mirrors the frozen profile: `kty` must be `RSA`; `use` absent or
/// `sig`; `alg` absent or `RS256`; `key_ops`, when present, exactly
/// verify-only; `kid` present and well formed. A document with zero or several
/// eligible entries, or with a repeated `kid`, is refused as ambiguous. The
/// selection never consults a token `kid`.
pub(crate) fn parse_eligible_jwks(document: &[u8]) -> Result<EligibleKey, IssuerWireError> {
    let members = parse_root_object(document)?;
    let keys = match member(&members, "keys") {
        Some(Json::Array(items)) => items,
        _ => return Err(IssuerWireError::MalformedJwks),
    };
    if keys.len() > MAX_KEYS {
        return Err(IssuerWireError::MalformedJwks);
    }
    if keys.is_empty() {
        return Err(IssuerWireError::AmbiguousKey);
    }
    // A JWK Set object carries `keys`; private key components at the root
    // are refused as well so no private material can hide outside an entry.
    if PRIVATE_KEY_MEMBERS
        .iter()
        .any(|name| member(&members, name).is_some())
    {
        return Err(IssuerWireError::PrivateKeyMaterial);
    }

    let mut eligible: Option<EligibleKey> = None;
    let mut kids: Vec<&str> = Vec::new();

    for entry in keys {
        let entry_members = match entry {
            Json::Object { members, .. } => members.as_slice(),
            _ => return Err(IssuerWireError::MalformedJwks),
        };

        if PRIVATE_KEY_MEMBERS
            .iter()
            .any(|name| member(entry_members, name).is_some())
        {
            return Err(IssuerWireError::PrivateKeyMaterial);
        }

        let kid = match member(entry_members, "kid") {
            Some(Json::String(value)) => {
                if !valid_kid(value) {
                    return Err(IssuerWireError::UnsupportedKey);
                }
                Some(value.as_str())
            }
            Some(_) => return Err(IssuerWireError::UnsupportedKey),
            None => None,
        };
        if let Some(kid) = kid {
            if kids.contains(&kid) {
                return Err(IssuerWireError::AmbiguousKey);
            }
            kids.push(kid);
        }

        let is_rsa = matches!(
            member(entry_members, "kty"), Some(Json::String(value)) if value.as_str() == "RSA"
        );
        if matches!(member(entry_members, "kty"), Some(Json::String(value)) if value.as_str() == "oct")
        {
            return Err(IssuerWireError::PrivateKeyMaterial);
        }
        let use_ok = match member(entry_members, "use") {
            None => true,
            Some(Json::String(value)) => value.as_str() == "sig",
            Some(_) => false,
        };
        let alg_ok = match member(entry_members, "alg") {
            None => true,
            Some(Json::String(value)) => value.as_str() == "RS256",
            Some(_) => false,
        };
        if !(is_rsa && use_ok && alg_ok) {
            continue;
        }

        // Other public keys can advertise their own operations. Only the
        // potential signer must be usable solely for verification.
        if let Some(value) = member(entry_members, "key_ops") {
            require_verify_only(value)?;
        }
        let kid = kid.ok_or(IssuerWireError::InvalidKeyComponent)?;
        let modulus = key_component(entry_members, "n", MAX_MODULUS_BYTES)?;
        validate_modulus(&modulus)?;
        let exponent = key_component(entry_members, "e", MAX_EXPONENT_BYTES)?;
        validate_exponent(&exponent)?;

        if eligible.is_some() {
            return Err(IssuerWireError::AmbiguousKey);
        }
        eligible = Some(EligibleKey {
            kid: kid.to_owned(),
            modulus,
            exponent,
        });
    }

    eligible.ok_or(IssuerWireError::AmbiguousKey)
}

fn valid_kid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_KID_BYTES
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

/// `key_ops`, when present, must be a non-empty set of exactly `verify`.
fn require_verify_only(value: &Json) -> Result<(), IssuerWireError> {
    let Json::Array(items) = value else {
        return Err(IssuerWireError::UnsupportedKey);
    };
    if items.is_empty() {
        return Err(IssuerWireError::UnsupportedKey);
    }
    let mut seen = false;
    for item in items {
        match item {
            Json::String(operation) if operation.as_str() == "verify" && !seen => seen = true,
            _ => return Err(IssuerWireError::UnsupportedKey),
        }
    }
    Ok(())
}

fn key_component(
    members: &[(String, Json)],
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, IssuerWireError> {
    let text = match member(members, name) {
        Some(Json::String(value)) => value,
        _ => return Err(IssuerWireError::InvalidKeyComponent),
    };
    base64url_decode(text, max_bytes, IssuerWireError::InvalidKeyComponent)
}

fn validate_modulus(modulus: &[u8]) -> Result<(), IssuerWireError> {
    if !(MIN_MODULUS_BYTES..=MAX_MODULUS_BYTES).contains(&modulus.len()) {
        return Err(IssuerWireError::InvalidKeyComponent);
    }
    // Canonical minimal encoding: no leading zero octet.
    if modulus[0] == 0 {
        return Err(IssuerWireError::InvalidKeyComponent);
    }
    // An RSA modulus is odd.
    if modulus[modulus.len() - 1] & 1 == 0 {
        return Err(IssuerWireError::InvalidKeyComponent);
    }
    let bits = (modulus.len() - 1) * 8 + (8 - modulus[0].leading_zeros() as usize);
    if !(MIN_RSA_BITS..=MAX_RSA_BITS).contains(&bits) {
        return Err(IssuerWireError::InvalidKeyComponent);
    }
    Ok(())
}

fn validate_exponent(exponent: &[u8]) -> Result<(), IssuerWireError> {
    if exponent.is_empty() || exponent.len() > MAX_EXPONENT_BYTES {
        return Err(IssuerWireError::InvalidKeyComponent);
    }
    // Canonical minimal encoding: no leading zero octet.
    if exponent[0] == 0 {
        return Err(IssuerWireError::InvalidKeyComponent);
    }
    let mut value: u32 = 0;
    for byte in exponent {
        value = (value << 8) | u32::from(*byte);
    }
    if value < 3 || value & 1 == 0 {
        return Err(IssuerWireError::InvalidKeyComponent);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Token response
// ---------------------------------------------------------------------------

/// The two access-only tokens from one authorization-code response.
///
/// Held in [`Zeroizing`] strings so they are wiped when dropped. Deliberately
/// no `Debug`, `Clone` or `Serialize`, so the values cannot be formatted,
/// duplicated or published accidentally. These values are unverified; the
/// caller must verify signatures, claims, nonce, class and lifetime. Parser
/// string values also use `Zeroizing`; the caller owns the input bytes and
/// must wipe its own buffer. Serde decoder scratch is not guaranteed wiped.
pub(crate) struct TokenPair {
    id_token: Zeroizing<String>,
    access_token: Zeroizing<String>,
}

impl TokenPair {
    /// The unverified, compact-JWS-shaped ID token.
    pub(crate) fn id_token(&self) -> &str {
        self.id_token.as_str()
    }

    /// The unverified, compact-JWS-shaped access token.
    pub(crate) fn access_token(&self) -> &str {
        self.access_token.as_str()
    }

    /// Move both tokens into the future verifier's custody.
    pub(crate) fn into_tokens(self) -> (Zeroizing<String>, Zeroizing<String>) {
        (self.id_token, self.access_token)
    }
}

/// Validate the authorization-code token response envelope.
///
/// The response must be one strict JSON object with an exact `Bearer`
/// `token_type` and distinct, bounded, ASCII, compact-JWS-shaped `id_token` and
/// `access_token` values. Any `refresh_token` member is refused even when
/// `null`, and `refresh_expires_in` is accepted only as the integer zero
/// residual metadata Keycloak emits. `expires_in` and any other unknown member
/// are bounded but never read, returned or treated as authority. No signature
/// or claim is verified here.
pub(crate) fn parse_token_response(document: &[u8]) -> Result<TokenPair, IssuerWireError> {
    let members = parse_root_object(document)?;

    if member(&members, "error").is_some() {
        return Err(IssuerWireError::TokenErrorResponse);
    }
    if member(&members, "refresh_token").is_some() {
        return Err(IssuerWireError::RefreshTokenPresent);
    }
    if let Some(value) = member(&members, "refresh_expires_in") {
        match value {
            Json::Number(number) if number.as_i64() == Some(0) => {}
            _ => return Err(IssuerWireError::RefreshMetadataPresent),
        }
    }

    require_exact_string(
        &members,
        "token_type",
        "Bearer",
        IssuerWireError::UnsupportedTokenType,
    )?;

    let id_token = compact_token(&members, "id_token")?;
    let access_token = compact_token(&members, "access_token")?;
    if id_token == access_token {
        return Err(IssuerWireError::TokenClassConflict);
    }

    Ok(TokenPair {
        id_token: Zeroizing::new(id_token.to_owned()),
        access_token: Zeroizing::new(access_token.to_owned()),
    })
}

fn compact_token<'a>(
    members: &'a [(String, Json)],
    name: &str,
) -> Result<&'a str, IssuerWireError> {
    let value = match member(members, name) {
        Some(Json::String(value)) => value.as_str(),
        _ => return Err(IssuerWireError::MalformedTokenResponse),
    };
    if value.is_empty() || value.len() > MAX_TOKEN_BYTES || !value.is_ascii() {
        return Err(IssuerWireError::MalformedTokenResponse);
    }

    let mut separators = 0usize;
    let mut segment_len = 0usize;
    for byte in value.bytes() {
        if byte == b'.' {
            if segment_len == 0 || segment_len % 4 == 1 {
                return Err(IssuerWireError::MalformedTokenResponse);
            }
            separators += 1;
            segment_len = 0;
        } else if is_base64url_byte(byte) {
            segment_len += 1;
        } else {
            return Err(IssuerWireError::MalformedTokenResponse);
        }
    }
    if separators != 2 || segment_len == 0 || segment_len % 4 == 1 {
        return Err(IssuerWireError::MalformedTokenResponse);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const TEST_KID: &str = "synthetic-rs256-kid";

    // -----------------------------------------------------------------------
    // Fixtures
    // -----------------------------------------------------------------------

    fn discovery_value() -> Value {
        json!({
            "issuer": ISSUER,
            "authorization_endpoint": AUTHORIZATION_ENDPOINT,
            "token_endpoint": TOKEN_ENDPOINT,
            "jwks_uri": JWKS_URI,
            "end_session_endpoint": END_SESSION_ENDPOINT,
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
            "code_challenge_methods_supported": ["plain", "S256"],
            "authorization_response_iss_parameter_supported": true,
            "claims_supported": ["sub", "iss", "aud", "azp", "nonce", "iat", "exp"],
            "frontchannel_logout_supported": true,
            "frontchannel_logout_session_supported": true,
            "request_parameter_supported": false,
            "require_request_uri_registration": false
        })
    }

    fn encode(value: &Value) -> Vec<u8> {
        serde_json::to_vec(value).expect("synthetic document serializes")
    }

    fn check(value: &Value) -> Result<(), IssuerWireError> {
        check_discovery(&encode(value))
    }

    fn discovery_error(value: &Value) -> IssuerWireError {
        check(value).expect_err("synthetic discovery document must be refused")
    }

    fn b64u(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    fn modulus_bytes(len: usize) -> Vec<u8> {
        assert!(len >= MIN_MODULUS_BYTES, "synthetic modulus too short");
        let mut bytes = vec![0xA5u8; len];
        bytes[0] = 0xC1; // 2048 bits for the 256-byte case
        bytes[len - 1] = 0x01; // odd
        bytes
    }

    fn exponent_bytes() -> Vec<u8> {
        vec![0x01, 0x00, 0x01]
    }

    fn jwk() -> Value {
        json!({
            "kty": "RSA",
            "kid": TEST_KID,
            "use": "sig",
            "alg": "RS256",
            "n": b64u(&modulus_bytes(256)),
            "e": b64u(&exponent_bytes())
        })
    }

    fn jwks(keys: Vec<Value>) -> Vec<u8> {
        encode(&json!({ "keys": keys }))
    }

    fn jwks_error(keys: Vec<Value>) -> IssuerWireError {
        parse_eligible_jwks(&jwks(keys))
            .err()
            .expect("synthetic JWKS must be refused")
    }

    /// Deterministic, explicitly synthetic compact-JWS placeholder.
    fn compact(label: &str) -> String {
        format!(
            "{}.{}.{}",
            b64u(format!("{label}-synthetic-header").as_bytes()),
            b64u(format!("{label}-synthetic-payload").as_bytes()),
            b64u(format!("{label}-synthetic-signature").as_bytes())
        )
    }

    fn token_response_value() -> Value {
        json!({
            "access_token": compact("access"),
            "id_token": compact("id"),
            "token_type": "Bearer",
            "expires_in": 300,
            "scope": "openid kelp.access"
        })
    }

    fn token_response_error(value: &Value) -> IssuerWireError {
        parse_token_response(&encode(value))
            .err()
            .expect("synthetic token response must be refused")
    }

    // -----------------------------------------------------------------------
    // Discovery
    // -----------------------------------------------------------------------

    #[test]
    fn accepts_the_frozen_discovery_document() {
        check_discovery(&encode(&discovery_value())).expect("frozen discovery is accepted");
    }

    #[test]
    fn constants_are_the_exact_test_endpoints() {
        assert_eq!(
            ISSUER,
            "https://kelp-issuer.test:18443/realms/kelp-preview-qualification"
        );
        for (endpoint, suffix) in [
            (AUTHORIZATION_ENDPOINT, "/protocol/openid-connect/auth"),
            (TOKEN_ENDPOINT, "/protocol/openid-connect/token"),
            (JWKS_URI, "/protocol/openid-connect/certs"),
            (END_SESSION_ENDPOINT, "/protocol/openid-connect/logout"),
        ] {
            assert!(endpoint.starts_with(ISSUER), "{endpoint}");
            assert_eq!(&endpoint[ISSUER.len()..], suffix, "{endpoint}");
            assert!(!endpoint.contains('?'), "{endpoint}");
            assert!(!endpoint.contains('#'), "{endpoint}");
            assert!(
                endpoint.starts_with("https://kelp-issuer.test:18443/"),
                "{endpoint}"
            );
        }
    }

    #[test]
    fn rejects_discovery_issuer_drift() {
        for issuer in [
            "https://kelp-issuer.test:18443/realms/kelp-preview-qualification/",
            "http://kelp-issuer.test:18443/realms/kelp-preview-qualification",
            "https://kelp-issuer.test:18444/realms/kelp-preview-qualification",
            "https://kelp-issuer.test/realms/kelp-preview-qualification",
            "https://evil.test/realms/kelp-preview-qualification",
        ] {
            let mut document = discovery_value();
            document["issuer"] = json!(issuer);
            assert_eq!(
                discovery_error(&document),
                IssuerWireError::InvalidDiscoveryIssuer,
                "{issuer}"
            );
        }
        let mut document = discovery_value();
        document["issuer"] = json!(42);
        assert_eq!(
            discovery_error(&document),
            IssuerWireError::InvalidDiscoveryIssuer
        );
        let mut document = discovery_value();
        document.as_object_mut().expect("object").remove("issuer");
        assert_eq!(
            discovery_error(&document),
            IssuerWireError::InvalidDiscoveryIssuer
        );
    }

    #[test]
    fn rejects_every_changed_discovery_endpoint() {
        let cases = [
            (
                "authorization_endpoint",
                format!("{AUTHORIZATION_ENDPOINT}/"),
            ),
            (
                "authorization_endpoint",
                AUTHORIZATION_ENDPOINT.replace("https", "http"),
            ),
            ("token_endpoint", format!("{TOKEN_ENDPOINT}?x=1")),
            ("jwks_uri", format!("{JWKS_URI}#fragment")),
            (
                "jwks_uri",
                JWKS_URI.replace("kelp-issuer.test:18443", "kelp-issuer.test:18444"),
            ),
            ("end_session_endpoint", format!("{END_SESSION_ENDPOINT}/")),
            (
                "token_endpoint",
                TOKEN_ENDPOINT.replace("kelp-issuer.test", "evil.test"),
            ),
        ];
        for (field, endpoint) in cases {
            let mut document = discovery_value();
            document[field] = json!(endpoint);
            assert_eq!(
                discovery_error(&document),
                IssuerWireError::InvalidDiscoveryEndpoint,
                "{field}"
            );
        }
        for field in [
            "authorization_endpoint",
            "token_endpoint",
            "jwks_uri",
            "end_session_endpoint",
        ] {
            let mut document = discovery_value();
            document.as_object_mut().expect("object").remove(field);
            assert_eq!(
                discovery_error(&document),
                IssuerWireError::InvalidDiscoveryEndpoint,
                "{field}"
            );
        }
    }

    #[test]
    fn rejects_missing_or_wrong_flow_advertisements() {
        let cases = [
            ("response_types_supported", json!(["token"])),
            ("response_types_supported", json!(["id_token", "token"])),
            ("response_types_supported", json!([])),
            ("response_types_supported", json!("code")),
            ("grant_types_supported", json!(["client_credentials"])),
            ("grant_types_supported", json!([])),
            ("code_challenge_methods_supported", json!(["plain"])),
            ("code_challenge_methods_supported", json!("S256")),
            ("id_token_signing_alg_values_supported", json!(["RS512"])),
            ("id_token_signing_alg_values_supported", json!([])),
            ("id_token_signing_alg_values_supported", json!([256])),
        ];
        for (field, value) in cases {
            let mut document = discovery_value();
            document[field] = value;
            assert_eq!(
                discovery_error(&document),
                IssuerWireError::UnsupportedDiscoveryFlow,
                "{field}"
            );
        }
        for field in [
            "response_types_supported",
            "grant_types_supported",
            "code_challenge_methods_supported",
            "id_token_signing_alg_values_supported",
        ] {
            let mut document = discovery_value();
            document.as_object_mut().expect("object").remove(field);
            assert_eq!(
                discovery_error(&document),
                IssuerWireError::UnsupportedDiscoveryFlow,
                "{field}"
            );
        }
    }

    #[test]
    fn rejects_non_literal_rfc9207_support() {
        for value in [json!(false), json!("true"), json!(1), json!(null)] {
            let mut document = discovery_value();
            document["authorization_response_iss_parameter_supported"] = value;
            assert_eq!(
                discovery_error(&document),
                IssuerWireError::MissingIssuerParameter
            );
        }
        let mut document = discovery_value();
        document
            .as_object_mut()
            .expect("object")
            .remove("authorization_response_iss_parameter_supported");
        assert_eq!(
            discovery_error(&document),
            IssuerWireError::MissingIssuerParameter
        );
    }

    #[test]
    fn rejects_non_object_and_malformed_json_documents() {
        let cases: [&[u8]; 5] = [
            b"[]",
            b"\"issuer\"",
            b"{\"issuer\":} ",
            b"{\"issuer\":\"x\"} trailing",
            b"{\"issuer\":\"\xFF\"}",
        ];
        for document in cases {
            assert_eq!(
                check_discovery(document),
                Err(IssuerWireError::MalformedJson),
                "{document:?}"
            );
        }
        assert_eq!(check_discovery(b""), Err(IssuerWireError::MalformedJson));
        // Depth beyond the accepted bound.
        let deep = format!(
            "{{\"issuer\":{}{}}}",
            "[".repeat(MAX_JSON_DEPTH + 1),
            "]".repeat(MAX_JSON_DEPTH + 1)
        );
        assert_eq!(
            check_discovery(deep.as_bytes()),
            Err(IssuerWireError::MalformedJson)
        );
    }

    #[test]
    fn rejects_duplicate_members_at_any_nesting_including_ignored_fields() {
        let mut document = discovery_value();
        document["ignored_nested"] = json!({ "a": 1 });
        let mut bytes = encode(&document);
        // Insert a duplicate member inside an ignored nested object.
        let needle = b"{\"a\":1}".to_vec();
        let replacement = b"{\"a\":1,\"a\":2}".to_vec();
        let position = bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("nested object present");
        bytes.splice(position..position + needle.len(), replacement);

        assert_eq!(
            check_discovery(&bytes),
            Err(IssuerWireError::DuplicateMember)
        );
        // A duplicate inside the top-level ignored member.
        let duplicate = format!("{{\"issuer\":\"{ISSUER}\",\"extra\":1,\"extra\":2}}");
        assert_eq!(
            check_discovery(duplicate.as_bytes()),
            Err(IssuerWireError::DuplicateMember)
        );
    }

    #[test]
    fn enforces_the_wire_size_bound_exactly() {
        let mut bytes = encode(&token_response_value());
        assert!(bytes.len() < MAX_WIRE_BYTES);
        bytes.resize(MAX_WIRE_BYTES, b' ');
        assert_eq!(bytes.len(), MAX_WIRE_BYTES);
        parse_token_response(&bytes).expect("exactly the bound is accepted");
        bytes.push(b' ');
        assert_eq!(
            parse_token_response(&bytes).err(),
            Some(IssuerWireError::InputTooLarge)
        );
    }

    // -----------------------------------------------------------------------
    // JWKS
    // -----------------------------------------------------------------------

    #[test]
    fn accepts_one_public_rs256_key_and_returns_canonical_components() {
        let candidate = parse_eligible_jwks(&jwks(vec![jwk()])).expect("single key accepted");
        assert_eq!(candidate.kid(), TEST_KID);
        assert_eq!(candidate.modulus(), modulus_bytes(256).as_slice());
        assert_eq!(candidate.exponent(), exponent_bytes().as_slice());
        assert_eq!(candidate.modulus().len(), 256);
        assert_eq!(candidate.modulus()[0], 0xC1);
        assert_eq!(candidate.exponent(), [0x01, 0x00, 0x01]);
    }

    #[test]
    fn ignores_operations_for_an_ineligible_encryption_key() {
        let mut encryption = jwk();
        encryption["kid"] = json!("synthetic-encryption-key");
        encryption["use"] = json!("enc");
        encryption["alg"] = json!("RSA-OAEP");
        encryption["key_ops"] = json!(["encrypt", "wrapKey"]);
        assert_eq!(
            jwks_error(vec![encryption.clone()]),
            IssuerWireError::AmbiguousKey
        );
        let candidate =
            parse_eligible_jwks(&jwks(vec![encryption, jwk()])).expect("signing key accepted");
        assert_eq!(candidate.kid(), TEST_KID);
    }

    #[test]
    fn refuses_symmetric_key_type_with_or_without_secret_field() {
        // An octet-key type is not a public key, even without its mandatory k.
        let mut octet = json!({"kty": "oct", "kid": "synthetic-oct"});
        assert_eq!(
            jwks_error(vec![jwk(), octet.clone()]),
            IssuerWireError::PrivateKeyMaterial
        );
        octet["k"] = json!("c3ludGhldGlj");
        assert_eq!(
            jwks_error(vec![jwk(), octet]),
            IssuerWireError::PrivateKeyMaterial
        );
    }

    #[test]
    fn accepts_absent_use_and_alg_and_verify_only_key_ops() {
        let mut key = jwk();
        key.as_object_mut().expect("object").remove("use");
        key.as_object_mut().expect("object").remove("alg");
        key["key_ops"] = json!(["verify"]);
        key["x5c"] = json!(["synthetic-informational-certificate"]);
        key["x5t"] = json!("synthetic-thumbprint");
        let candidate = parse_eligible_jwks(&jwks(vec![key])).expect("possible eligible key");
        assert_eq!(candidate.kid(), TEST_KID);
    }

    #[test]
    fn refuses_ambiguous_key_sets() {
        assert_eq!(
            parse_eligible_jwks(&jwks(Vec::new())).err(),
            Some(IssuerWireError::AmbiguousKey)
        );

        let mut other = jwk();
        other["kid"] = json!("synthetic-other-kid");
        assert_eq!(
            jwks_error(vec![jwk(), other]),
            IssuerWireError::AmbiguousKey
        );

        // Identical eligible entries repeat the kid.
        assert_eq!(
            jwks_error(vec![jwk(), jwk()]),
            IssuerWireError::AmbiguousKey
        );

        // A repeated kid is ambiguous even if the second entry is ineligible.
        let mut encryption_key = jwk();
        encryption_key["use"] = json!("enc");
        assert_eq!(
            jwks_error(vec![jwk(), encryption_key]),
            IssuerWireError::AmbiguousKey
        );
    }

    #[test]
    fn key_selection_is_not_driven_by_any_token_kid() {
        // There is no token `kid` input at all. A single key is returned even
        // when its kid differs from any token placeholder; the caller pin
        // comparison is what decides trust.
        let mut key = jwk();
        key["kid"] = json!("server-side-key-not-in-any-token");
        let candidate = parse_eligible_jwks(&jwks(vec![key])).expect("key accepted");
        assert_eq!(candidate.kid(), "server-side-key-not-in-any-token");
    }

    #[test]
    fn refuses_private_rsa_material_anywhere() {
        for name in PRIVATE_KEY_MEMBERS {
            let mut key = jwk();
            key[name] = json!(b64u(b"synthetic-private-material"));
            assert_eq!(
                jwks_error(vec![key]),
                IssuerWireError::PrivateKeyMaterial,
                "{name}"
            );
        }
        // A private component at the JWK Set root is refused too.
        let root = encode(&json!({
            "keys": [jwk()],
            "d": b64u(b"synthetic-private-material")
        }));
        assert_eq!(
            parse_eligible_jwks(&root).err(),
            Some(IssuerWireError::PrivateKeyMaterial)
        );
        // Presence alone is refused, even when the value is null.
        let mut key = jwk();
        key["d"] = json!(null);
        assert_eq!(jwks_error(vec![key]), IssuerWireError::PrivateKeyMaterial);
    }

    #[test]
    fn refuses_ineligible_key_attributes() {
        for (field, value) in [
            ("kty", json!("EC")),
            ("use", json!("enc")),
            ("alg", json!("RS512")),
            ("alg", json!("none")),
        ] {
            let mut key = jwk();
            key[field] = value;
            assert_eq!(
                jwks_error(vec![key]),
                IssuerWireError::AmbiguousKey,
                "{field}"
            );
        }
    }

    #[test]
    fn refuses_non_verify_key_ops() {
        for value in [
            json!(["sign"]),
            json!(["verify", "sign"]),
            json!(["verify", "verify"]),
            json!([]),
            json!("verify"),
            json!([1]),
        ] {
            let mut key = jwk();
            key["key_ops"] = value.clone();
            assert_eq!(
                jwks_error(vec![key]),
                IssuerWireError::UnsupportedKey,
                "{value}"
            );
        }
    }

    #[test]
    fn refuses_malformed_kids() {
        for value in [json!(""), json!(42), json!(null)] {
            let mut key = jwk();
            key["kid"] = value.clone();
            assert_eq!(
                jwks_error(vec![key]),
                IssuerWireError::UnsupportedKey,
                "{value}"
            );
        }
        let mut key = jwk();
        key["kid"] = json!("kid with space");
        assert_eq!(jwks_error(vec![key]), IssuerWireError::UnsupportedKey);

        let mut key = jwk();
        key.as_object_mut().expect("object").remove("kid");
        assert_eq!(jwks_error(vec![key]), IssuerWireError::InvalidKeyComponent);
    }

    #[test]
    fn refuses_non_canonical_or_out_of_bounds_key_material() {
        let n = modulus_bytes(256);
        let padded = format!("{}=", b64u(&n));
        let mut leading_zero = n.clone();
        leading_zero[0] = 0;
        let mut even = n.clone();
        even[255] = 0x02;
        let mut low_bits = n.clone();
        low_bits[0] = 0x01;
        let long = modulus_bytes(MAX_MODULUS_BYTES + 1);
        let short = {
            let mut bytes = vec![0xA5u8; MIN_MODULUS_BYTES - 1];
            bytes[0] = 0xC1;
            bytes[MIN_MODULUS_BYTES - 2] = 0x01;
            bytes
        };

        let cases: Vec<Vec<u8>> = vec![
            padded.into_bytes(),
            b64u(&leading_zero).into_bytes(),
            b64u(&even).into_bytes(),
            b64u(&low_bits).into_bytes(),
            b64u(&long).into_bytes(),
            b64u(&short).into_bytes(),
            b"AR".to_vec(), // non-zero trailing bits
            b"not base64url!".to_vec(),
            b"".to_vec(),
            b"AAAA".to_vec(), // too short after decode
        ];
        for modulus in cases {
            let mut key = jwk();
            key["n"] = json!(String::from_utf8(modulus.clone()).expect("ascii"));
            assert_eq!(
                jwks_error(vec![key]),
                IssuerWireError::InvalidKeyComponent,
                "n {modulus:?}"
            );
        }

        for exponent in [
            vec![0x00, 0x03],
            vec![0x02],
            vec![0x01],
            vec![0x00],
            vec![0x01, 0x00, 0x00, 0x01, 0x01],
        ] {
            let mut key = jwk();
            key["e"] = json!(b64u(&exponent));
            assert_eq!(
                jwks_error(vec![key]),
                IssuerWireError::InvalidKeyComponent,
                "e {exponent:?}"
            );
        }
        let mut key = jwk();
        key["e"] = json!(format!("{}=", b64u(&exponent_bytes())));
        assert_eq!(jwks_error(vec![key]), IssuerWireError::InvalidKeyComponent);

        let mut key = jwk();
        key.as_object_mut().expect("object").remove("n");
        assert_eq!(jwks_error(vec![key]), IssuerWireError::InvalidKeyComponent);
        let mut key = jwk();
        key["e"] = json!(7);
        assert_eq!(jwks_error(vec![key]), IssuerWireError::InvalidKeyComponent);
    }

    #[test]
    fn refuses_malformed_jwks_documents() {
        for document in [
            b"{}".as_slice(),
            b"{\"keys\":{}}".as_slice(),
            b"{\"keys\":\"x\"}".as_slice(),
            b"{\"keys\":[null]}".as_slice(),
            b"{\"keys\":[\"x\"]}".as_slice(),
        ] {
            assert_eq!(
                parse_eligible_jwks(document).err(),
                Some(IssuerWireError::MalformedJwks),
                "{document:?}"
            );
        }

        let many: Vec<Value> = (0..=MAX_KEYS)
            .map(|index| {
                let mut key = jwk();
                key["kid"] = json!(format!("synthetic-kid-{index}"));
                key
            })
            .collect();
        assert_eq!(
            parse_eligible_jwks(&jwks(many)).err(),
            Some(IssuerWireError::MalformedJwks)
        );
    }

    #[test]
    fn refuses_duplicate_members_inside_keys() {
        let duplicate = format!(
            "{{\"keys\":[{{\"kty\":\"RSA\",\"kid\":\"{TEST_KID}\",\"n\":\"{}\",\"n\":\"{}\"}}]}}",
            b64u(&modulus_bytes(256)),
            b64u(&modulus_bytes(256))
        );
        assert_eq!(
            parse_eligible_jwks(duplicate.as_bytes()).err(),
            Some(IssuerWireError::DuplicateMember)
        );
    }

    // -----------------------------------------------------------------------
    // Token response
    // -----------------------------------------------------------------------

    #[test]
    fn accepts_an_access_only_token_response() {
        let id = compact("id");
        let access = compact("access");
        let pair = parse_token_response(&encode(&token_response_value()))
            .expect("access-only response accepted");
        assert_eq!(pair.id_token(), id);
        assert_eq!(pair.access_token(), access);
        assert_ne!(pair.id_token(), pair.access_token());
        assert!(pair.id_token().contains('.'));
        assert!(pair.access_token().contains('.'));
    }

    #[test]
    fn token_pair_ownership_moves_zeroizing_strings() {
        let pair = parse_token_response(&encode(&token_response_value())).expect("accepted");
        let (id, access) = pair.into_tokens();
        assert_eq!(id.as_str(), compact("id"));
        assert_eq!(access.as_str(), compact("access"));
    }

    #[test]
    fn accepts_only_integer_zero_refresh_metadata() {
        let mut document = token_response_value();
        document["refresh_expires_in"] = json!(0);
        parse_token_response(&encode(&document)).expect("zero residual metadata accepted");

        for value in [
            json!(1),
            json!(30),
            json!("0"),
            json!(0.0),
            json!(true),
            json!(null),
        ] {
            let mut document = token_response_value();
            document["refresh_expires_in"] = value.clone();
            assert_eq!(
                token_response_error(&document),
                IssuerWireError::RefreshMetadataPresent,
                "{value}"
            );
        }
    }

    #[test]
    fn refuses_any_refresh_token_member() {
        for value in [
            json!("synthetic-refresh-token"),
            json!(""),
            json!(null),
            json!({}),
        ] {
            let mut document = token_response_value();
            document["refresh_token"] = value.clone();
            assert_eq!(
                token_response_error(&document),
                IssuerWireError::RefreshTokenPresent,
                "{value}"
            );
        }
    }

    #[test]
    fn requires_exact_bearer_token_type() {
        for value in [
            json!("bearer"),
            json!("BEARER"),
            json!("Bearer "),
            json!(""),
            json!(null),
            json!(1),
        ] {
            let mut document = token_response_value();
            document["token_type"] = value.clone();
            assert_eq!(
                token_response_error(&document),
                IssuerWireError::UnsupportedTokenType,
                "{value}"
            );
        }
        let mut document = token_response_value();
        document
            .as_object_mut()
            .expect("object")
            .remove("token_type");
        assert_eq!(
            token_response_error(&document),
            IssuerWireError::UnsupportedTokenType
        );
    }

    #[test]
    fn refuses_error_identical_and_missing_tokens() {
        let mut error = token_response_value();
        error["error"] = json!("invalid_grant");
        assert_eq!(
            token_response_error(&error),
            IssuerWireError::TokenErrorResponse
        );

        let mut missing = token_response_value();
        missing.as_object_mut().expect("object").remove("id_token");
        assert_eq!(
            token_response_error(&missing),
            IssuerWireError::MalformedTokenResponse
        );
        let mut missing = token_response_value();
        missing
            .as_object_mut()
            .expect("object")
            .remove("access_token");
        assert_eq!(
            token_response_error(&missing),
            IssuerWireError::MalformedTokenResponse
        );

        let mut identical = token_response_value();
        identical["id_token"] = json!(compact("same"));
        identical["access_token"] = json!(compact("same"));
        assert_eq!(
            token_response_error(&identical),
            IssuerWireError::TokenClassConflict
        );
    }

    #[test]
    fn refuses_values_that_are_not_compact_jws_shaped() {
        let overlong = "a".repeat(MAX_TOKEN_BYTES + 1);
        let cases = vec![
            "two.opaque".to_owned(),
            "one".to_owned(),
            "a.b.c.d".to_owned(),
            ".b.c".to_owned(),
            "a..c".to_owned(),
            "a.b.".to_owned(),
            "ab+c.e.f".to_owned(),
            "abcde.e.f".to_owned(),
            "a.b.ghi=".to_owned(),
            "é.b.c".to_owned(),
            overlong,
        ];
        for token in cases {
            for name in ["id_token", "access_token"] {
                let mut document = token_response_value();
                document[name] = json!(token.clone());
                assert_eq!(
                    token_response_error(&document),
                    IssuerWireError::MalformedTokenResponse,
                    "{name} {token:.16}"
                );
            }
        }
        let mut document = token_response_value();
        document["id_token"] = json!(42);
        assert_eq!(
            token_response_error(&document),
            IssuerWireError::MalformedTokenResponse
        );
    }

    #[test]
    fn refuses_duplicate_members_in_ignored_token_fields() {
        let document = format!(
            "{{\"id_token\":\"{id}\",\"access_token\":\"{access}\",\
             \"token_type\":\"Bearer\",\"extra\":{{\"a\":1,\"a\":2}}}}",
            id = compact("id"),
            access = compact("access")
        );
        assert_eq!(
            parse_token_response(document.as_bytes()).err(),
            Some(IssuerWireError::DuplicateMember)
        );
    }

    // -----------------------------------------------------------------------
    // Errors and non-authority
    // -----------------------------------------------------------------------

    #[test]
    fn error_text_is_fixed_unique_and_payload_free() {
        let mut codes = Vec::new();
        for error in [
            IssuerWireError::InputTooLarge,
            IssuerWireError::MalformedJson,
            IssuerWireError::DuplicateMember,
            IssuerWireError::InvalidDiscoveryIssuer,
            IssuerWireError::InvalidDiscoveryEndpoint,
            IssuerWireError::UnsupportedDiscoveryFlow,
            IssuerWireError::MissingIssuerParameter,
            IssuerWireError::MalformedJwks,
            IssuerWireError::PrivateKeyMaterial,
            IssuerWireError::UnsupportedKey,
            IssuerWireError::InvalidKeyComponent,
            IssuerWireError::AmbiguousKey,
            IssuerWireError::MalformedTokenResponse,
            IssuerWireError::TokenErrorResponse,
            IssuerWireError::RefreshTokenPresent,
            IssuerWireError::RefreshMetadataPresent,
            IssuerWireError::UnsupportedTokenType,
            IssuerWireError::TokenClassConflict,
        ] {
            let code = error.code();
            assert!(!codes.contains(&code), "duplicate code {code}");
            codes.push(code);
            assert_eq!(format!("{error}"), code);
            assert_eq!(format!("{error:?}"), format!("IssuerWireError({code})"));
        }
    }

    #[test]
    fn failures_never_echo_input_bytes_or_identifiers() {
        const MARKER: &str = "synthetic-secret-marker";
        let document = format!(
            "{{\"keys\":[{{\"kty\":\"RSA\",\"kid\":\"{MARKER}\",\
             \"n\":\"{}\",\"e\":\"AQAB\",\"d\":\"{MARKER}\"}}]}}",
            b64u(&modulus_bytes(256))
        );
        let error = parse_eligible_jwks(document.as_bytes())
            .err()
            .expect("private material");
        assert_eq!(error, IssuerWireError::PrivateKeyMaterial);
        assert!(!format!("{error}").contains(MARKER));
        assert!(!format!("{error:?}").contains(MARKER));

        let discovery = format!("{{\"issuer\":\"{MARKER}\"}}");
        let error = check_discovery(discovery.as_bytes()).expect_err("issuer drift");
        assert!(!format!("{error:?}").contains(MARKER));
    }

    #[test]
    fn ignored_expiry_metadata_is_never_returned_or_required() {
        // `expires_in` is bounded by generic JSON bounds only and is never read.
        // TokenPair exposes no expiry accessor, so metadata cannot become
        // authority through this module.
        for value in [json!(300), json!(1), json!(86_400)] {
            let mut document = token_response_value();
            document["expires_in"] = value.clone();
            parse_token_response(&encode(&document))
                .unwrap_or_else(|error| panic!("expires_in {value} rejected: {error}"));
        }
        let mut document = token_response_value();
        document
            .as_object_mut()
            .expect("object")
            .remove("expires_in");
        parse_token_response(&encode(&document)).expect("expiry metadata is optional");
    }

    #[test]
    fn unknown_bounded_members_are_ignored_without_authority() {
        let mut document = token_response_value();
        document["synthetic_unknown"] = json!({ "nested": [1, 2, 3] });
        document["iss"] = json!("https://untrusted.test");
        document["sub"] = json!("untrusted-subject");
        let pair = parse_token_response(&encode(&document)).expect("unknown members ignored");
        // The unsigned values are neither returned nor reflected.
        assert_eq!(pair.id_token(), compact("id"));
        assert_eq!(pair.access_token(), compact("access"));
    }

    #[test]
    fn validators_are_pure_signature_shaped() {
        // Typed probes: inputs are borrowed byte slices, discovery yields no
        // value, and JWKS yields one candidate carrying only public bytes.
        let _: fn(&[u8]) -> Result<(), IssuerWireError> = check_discovery;
        let _: fn(&[u8]) -> Result<EligibleKey, IssuerWireError> = parse_eligible_jwks;
        let _: fn(&[u8]) -> Result<TokenPair, IssuerWireError> = parse_token_response;
        let candidate = parse_eligible_jwks(&jwks(vec![jwk()])).expect("candidate");
        let _: &str = candidate.kid();
        let _: &[u8] = candidate.modulus();
        let _: &[u8] = candidate.exponent();
    }
}
