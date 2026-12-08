#![forbid(unsafe_code)]
//! Standalone, offline-only RS256 verifier for the local qualification token
//! profile (§4 of `KELP-LOCAL-QUALIFICATION-CONTRACT-2026-11-30.md`).
//!
//! This crate is a research slice outside the product tree. It performs no
//! discovery, no JWKS fetch, no key selection, no network I/O, no logging and
//! no persistence. It does not authorize provisioning, a browser/callback
//! flow, a gateway listener, release values or a packaged claim.
//!
//! What it enforces:
//!
//! * exactly one caller-pinned `(kid, RSA n/e)`; a token can never select or
//!   introduce a key, and header key-material/critical headers are refused;
//! * a bounded compact JWS with exactly two dots and strict canonical
//!   unpadded base64url segments (no padding, no `+`/`/`, no non-zero trailing
//!   bits);
//! * JSON duplicate members are refused at every nesting level; unknown
//!   payload members are bounded and ignored, never authority;
//! * RS256 verified with `ring` and `RSA_PKCS1_2048_8192_SHA256`, so a pinned
//!   RSA modulus below 2048 bits (or otherwise invalid) is rejected when the
//!   key is constructed and again by `ring` at verification time;
//! * exact `iss`, sole `aud`, exact `azp`, mandatory exact `kid`;
//! * integer `iat`/`exp`, optional integer `nbf < exp`, `0 < exp - iat <= 300`,
//!   `iat <= now + 30`, `nbf <= now + 30`, and strict `now < exp`;
//! * the ID token is identity only: sole client audience, `azp`, and a
//!   constant-time, one-use `nonce` comparison. The caller owns one-time nonce
//!   consumption; this crate cannot know whether a nonce was already used;
//! * the access token is service authority only: sole gateway audience,
//!   signed payload `typ=Bearer`, exact four `kelp.*` scopes with optional
//!   `openid`, bounded `sub`/`sid`/`jti`, and no refresh/offline authority;
//! * a verified pair must agree on `iss`, `sub` and `azp`.
//!
//! Custody and wiping: token strings are borrowed `&str` inputs. This crate
//! never copies, stores, or formats them; the caller retains ownership of those
//! buffers and is responsible for their lifetime and disposal. Within a
//! verification, decoded base64url byte buffers (header, payload, and
//! signature) are held in `Zeroizing` and wiped when dropped, and the final
//! [`VerifiedPair`] identifier strings are wiped in its `Drop`. Parsed claim
//! values and intermediate JSON holders are ordinary allocations and are *not*
//! guaranteed to be wiped; they are dropped without a zeroizing destructor.
//! [`VerifiedPair`] intentionally implements neither `Debug` nor `Serialize`;
//! it exposes only the identifiers (and the validated access-token expiry) a
//! gateway needs for tuple binding.
//!
//! Constant-time comparison uses `subtle`, a reviewed dependency already
//! pinned in the product lockfile. `ring`'s own constant-time helper lives in
//! its deprecated internal module and promises nothing about side channels, so
//! it is not used here.

use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, Engine, GeneralPurpose, GeneralPurposeConfig};
use ring::signature::{RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// Pinned qualification issuer (exact, no trailing-slash drift).
pub const ISSUER: &str = "https://kelp-issuer.test:18443/realms/kelp-preview-qualification";
/// Public OIDC client id; also the ID-token audience and both tokens' `azp`.
pub const CLIENT_ID: &str = "kelp-linux-qualification";
/// Sole access-token audience: the qualification gateway resource.
pub const GATEWAY_AUDIENCE: &str = "urn:kelp:preview:qualification:gateway";

/// Maximum accepted compact JWS length in bytes (ASCII).
pub const MAX_TOKEN_CHARS: usize = 16_384;
/// Maximum accepted `exp - iat` in seconds.
pub const MAX_LIFETIME_SECONDS: i128 = 300;
/// Permitted forward clock skew for `iat`/`nbf`.
pub const CLOCK_SKEW_SECONDS: i128 = 30;

const MAX_SIGNATURE_SEGMENT_BYTES: usize = 1_024;
const MAX_JSON_SEGMENT_BYTES: usize = 12_288;
const MAX_JSON_DEPTH: usize = 8;
const MAX_OBJECT_MEMBERS: usize = 64;
const MAX_ARRAY_ITEMS: usize = 32;
const MAX_MEMBER_NAME_BYTES: usize = 64;
const MAX_STRING_BYTES: usize = 4_096;
const MAX_PROTOCOL_VALUE_BYTES: usize = 255;
const MAX_NONCE_BYTES: usize = 512;
const MAX_SCOPE_BYTES: usize = 2_048;
const MAX_KID_BYTES: usize = 256;
const MIN_RSA_BITS: usize = 2_048;
const MAX_RSA_BITS: usize = 8_192;
const MAX_EXPONENT_BYTES: usize = 4;

const SERVICE_SCOPES: [&str; 4] = [
    "kelp.access",
    "kelp.consent.text",
    "kelp.inference.chat",
    "kelp.session.self",
];

/// Header members that would introduce key material, key selection, an
/// alternate encoding, or critical extensions this crate does not understand.
const FORBIDDEN_HEADER_MEMBERS: [&str; 10] = [
    "crit", "b64", "jku", "x5u", "x5c", "x5t", "x5t#S256", "jwk", "enc", "zip",
];

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free verification failure. No variant carries token data,
/// claim values, or key material.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TokenError {
    /// Not a bounded, ASCII, three-segment compact JWS with canonical
    /// unpadded base64url segments and valid JSON objects.
    MalformedToken,
    /// A JSON object repeated a member name at some nesting level.
    DuplicateMember,
    /// `alg`, JOSE `typ` for an ID token, or a forbidden header member.
    UnsupportedHeader,
    /// The header `kid` is absent or is not the immutable pinned `kid`.
    UnknownKey,
    /// RSA/PKCS#1-v1.5/SHA-256 signature verification failed.
    BadSignature,
    /// `iss` is not the exact pinned issuer.
    InvalidIssuer,
    /// `aud` is not the sole expected audience.
    InvalidAudience,
    /// `azp` is not the exact qualification client.
    InvalidAuthorizedParty,
    /// The ID-token `nonce` is absent, malformed, or does not match in
    /// constant time.
    InvalidNonce,
    /// `sub` is absent or not a bounded printable ASCII value.
    InvalidSubject,
    /// Access-token `sid` is absent or not a bounded printable ASCII value.
    InvalidSession,
    /// Access-token `jti` is absent or not a bounded printable ASCII value.
    InvalidTokenId,
    /// Access-token payload `typ` is not `Bearer`.
    InvalidType,
    /// `scope` is missing, duplicated, empty, or not exactly the four service
    /// scopes plus optional `openid`.
    InvalidScope,
    /// A time claim is not an integer, violates a bound, or has expired.
    InvalidTime,
    /// The two independently verified tokens disagree on `iss`, `sub`, or
    /// `azp`, or are byte-identical.
    PairMismatch,
}

impl TokenError {
    /// Stable, non-secret code suitable for logs or transport.
    pub const fn code(self) -> &'static str {
        match self {
            Self::MalformedToken => "malformed_token",
            Self::DuplicateMember => "duplicate_member",
            Self::UnsupportedHeader => "unsupported_header",
            Self::UnknownKey => "unknown_key",
            Self::BadSignature => "bad_signature",
            Self::InvalidIssuer => "invalid_issuer",
            Self::InvalidAudience => "invalid_audience",
            Self::InvalidAuthorizedParty => "invalid_authorized_party",
            Self::InvalidNonce => "invalid_nonce",
            Self::InvalidSubject => "invalid_subject",
            Self::InvalidSession => "invalid_session",
            Self::InvalidTokenId => "invalid_token_id",
            Self::InvalidType => "invalid_type",
            Self::InvalidScope => "invalid_scope",
            Self::InvalidTime => "invalid_time",
            Self::PairMismatch => "pair_mismatch",
        }
    }
}

impl core::fmt::Display for TokenError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}

impl core::fmt::Debug for TokenError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "TokenError({})", self.code())
    }
}

impl std::error::Error for TokenError {}

/// Fixed failure while constructing a pinned public key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// `kid` is empty, too long, or not printable ASCII without whitespace.
    InvalidKid,
    /// Modulus is shorter than 2048 bits, longer than 8192 bits, or even.
    InvalidModulus,
    /// Exponent is not an odd value in `[3, 2^32 - 1]`.
    InvalidExponent,
}

impl KeyError {
    /// Stable, non-secret code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidKid => "invalid_kid",
            Self::InvalidModulus => "invalid_modulus",
            Self::InvalidExponent => "invalid_exponent",
        }
    }
}

impl core::fmt::Display for KeyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}

impl core::fmt::Debug for KeyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "KeyError({})", self.code())
    }
}

impl std::error::Error for KeyError {}

// ---------------------------------------------------------------------------
// Bounded, duplicate-aware JSON
// ---------------------------------------------------------------------------

/// Minimal JSON tree that records duplicate object members instead of silently
/// collapsing them. Unknown members are retained only so bounds can be checked.
enum Json {
    Null,
    Bool,
    Number(serde_json::Number),
    String(String),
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

    fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("a bounded JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Json::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Json::Null)
    }

    fn visit_bool<E: de::Error>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(Json::Bool)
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
        Ok(Json::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Json::String(value))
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

fn check_bounds(value: &Json, depth: usize) -> Result<(), TokenError> {
    if depth > MAX_JSON_DEPTH {
        return Err(TokenError::MalformedToken);
    }
    match value {
        Json::Null | Json::Bool | Json::Number(_) => Ok(()),
        Json::String(text) => {
            if text.len() > MAX_STRING_BYTES {
                Err(TokenError::MalformedToken)
            } else {
                Ok(())
            }
        }
        Json::Array(items) => {
            if items.len() > MAX_ARRAY_ITEMS {
                return Err(TokenError::MalformedToken);
            }
            for item in items {
                check_bounds(item, depth + 1)?;
            }
            Ok(())
        }
        Json::Object { members, duplicate } => {
            if *duplicate {
                return Err(TokenError::DuplicateMember);
            }
            if members.len() > MAX_OBJECT_MEMBERS {
                return Err(TokenError::MalformedToken);
            }
            for (name, member) in members {
                if name.is_empty() || name.len() > MAX_MEMBER_NAME_BYTES {
                    return Err(TokenError::MalformedToken);
                }
                check_bounds(member, depth + 1)?;
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Compact JWS parsing
// ---------------------------------------------------------------------------

fn decode_b64url(segment: &str, max_bytes: usize) -> Result<Zeroizing<Vec<u8>>, TokenError> {
    if segment.is_empty()
        || !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        || segment.len() % 4 == 1
    {
        return Err(TokenError::MalformedToken);
    }
    let engine = GeneralPurpose::new(
        &URL_SAFE,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_padding_mode(DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(false),
    );
    let decoded = engine
        .decode(segment)
        .map_err(|_| TokenError::MalformedToken)?;
    if decoded.len() > max_bytes {
        return Err(TokenError::MalformedToken);
    }
    // Belt and braces: the decoded value must re-encode to exactly the input,
    // which rejects any non-canonical trailing bits or alternate alphabet.
    if engine.encode(&decoded) != segment {
        return Err(TokenError::MalformedToken);
    }
    Ok(Zeroizing::new(decoded))
}

fn decode_json_segment(segment: &str) -> Result<Json, TokenError> {
    let decoded = decode_b64url(segment, MAX_JSON_SEGMENT_BYTES)?;
    let value: Json =
        serde_json::from_slice(decoded.as_slice()).map_err(|_| TokenError::MalformedToken)?;
    check_bounds(&value, 0)?;
    Ok(value)
}

struct ParsedJws<'token> {
    header: Json,
    payload: Json,
    signature: Zeroizing<Vec<u8>>,
    signing_input: &'token [u8],
}

impl ParsedJws<'_> {
    fn header_members(&self) -> Result<&[(String, Json)], TokenError> {
        object_members(&self.header)
    }

    fn payload_members(&self) -> Result<&[(String, Json)], TokenError> {
        object_members(&self.payload)
    }
}

fn object_members(value: &Json) -> Result<&[(String, Json)], TokenError> {
    match value {
        Json::Object { members, duplicate } => {
            if *duplicate {
                Err(TokenError::DuplicateMember)
            } else {
                Ok(members)
            }
        }
        _ => Err(TokenError::MalformedToken),
    }
}

fn parse_compact_jws(token: &str) -> Result<ParsedJws<'_>, TokenError> {
    if token.is_empty() || token.len() > MAX_TOKEN_CHARS || !token.is_ascii() {
        return Err(TokenError::MalformedToken);
    }
    let bytes = token.as_bytes();
    let first = bytes
        .iter()
        .position(|&byte| byte == b'.')
        .ok_or(TokenError::MalformedToken)?;
    let second = bytes[first + 1..]
        .iter()
        .position(|&byte| byte == b'.')
        .map(|offset| first + 1 + offset)
        .ok_or(TokenError::MalformedToken)?;
    if bytes[second + 1..].contains(&b'.') {
        return Err(TokenError::MalformedToken);
    }

    let header_segment = &token[..first];
    let payload_segment = &token[first + 1..second];
    let signature_segment = &token[second + 1..];

    let header = decode_json_segment(header_segment)?;
    let payload = decode_json_segment(payload_segment)?;
    let signature = decode_b64url(signature_segment, MAX_SIGNATURE_SEGMENT_BYTES)?;
    if signature.is_empty() {
        return Err(TokenError::MalformedToken);
    }

    Ok(ParsedJws {
        header,
        payload,
        signature,
        signing_input: &bytes[..second],
    })
}

// ---------------------------------------------------------------------------
// Pinned key
// ---------------------------------------------------------------------------

/// One immutable, caller-pinned RSA verification key.
///
/// Construction validates the key shape; verification additionally relies on
/// `ring`'s 2048..=8192-bit RSA validation. There is deliberately no API that
/// accepts a key from a token or JWKS document.
pub struct PinnedSigningKey {
    kid: String,
    modulus: Vec<u8>,
    exponent: Vec<u8>,
    signature_len: usize,
}

impl PinnedSigningKey {
    /// Build from big-endian components. Leading zero bytes are normalised
    /// away; a modulus outside 2048..=8192 bits, an even modulus, or an
    /// exponent outside `[3, 2^32 - 1]` is refused.
    pub fn new(kid: &str, modulus_be: &[u8], exponent_be: &[u8]) -> Result<Self, KeyError> {
        if kid.is_empty()
            || kid.len() > MAX_KID_BYTES
            || !kid.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(KeyError::InvalidKid);
        }

        let modulus = trim_leading_zeros(modulus_be);
        if modulus.is_empty() || modulus[modulus.len() - 1] & 1 == 0 {
            return Err(KeyError::InvalidModulus);
        }
        let bits = (modulus.len() - 1) * 8 + (8 - modulus[0].leading_zeros() as usize);
        if !(MIN_RSA_BITS..=MAX_RSA_BITS).contains(&bits) {
            return Err(KeyError::InvalidModulus);
        }

        let exponent = trim_leading_zeros(exponent_be);
        if exponent.is_empty() || exponent.len() > MAX_EXPONENT_BYTES {
            return Err(KeyError::InvalidExponent);
        }
        let mut exponent_value: u32 = 0;
        for byte in exponent {
            exponent_value = (exponent_value << 8) | u32::from(*byte);
        }
        if exponent_value < 3 || exponent_value & 1 == 0 {
            return Err(KeyError::InvalidExponent);
        }

        Ok(Self {
            kid: kid.to_owned(),
            signature_len: modulus.len(),
            modulus: modulus.to_vec(),
            exponent: exponent.to_vec(),
        })
    }

    /// The immutable pinned key identifier.
    pub fn kid(&self) -> &str {
        &self.kid
    }
}

fn trim_leading_zeros(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&byte| byte != 0)
        .unwrap_or(bytes.len());
    &bytes[start..]
}

/// Constant-time byte-string equality for public identifiers and the nonce.
fn ct_eq_bytes(left: &[u8], right: &[u8]) -> bool {
    left.ct_eq(right).into()
}

fn verify_signature(key: &PinnedSigningKey, parsed: &ParsedJws<'_>) -> Result<(), TokenError> {
    if parsed.signature.len() != key.signature_len {
        return Err(TokenError::BadSignature);
    }
    RsaPublicKeyComponents {
        n: key.modulus.as_slice(),
        e: key.exponent.as_slice(),
    }
    .verify(
        &RSA_PKCS1_2048_8192_SHA256,
        parsed.signing_input,
        parsed.signature.as_slice(),
    )
    .map_err(|_| TokenError::BadSignature)
}

// ---------------------------------------------------------------------------
// Header rules
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenClass {
    Id,
    Access,
}

fn validate_header(
    key: &PinnedSigningKey,
    members: &[(String, Json)],
    class: TokenClass,
) -> Result<(), TokenError> {
    if members.len() > 16 {
        return Err(TokenError::UnsupportedHeader);
    }
    for (name, _) in members {
        if FORBIDDEN_HEADER_MEMBERS.contains(&name.as_str()) {
            return Err(TokenError::UnsupportedHeader);
        }
    }
    match member(members, "alg") {
        Some(Json::String(alg)) if alg == "RS256" => {}
        _ => return Err(TokenError::UnsupportedHeader),
    }
    // JOSE `typ` is informational for an access token and must never select
    // behavior; an ID token, when it carries one, must be JWT.
    if class == TokenClass::Id {
        match member(members, "typ") {
            None => {}
            Some(Json::String(typ)) if typ == "JWT" => {}
            _ => return Err(TokenError::UnsupportedHeader),
        }
    } else if let Some(Json::String(typ)) = member(members, "typ") {
        if typ.is_empty() || typ.len() > MAX_MEMBER_NAME_BYTES || !typ.is_ascii() {
            return Err(TokenError::UnsupportedHeader);
        }
    } else if member(members, "typ").is_some() {
        return Err(TokenError::UnsupportedHeader);
    }

    match member(members, "kid") {
        Some(Json::String(kid)) if ct_eq_bytes(kid.as_bytes(), key.kid.as_bytes()) => Ok(()),
        _ => Err(TokenError::UnknownKey),
    }
}

// ---------------------------------------------------------------------------
// Claim helpers
// ---------------------------------------------------------------------------

fn member<'a>(members: &'a [(String, Json)], name: &str) -> Option<&'a Json> {
    members
        .iter()
        .find(|(member_name, _)| member_name == name)
        .map(|(_, value)| value)
}

fn bounded_protocol_value(value: &str, max_bytes: usize) -> Option<&str> {
    if value.is_empty()
        || value.len() > max_bytes
        || !value.bytes().all(|byte| byte.is_ascii_graphic())
    {
        None
    } else {
        Some(value)
    }
}

fn bounded_scope_value(value: &str, max_bytes: usize) -> Option<&str> {
    if value.is_empty()
        || value.len() > max_bytes
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() || byte == b' ')
    {
        None
    } else {
        Some(value)
    }
}

fn required_protocol_string<'a>(
    members: &'a [(String, Json)],
    name: &str,
    max_bytes: usize,
    error: TokenError,
) -> Result<&'a str, TokenError> {
    match member(members, name) {
        Some(Json::String(value)) => bounded_protocol_value(value, max_bytes).ok_or(error),
        _ => Err(error),
    }
}

fn require_exact_string(
    members: &[(String, Json)],
    name: &str,
    expected: &str,
    error: TokenError,
) -> Result<(), TokenError> {
    match member(members, name) {
        Some(Json::String(value)) if value == expected => Ok(()),
        _ => Err(error),
    }
}

fn require_sole_audience(members: &[(String, Json)], expected: &str) -> Result<(), TokenError> {
    match member(members, "aud") {
        Some(Json::String(audience)) if audience == expected => Ok(()),
        Some(Json::Array(items)) if items.len() == 1 => match &items[0] {
            Json::String(audience) if audience == expected => Ok(()),
            _ => Err(TokenError::InvalidAudience),
        },
        _ => Err(TokenError::InvalidAudience),
    }
}

fn integer_claim(members: &[(String, Json)], name: &str) -> Result<i64, TokenError> {
    match member(members, name) {
        Some(Json::Number(number)) => number.as_i64().ok_or(TokenError::InvalidTime),
        _ => Err(TokenError::InvalidTime),
    }
}

/// Validate `iat`/`exp`/optional `nbf` against the caller-supplied clock and
/// return the exact, validated `exp` value. Both token classes share this
/// check; only the access-token path retains the returned expiry.
fn validate_clock(members: &[(String, Json)], now_epoch: i64) -> Result<i64, TokenError> {
    let issued_at_raw = integer_claim(members, "iat")?;
    let expiry_raw = integer_claim(members, "exp")?;
    let issued_at = i128::from(issued_at_raw);
    let expiry = i128::from(expiry_raw);
    let now = i128::from(now_epoch);

    let lifetime = expiry - issued_at;
    if lifetime <= 0 || lifetime > MAX_LIFETIME_SECONDS {
        return Err(TokenError::InvalidTime);
    }
    if issued_at > now + CLOCK_SKEW_SECONDS {
        return Err(TokenError::InvalidTime);
    }
    if now >= expiry {
        return Err(TokenError::InvalidTime);
    }
    if member(members, "nbf").is_some() {
        let not_before = i128::from(integer_claim(members, "nbf")?);
        if not_before >= expiry || not_before > now + CLOCK_SKEW_SECONDS {
            return Err(TokenError::InvalidTime);
        }
    }
    Ok(expiry_raw)
}

fn validate_service_scopes(members: &[(String, Json)]) -> Result<(), TokenError> {
    let raw = match member(members, "scope") {
        Some(Json::String(value)) => {
            bounded_scope_value(value, MAX_SCOPE_BYTES).ok_or(TokenError::InvalidScope)?
        }
        _ => return Err(TokenError::InvalidScope),
    };
    let mut granted: Vec<&str> = Vec::new();
    for scope in raw.split(' ') {
        if scope.is_empty() || granted.contains(&scope) {
            return Err(TokenError::InvalidScope);
        }
        granted.push(scope);
    }
    if granted.len() > SERVICE_SCOPES.len() + 1 {
        return Err(TokenError::InvalidScope);
    }
    for required in SERVICE_SCOPES {
        if !granted.contains(&required) {
            return Err(TokenError::InvalidScope);
        }
    }
    for scope in granted {
        if !SERVICE_SCOPES.contains(&scope) && scope != "openid" {
            // Includes offline_access and any other refresh/authority hint.
            return Err(TokenError::InvalidScope);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Token profiles
// ---------------------------------------------------------------------------

struct IdClaims {
    issuer: String,
    authorized_party: String,
    subject: String,
}

struct AccessClaims {
    issuer: String,
    authorized_party: String,
    subject: String,
    session_id: String,
    token_id: String,
    expires_at: i64,
}

fn verify_id_token(
    key: &PinnedSigningKey,
    token: &str,
    expected_nonce: &str,
    now_epoch: i64,
) -> Result<IdClaims, TokenError> {
    let parsed = parse_compact_jws(token)?;
    validate_header(key, parsed.header_members()?, TokenClass::Id)?;
    verify_signature(key, &parsed)?;

    let members = parsed.payload_members()?;
    require_exact_string(members, "iss", ISSUER, TokenError::InvalidIssuer)?;
    require_sole_audience(members, CLIENT_ID)?;
    require_exact_string(
        members,
        "azp",
        CLIENT_ID,
        TokenError::InvalidAuthorizedParty,
    )?;

    let subject = required_protocol_string(
        members,
        "sub",
        MAX_PROTOCOL_VALUE_BYTES,
        TokenError::InvalidSubject,
    )?;

    let nonce =
        required_protocol_string(members, "nonce", MAX_NONCE_BYTES, TokenError::InvalidNonce)?;
    if !ct_eq_bytes(nonce.as_bytes(), expected_nonce.as_bytes()) {
        return Err(TokenError::InvalidNonce);
    }

    let _ = validate_clock(members, now_epoch)?;

    Ok(IdClaims {
        issuer: ISSUER.to_owned(),
        authorized_party: CLIENT_ID.to_owned(),
        subject: subject.to_owned(),
    })
}

fn verify_access_token(
    key: &PinnedSigningKey,
    token: &str,
    now_epoch: i64,
) -> Result<AccessClaims, TokenError> {
    let parsed = parse_compact_jws(token)?;
    validate_header(key, parsed.header_members()?, TokenClass::Access)?;
    verify_signature(key, &parsed)?;

    let members = parsed.payload_members()?;
    require_exact_string(members, "iss", ISSUER, TokenError::InvalidIssuer)?;
    match member(members, "typ") {
        Some(Json::String(typ)) if typ == "Bearer" => {}
        _ => return Err(TokenError::InvalidType),
    }
    require_sole_audience(members, GATEWAY_AUDIENCE)?;
    require_exact_string(
        members,
        "azp",
        CLIENT_ID,
        TokenError::InvalidAuthorizedParty,
    )?;

    let subject = required_protocol_string(
        members,
        "sub",
        MAX_PROTOCOL_VALUE_BYTES,
        TokenError::InvalidSubject,
    )?;
    let session_id = required_protocol_string(
        members,
        "sid",
        MAX_PROTOCOL_VALUE_BYTES,
        TokenError::InvalidSession,
    )?;
    let token_id = required_protocol_string(
        members,
        "jti",
        MAX_PROTOCOL_VALUE_BYTES,
        TokenError::InvalidTokenId,
    )?;
    validate_service_scopes(members)?;
    let expires_at = validate_clock(members, now_epoch)?;

    Ok(AccessClaims {
        issuer: ISSUER.to_owned(),
        authorized_party: CLIENT_ID.to_owned(),
        subject: subject.to_owned(),
        session_id: session_id.to_owned(),
        token_id: token_id.to_owned(),
        expires_at,
    })
}

/// The coupled result of verifying both token classes against the same pinned
/// key. Deliberately no `Debug`, no `Serialize`, no `Clone`, and no raw token:
/// only the identifiers needed for `(issuer, sub, azp, sid, jti)` binding and
/// the validated access-token expiry.
pub struct VerifiedPair {
    key_id: String,
    subject: String,
    session_id: String,
    token_id: String,
    access_expires_at: i64,
}

impl VerifiedPair {
    /// Immutable pinned `kid` that signed both tokens.
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Exact `sub`, identical in both tokens.
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// Signed access-token `sid`. Not a gateway generation.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Signed access-token `jti`.
    pub fn token_id(&self) -> &str {
        &self.token_id
    }

    /// Exact `exp` (UTC epoch seconds) of the access token that passed the
    /// verifier's clock check. This is the access token's value, never the ID
    /// token's. It is not proof of current authorization: the caller must
    /// re-check its own clock before using the pair later.
    pub fn access_expires_at(&self) -> i64 {
        self.access_expires_at
    }
}

impl Drop for VerifiedPair {
    fn drop(&mut self) {
        self.key_id.zeroize();
        self.subject.zeroize();
        self.session_id.zeroize();
        self.token_id.zeroize();
    }
}

/// Verify an ID token and an access token as one coupled qualification pair.
///
/// `expected_nonce` is the caller's one-time authorization-request nonce. This
/// function compares it in constant time but cannot enforce one-time use or
/// consumption; that is the caller's responsibility. `now_epoch` is UTC epoch
/// seconds from the caller's (verified) clock; the crate performs no clock
/// reads of its own.
pub fn verify_pair(
    key: &PinnedSigningKey,
    id_token: &str,
    access_token: &str,
    expected_nonce: &str,
    now_epoch: i64,
) -> Result<VerifiedPair, TokenError> {
    if now_epoch < 0 {
        return Err(TokenError::InvalidTime);
    }
    if bounded_protocol_value(expected_nonce, MAX_NONCE_BYTES).is_none() {
        return Err(TokenError::InvalidNonce);
    }
    if ct_eq_bytes(id_token.as_bytes(), access_token.as_bytes()) {
        return Err(TokenError::PairMismatch);
    }

    let id_claims = verify_id_token(key, id_token, expected_nonce, now_epoch)?;
    let access_claims = verify_access_token(key, access_token, now_epoch)?;

    if !ct_eq_bytes(id_claims.issuer.as_bytes(), access_claims.issuer.as_bytes())
        || !ct_eq_bytes(
            id_claims.authorized_party.as_bytes(),
            access_claims.authorized_party.as_bytes(),
        )
        || !ct_eq_bytes(
            id_claims.subject.as_bytes(),
            access_claims.subject.as_bytes(),
        )
    {
        return Err(TokenError::PairMismatch);
    }

    Ok(VerifiedPair {
        key_id: key.kid.clone(),
        subject: id_claims.subject,
        session_id: access_claims.session_id,
        token_id: access_claims.token_id,
        access_expires_at: access_claims.expires_at,
    })
}
