//! Pure codec for the sealed local qualification gateway response documents.
//!
//! This module is a parser, not an authority and not a transport. It accepts
//! caller-supplied response bytes and either refuses them with a fixed,
//! payload-free error or returns the minimum typed values a later client needs.
//! It performs no I/O: no socket, TLS handshake, HTTP request, bearer handling,
//! cancellation, dispatch, retry, SSE decode, replay-suffix decode, request-URL
//! construction, file read, environment read, clock read or logging. It never
//! proves that a write committed and never turns a response into authority.
//!
//! # Documents
//!
//! * [`parse_bootstrap`] validates the sole `POST /desktop/v1/session` success
//!   document (`{"account_id","generation"}`), returning a typed [`AccountId`]
//!   and [`GatewayGeneration`].
//! * [`parse_access`] validates `GET /desktop/v1/access` and returns exactly one
//!   of the five frozen shapes: `ready` (with the pinned model alias and the
//!   current text policy version), `preview_not_enabled`, `preview_expired`,
//!   `consent_required` and `service_paused` (the last two with the exact
//!   current text policy version).
//! * [`parse_consent`] validates `POST /desktop/v1/consent/text` and requires
//!   the durable acknowledgement to name the exact policy version the caller
//!   consented to. Consent acceptance is not a grant; this module confers no
//!   eligibility.
//! * [`parse_revoke`] validates `POST /desktop/v1/session/revoke` and requires
//!   the acknowledgement to name the exact requested operation UUID and
//!   generation. A missing, mismatched or truncated document is unconfirmed; it
//!   never proves that the write did not happen, and no retry may be inferred.
//! * [`encode_revoke_request`] renders the exact bounded revoke request body
//!   with only `operation_id` and `expected_generation`, both typed wrappers.
//! * [`parse_refusal`] validates the fixed content-free error documents and
//!   their exact endpoint-scoped HTTP status/code pairs. Inference may also
//!   return `409 request_conflict` with one bounded duplicate status; consent
//!   and replay accept only the code-only conflict document.
//!
//! # Wire hardening
//!
//! Every document is at most [`MAX_WIRE_BYTES`] bytes, matching the gateway's
//! own 1 KiB consent/revoke body ceiling and comfortably above every frozen
//! response. JSON is parsed into a duplicate-aware tree: the root must be one
//! object, duplicate member names are refused at any nesting level (including
//! escaped spellings that decode to the same name), unknown members are
//! refused, a JSON `null` is never treated as an absent member, and positional
//! arrays are never accepted in place of named objects. There is no untyped
//! last-wins `Value` and no normalization of returned identifiers or versions.
//! Nesting depth, member counts, array items, member-name length and string
//! length are all bounded.
//!
//! # Out of scope
//!
//! SSE frame decoding, terminal/EOF completion, replay suffix decoding, request
//! URL construction, HTTP/reqwest transport, bearer custody, cancellation,
//! dispatch, retry policy, `502 provider_failed` (absent from this sealed
//! gateway) and any general HTTP status/code mapping remain with the caller.
//! The module never infers "no dispatch" from a transport outcome.
//!
//! # Errors
//!
//! Every refusal is a fixed [`GatewayWireError`]. No error, `Display` or
//! `Debug` output carries response bytes, identifiers, versions or status text.

#![forbid(unsafe_code)]

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Serialize;

/// Hard upper bound for one gateway response document.
///
/// The frozen gateway decodes request bodies with a 1,024-byte ceiling
/// (`gateway_https.MAX_BODY_BYTES`, `preview_wire_codec.MAX_CONSENT_BYTES`);
/// every real response document is far smaller.
pub(crate) const MAX_WIRE_BYTES: usize = 1_024;

/// Pinned model alias returned only for a `ready` access status.
pub(crate) const MODEL_ALIAS: &str = "kelp-preview-local";

/// Maximum accepted policy version characters, matching
/// `preview_wire_codec.MAX_POLICY_VERSION_CHARS`.
pub(crate) const MAX_POLICY_VERSION_CHARS: usize = 64;

/// Maximum accepted JSON nesting below the root value.
const MAX_JSON_DEPTH: usize = 8;
/// Maximum accepted members in one JSON object.
const MAX_OBJECT_MEMBERS: usize = 8;
/// Maximum accepted items in one JSON array.
const MAX_ARRAY_ITEMS: usize = 8;
/// Maximum accepted JSON member-name length.
const MAX_MEMBER_NAME_BYTES: usize = 64;

/// Fixed, payload-free refusal for one gateway wire document.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatewayWireError {
    /// The input exceeds [`MAX_WIRE_BYTES`].
    InputTooLarge,
    /// The input is not one strict JSON UTF-8 document within the bounds, or
    /// the root value is not an object.
    MalformedJson,
    /// A JSON object repeated a member name at some nesting level.
    DuplicateMember,
    /// A JSON object contains a member this document does not allow.
    UnexpectedMember,
    /// A required member is absent.
    MissingMember,
    /// A member is present with the wrong JSON type, including explicit `null`
    /// where a string or absence is required.
    InvalidFieldType,
    /// An account identifier is not the sealed synthetic account's canonical
    /// lowercase RFC 4122 UUIDv4 spelling.
    InvalidAccountId,
    /// A generation or operation value is not canonical lowercase RFC 4122
    /// UUIDv4.
    InvalidUuid,
    /// A policy version is not the bounded printable ASCII shape.
    InvalidPolicyVersion,
    /// An access status is not one of the five frozen values.
    UnexpectedStatus,
    /// An access document carries members that its status does not permit.
    AccessShapeMismatch,
    /// The durable consent acknowledgement names another policy version.
    ConsentVersionMismatch,
    /// The revoke acknowledgement does not bind the requested operation and
    /// generation with status `revoked`.
    RevokeAcknowledgementMismatch,
    /// An HTTP status/code pair is not the exact document this endpoint can
    /// return, or a duplicate status is attached where it is not allowed.
    UnsupportedRefusal,
}

impl GatewayWireError {
    /// Stable, non-secret code suitable for logs or transport.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::InputTooLarge => "input_too_large",
            Self::MalformedJson => "malformed_json",
            Self::DuplicateMember => "duplicate_member",
            Self::UnexpectedMember => "unexpected_member",
            Self::MissingMember => "missing_member",
            Self::InvalidFieldType => "invalid_field_type",
            Self::InvalidAccountId => "invalid_account_id",
            Self::InvalidUuid => "invalid_uuid",
            Self::InvalidPolicyVersion => "invalid_policy_version",
            Self::UnexpectedStatus => "unexpected_status",
            Self::AccessShapeMismatch => "access_shape_mismatch",
            Self::ConsentVersionMismatch => "consent_version_mismatch",
            Self::RevokeAcknowledgementMismatch => "revoke_acknowledgement_mismatch",
            Self::UnsupportedRefusal => "unsupported_refusal",
        }
    }
}

impl fmt::Display for GatewayWireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for GatewayWireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "GatewayWireError({})", self.code())
    }
}

impl std::error::Error for GatewayWireError {}

// ---------------------------------------------------------------------------
// Canonical UUIDv4
// ---------------------------------------------------------------------------

/// Exactly canonical lowercase RFC 4122 UUIDv4, with no braces, URN prefix or
/// alternate spelling.
fn is_canonical_uuid4(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        14 => *byte == b'4',
        19 => matches!(*byte, b'8' | b'9' | b'a' | b'b'),
        _ => byte.is_ascii_digit() || matches!(*byte, b'a'..=b'f'),
    })
}

// ---------------------------------------------------------------------------
// Bounded, duplicate-aware JSON
// ---------------------------------------------------------------------------

/// Minimal JSON tree that records duplicate object members instead of silently
/// collapsing them. There is no untyped last-wins `serde_json::Value`.
enum Json {
    Null,
    Bool(bool),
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

fn check_bounds(value: &Json, depth: usize) -> Result<(), GatewayWireError> {
    if depth > MAX_JSON_DEPTH {
        return Err(GatewayWireError::MalformedJson);
    }
    match value {
        Json::Null | Json::Bool(_) | Json::Number(_) => Ok(()),
        Json::String(text) => {
            if text.len() > MAX_WIRE_BYTES {
                Err(GatewayWireError::MalformedJson)
            } else {
                Ok(())
            }
        }
        Json::Array(items) => {
            if items.len() > MAX_ARRAY_ITEMS {
                return Err(GatewayWireError::MalformedJson);
            }
            for item in items {
                check_bounds(item, depth + 1)?;
            }
            Ok(())
        }
        Json::Object { members, duplicate } => {
            if *duplicate {
                return Err(GatewayWireError::DuplicateMember);
            }
            if members.len() > MAX_OBJECT_MEMBERS {
                return Err(GatewayWireError::MalformedJson);
            }
            for (name, member) in members {
                if name.is_empty() || name.len() > MAX_MEMBER_NAME_BYTES {
                    return Err(GatewayWireError::MalformedJson);
                }
                check_bounds(member, depth + 1)?;
            }
            Ok(())
        }
    }
}

/// Bound, parse and require one strict JSON object root.
fn parse_root_object(bytes: &[u8]) -> Result<Vec<(String, Json)>, GatewayWireError> {
    if bytes.is_empty() {
        return Err(GatewayWireError::MalformedJson);
    }
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(GatewayWireError::InputTooLarge);
    }
    let value: Json = serde_json::from_slice(bytes).map_err(|_| GatewayWireError::MalformedJson)?;
    check_bounds(&value, 0)?;
    match value {
        Json::Object { members, duplicate } => {
            if duplicate {
                Err(GatewayWireError::DuplicateMember)
            } else {
                Ok(members)
            }
        }
        _ => Err(GatewayWireError::MalformedJson),
    }
}

fn member<'a>(members: &'a [(String, Json)], name: &str) -> Option<&'a Json> {
    members
        .iter()
        .find(|(member_name, _)| member_name == name)
        .map(|(_, value)| value)
}

fn has_member(members: &[(String, Json)], name: &str) -> bool {
    member(members, name).is_some()
}

/// Require exactly `expected` members: every required one present, nothing
/// else. A missing required member is reported before an unknown one.
fn require_exact_members(
    members: &[(String, Json)],
    expected: &[&str],
) -> Result<(), GatewayWireError> {
    for name in expected {
        if !has_member(members, name) {
            return Err(GatewayWireError::MissingMember);
        }
    }
    for (name, _) in members {
        if !expected.contains(&name.as_str()) {
            return Err(GatewayWireError::UnexpectedMember);
        }
    }
    Ok(())
}

fn string_member<'a>(
    members: &'a [(String, Json)],
    name: &str,
) -> Result<&'a str, GatewayWireError> {
    match member(members, name) {
        Some(Json::String(value)) => Ok(value.as_str()),
        Some(_) => Err(GatewayWireError::InvalidFieldType),
        None => Err(GatewayWireError::MissingMember),
    }
}

fn optional_string_member<'a>(
    members: &'a [(String, Json)],
    name: &str,
) -> Result<Option<&'a str>, GatewayWireError> {
    match member(members, name) {
        None => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(GatewayWireError::InvalidFieldType),
    }
}

// ---------------------------------------------------------------------------
// Typed identifiers and versions
// ---------------------------------------------------------------------------

/// The gateway's synthetic account identifier.
///
/// Exactly canonical lowercase RFC 4122 UUIDv4, as required by the sealed
/// candidate and provisioned by `gateway_stream_interop.py`. The gateway core
/// supports a broader opaque-ID grammar; this boundary deliberately does not.
/// This is never a caller selector.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccountId(String);

impl AccountId {
    /// Validate one canonical lowercase UUIDv4 account identifier.
    pub(crate) fn parse(raw: &str) -> Result<Self, GatewayWireError> {
        if is_canonical_uuid4(raw) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(GatewayWireError::InvalidAccountId)
        }
    }

    /// The exact accepted spelling.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AccountId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccountId(..)")
    }
}

/// A server-issued gateway generation.
///
/// Exactly canonical lowercase RFC 4122 UUIDv4. A distinct type so it cannot be
/// passed where an operation ID or an arbitrary string is expected.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct GatewayGeneration(String);

impl GatewayGeneration {
    /// Validate one canonical lowercase UUIDv4.
    pub(crate) fn parse(raw: &str) -> Result<Self, GatewayWireError> {
        if is_canonical_uuid4(raw) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(GatewayWireError::InvalidUuid)
        }
    }

    /// The exact accepted spelling.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for GatewayGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("GatewayGeneration(..)")
    }
}

/// A caller-minted self-revocation operation identifier.
///
/// Exactly canonical lowercase RFC 4122 UUIDv4, and a distinct type from
/// [`GatewayGeneration`] so neither role can be silently substituted.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RevocationOperation(String);

impl RevocationOperation {
    /// Validate one canonical lowercase UUIDv4.
    pub(crate) fn parse(raw: &str) -> Result<Self, GatewayWireError> {
        if is_canonical_uuid4(raw) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(GatewayWireError::InvalidUuid)
        }
    }

    /// The exact accepted spelling.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RevocationOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RevocationOperation(..)")
    }
}

/// One bounded printable ASCII policy version.
///
/// Exactly `preview_wire_codec.parse_consent_body`: 1..=64 characters, ASCII,
/// no whitespace and no control characters. Bytes are preserved verbatim.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PolicyVersion(String);

impl PolicyVersion {
    /// Validate one exact policy version.
    pub(crate) fn parse(raw: &str) -> Result<Self, GatewayWireError> {
        let count = raw.chars().count();
        let printable_ascii = raw.bytes().all(|byte| byte > 0x20 && byte != 0x7F);
        if (1..=MAX_POLICY_VERSION_CHARS).contains(&count) && raw.is_ascii() && printable_ascii {
            Ok(Self(raw.to_owned()))
        } else {
            Err(GatewayWireError::InvalidPolicyVersion)
        }
    }

    /// The exact accepted spelling.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PolicyVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PolicyVersion(..)")
    }
}

// ---------------------------------------------------------------------------
// Success documents
// ---------------------------------------------------------------------------

/// The sole bootstrap success document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayBootstrap {
    account_id: AccountId,
    generation: GatewayGeneration,
}

impl GatewayBootstrap {
    /// The exact synthetic account UUID.
    pub(crate) fn account_id(&self) -> &AccountId {
        &self.account_id
    }

    /// The exact server-issued generation.
    pub(crate) fn generation(&self) -> &GatewayGeneration {
        &self.generation
    }
}

/// The five frozen `/desktop/v1/access` shapes.
///
/// Variants carry the members the frozen server emits for that status and
/// nothing else; the model alias is validated as [`MODEL_ALIAS`] and not
/// returned because it is a compile-time constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GatewayAccess {
    /// Eligible; carries the exact current text policy version.
    Ready { text_policy_version: PolicyVersion },
    /// No live grant; no other member is emitted.
    PreviewNotEnabled,
    /// The grant expired; no other member is emitted.
    PreviewExpired,
    /// Consent is missing or stale; carries the current text policy version.
    ConsentRequired { text_policy_version: PolicyVersion },
    /// The service is paused; carries the current text policy version.
    ServicePaused { text_policy_version: PolicyVersion },
}

/// The durable consent acknowledgement. It names the accepted version only; it
/// does not grant eligibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayConsent {
    policy_version: PolicyVersion,
}

impl GatewayConsent {
    /// The exact policy version the gateway durably acknowledged.
    pub(crate) fn policy_version(&self) -> &PolicyVersion {
        &self.policy_version
    }
}

/// The durable self-revocation acknowledgement, bound to the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayRevoke {
    operation_id: RevocationOperation,
    generation: GatewayGeneration,
}

impl GatewayRevoke {
    /// The exact acknowledged operation identifier.
    pub(crate) fn operation_id(&self) -> &RevocationOperation {
        &self.operation_id
    }

    /// The exact acknowledged generation.
    pub(crate) fn generation(&self) -> &GatewayGeneration {
        &self.generation
    }
}

/// Validate the `POST /desktop/v1/session` success document.
pub(crate) fn parse_bootstrap(body: &[u8]) -> Result<GatewayBootstrap, GatewayWireError> {
    let members = parse_root_object(body)?;
    require_exact_members(&members, &["account_id", "generation"])?;
    let account_id = AccountId::parse(string_member(&members, "account_id")?)?;
    let generation = GatewayGeneration::parse(string_member(&members, "generation")?)?;
    Ok(GatewayBootstrap {
        account_id,
        generation,
    })
}

/// Validate the `GET /desktop/v1/access` success document.
pub(crate) fn parse_access(body: &[u8]) -> Result<GatewayAccess, GatewayWireError> {
    let members = parse_root_object(body)?;
    for (name, _) in &members {
        if !matches!(name.as_str(), "status" | "model" | "text_policy_version") {
            return Err(GatewayWireError::UnexpectedMember);
        }
    }
    let status = string_member(&members, "status")?;
    match status {
        "ready" => {
            let model = string_member(&members, "model")?;
            if model != MODEL_ALIAS {
                return Err(GatewayWireError::AccessShapeMismatch);
            }
            let version = PolicyVersion::parse(string_member(&members, "text_policy_version")?)?;
            Ok(GatewayAccess::Ready {
                text_policy_version: version,
            })
        }
        "consent_required" | "service_paused" => {
            if has_member(&members, "model") {
                return Err(GatewayWireError::AccessShapeMismatch);
            }
            let version = PolicyVersion::parse(string_member(&members, "text_policy_version")?)?;
            if status == "consent_required" {
                Ok(GatewayAccess::ConsentRequired {
                    text_policy_version: version,
                })
            } else {
                Ok(GatewayAccess::ServicePaused {
                    text_policy_version: version,
                })
            }
        }
        "preview_not_enabled" | "preview_expired" => {
            if has_member(&members, "model") || has_member(&members, "text_policy_version") {
                return Err(GatewayWireError::AccessShapeMismatch);
            }
            if status == "preview_not_enabled" {
                Ok(GatewayAccess::PreviewNotEnabled)
            } else {
                Ok(GatewayAccess::PreviewExpired)
            }
        }
        _ => Err(GatewayWireError::UnexpectedStatus),
    }
}

/// Validate the `POST /desktop/v1/consent/text` acknowledgement and require the
/// exact policy version the caller consented to.
pub(crate) fn parse_consent(
    body: &[u8],
    expected: &PolicyVersion,
) -> Result<GatewayConsent, GatewayWireError> {
    let members = parse_root_object(body)?;
    require_exact_members(&members, &["status", "policy_version"])?;
    if string_member(&members, "status")? != "accepted" {
        return Err(GatewayWireError::UnexpectedStatus);
    }
    let version = PolicyVersion::parse(string_member(&members, "policy_version")?)?;
    if &version != expected {
        return Err(GatewayWireError::ConsentVersionMismatch);
    }
    Ok(GatewayConsent {
        policy_version: version,
    })
}

/// Validate the `POST /desktop/v1/session/revoke` acknowledgement and require
/// the exact requested operation and generation.
pub(crate) fn parse_revoke(
    body: &[u8],
    expected_operation: &RevocationOperation,
    expected_generation: &GatewayGeneration,
) -> Result<GatewayRevoke, GatewayWireError> {
    let members = parse_root_object(body)?;
    require_exact_members(&members, &["status", "operation_id", "generation"])?;
    if string_member(&members, "status")? != "revoked" {
        return Err(GatewayWireError::UnexpectedStatus);
    }
    let operation_id = RevocationOperation::parse(string_member(&members, "operation_id")?)?;
    let generation = GatewayGeneration::parse(string_member(&members, "generation")?)?;
    if &operation_id != expected_operation || &generation != expected_generation {
        return Err(GatewayWireError::RevokeAcknowledgementMismatch);
    }
    Ok(GatewayRevoke {
        operation_id,
        generation,
    })
}

/// The exact revoke request document; only these two keys are ever rendered.
#[derive(Serialize)]
struct RevokeRequest<'a> {
    operation_id: &'a str,
    expected_generation: &'a str,
}

/// Render the exact revoke request body from the two typed values.
pub(crate) fn encode_revoke_request(
    operation: &RevocationOperation,
    generation: &GatewayGeneration,
) -> Result<Vec<u8>, GatewayWireError> {
    let request = RevokeRequest {
        operation_id: operation.as_str(),
        expected_generation: generation.as_str(),
    };
    let bytes = serde_json::to_vec(&request).map_err(|_| GatewayWireError::MalformedJson)?;
    if bytes.is_empty() || bytes.len() > MAX_WIRE_BYTES {
        return Err(GatewayWireError::InputTooLarge);
    }
    Ok(bytes)
}

/// One gateway endpoint whose refusal documents this codec validates.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatewayEndpoint {
    /// `POST /desktop/v1/session`.
    Bootstrap,
    /// `GET /desktop/v1/access`.
    Access,
    /// `POST /desktop/v1/consent/text`.
    Consent,
    /// `POST /desktop/v1/inference/chat`.
    Inference,
    /// `GET /desktop/v1/inference/chat/{request_id}/events`.
    Replay,
    /// `POST /desktop/v1/session/revoke`.
    Revoke,
}

impl fmt::Debug for GatewayEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Bootstrap => "GatewayEndpoint(Bootstrap)",
            Self::Access => "GatewayEndpoint(Access)",
            Self::Consent => "GatewayEndpoint(Consent)",
            Self::Inference => "GatewayEndpoint(Inference)",
            Self::Replay => "GatewayEndpoint(Replay)",
            Self::Revoke => "GatewayEndpoint(Revoke)",
        })
    }
}

/// The bounded existing-status value on an inference duplicate conflict.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DuplicateStatus {
    /// A reservation exists and has not been dispatched.
    Reserved,
    /// A durable dispatch exists.
    Dispatched,
    /// A committed terminal outcome exists.
    Settled,
    /// Settlement is unknown.
    Uncertain,
    /// A reservation was released without dispatch.
    Released,
}

impl DuplicateStatus {
    /// Accept only the five frozen duplicate statuses.
    fn parse(raw: &str) -> Result<Self, GatewayWireError> {
        match raw {
            "reserved" => Ok(Self::Reserved),
            "dispatched" => Ok(Self::Dispatched),
            "settled" => Ok(Self::Settled),
            "uncertain" => Ok(Self::Uncertain),
            "released" => Ok(Self::Released),
            _ => Err(GatewayWireError::UnsupportedRefusal),
        }
    }

    /// The exact wire spelling.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Dispatched => "dispatched",
            Self::Settled => "settled",
            Self::Uncertain => "uncertain",
            Self::Released => "released",
        }
    }
}

impl fmt::Debug for DuplicateStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "DuplicateStatus({})", self.as_str())
    }
}

/// One exact endpoint-scoped refusal document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatewayRefusal {
    /// `400 invalid_request`.
    InvalidRequest,
    /// `401 invalid_token`.
    InvalidToken,
    /// `401 session_expired`.
    SessionExpired,
    /// `403 preview_not_enabled`.
    PreviewNotEnabled,
    /// `403 preview_expired`.
    PreviewExpired,
    /// `403 consent_required`.
    ConsentRequired,
    /// `409 revocation_denied`.
    RevocationDenied,
    /// `409 request_conflict` without a status member.
    Conflict,
    /// `409 request_conflict` with one bounded duplicate status.
    Duplicate(DuplicateStatus),
    /// `429 temporarily_limited`.
    TemporarilyLimited,
    /// `503 service_paused`.
    ServicePaused,
    /// `503 service_unavailable`.
    ServiceUnavailable,
}

impl GatewayRefusal {
    /// The exact HTTP status this document requires.
    pub(crate) const fn status(self) -> u16 {
        match self {
            Self::InvalidRequest => 400,
            Self::InvalidToken | Self::SessionExpired => 401,
            Self::PreviewNotEnabled | Self::PreviewExpired | Self::ConsentRequired => 403,
            Self::RevocationDenied | Self::Conflict | Self::Duplicate(_) => 409,
            Self::TemporarilyLimited => 429,
            Self::ServicePaused | Self::ServiceUnavailable => 503,
        }
    }

    /// The exact fixed body code.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidToken => "invalid_token",
            Self::SessionExpired => "session_expired",
            Self::PreviewNotEnabled => "preview_not_enabled",
            Self::PreviewExpired => "preview_expired",
            Self::ConsentRequired => "consent_required",
            Self::RevocationDenied => "revocation_denied",
            Self::Conflict | Self::Duplicate(_) => "request_conflict",
            Self::TemporarilyLimited => "temporarily_limited",
            Self::ServicePaused => "service_paused",
            Self::ServiceUnavailable => "service_unavailable",
        }
    }

    /// The bounded duplicate status, when this refusal carries one.
    pub(crate) const fn duplicate_status(self) -> Option<DuplicateStatus> {
        match self {
            Self::Duplicate(status) => Some(status),
            _ => None,
        }
    }
}

/// Whether this exact refusal is part of the frozen endpoint's surface.
fn endpoint_accepts(endpoint: GatewayEndpoint, refusal: GatewayRefusal) -> bool {
    match refusal {
        GatewayRefusal::InvalidRequest
        | GatewayRefusal::InvalidToken
        | GatewayRefusal::ServiceUnavailable => true,
        GatewayRefusal::SessionExpired => endpoint != GatewayEndpoint::Revoke,
        GatewayRefusal::PreviewNotEnabled => matches!(
            endpoint,
            GatewayEndpoint::Bootstrap | GatewayEndpoint::Inference
        ),
        GatewayRefusal::PreviewExpired
        | GatewayRefusal::ConsentRequired
        | GatewayRefusal::TemporarilyLimited
        | GatewayRefusal::ServicePaused => endpoint == GatewayEndpoint::Inference,
        GatewayRefusal::RevocationDenied => endpoint == GatewayEndpoint::Revoke,
        GatewayRefusal::Conflict => matches!(
            endpoint,
            GatewayEndpoint::Consent | GatewayEndpoint::Inference | GatewayEndpoint::Replay
        ),
        GatewayRefusal::Duplicate(_) => endpoint == GatewayEndpoint::Inference,
    }
}

/// Validate one fixed error document against the exact endpoint-scoped pair.
pub(crate) fn parse_refusal(
    endpoint: GatewayEndpoint,
    http_status: u16,
    body: &[u8],
) -> Result<GatewayRefusal, GatewayWireError> {
    let members = parse_root_object(body)?;
    if !has_member(&members, "code") {
        return Err(GatewayWireError::MissingMember);
    }
    for (name, _) in &members {
        if !matches!(name.as_str(), "code" | "status") {
            return Err(GatewayWireError::UnexpectedMember);
        }
    }
    let code = string_member(&members, "code")?;
    let duplicate = optional_string_member(&members, "status")?;

    let refusal = match (http_status, code) {
        (400, "invalid_request") => GatewayRefusal::InvalidRequest,
        (401, "invalid_token") => GatewayRefusal::InvalidToken,
        (401, "session_expired") => GatewayRefusal::SessionExpired,
        (403, "preview_not_enabled") => GatewayRefusal::PreviewNotEnabled,
        (403, "preview_expired") => GatewayRefusal::PreviewExpired,
        (403, "consent_required") => GatewayRefusal::ConsentRequired,
        (409, "revocation_denied") => GatewayRefusal::RevocationDenied,
        (409, "request_conflict") => GatewayRefusal::Conflict,
        (429, "temporarily_limited") => GatewayRefusal::TemporarilyLimited,
        (503, "service_paused") => GatewayRefusal::ServicePaused,
        (503, "service_unavailable") => GatewayRefusal::ServiceUnavailable,
        _ => return Err(GatewayWireError::UnsupportedRefusal),
    };

    let refusal = match duplicate {
        None => refusal,
        Some(raw) => {
            if refusal != GatewayRefusal::Conflict || endpoint != GatewayEndpoint::Inference {
                return Err(GatewayWireError::UnsupportedRefusal);
            }
            GatewayRefusal::Duplicate(DuplicateStatus::parse(raw)?)
        }
    };

    if endpoint_accepts(endpoint, refusal) {
        Ok(refusal)
    } else {
        Err(GatewayWireError::UnsupportedRefusal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GatewayWireError::*;

    const ACCOUNT: &str = "84a0fe28-a0f3-47d8-b220-11ad5cabaf95";
    const ACCOUNT_2: &str = "3f6c2b90-5d1e-4a7c-9e02-6b8d4f1a2c35";
    const GENERATION: &str = "01234567-89ab-4cde-8f01-23456789abcd";
    const GENERATION_2: &str = "fedcba98-7654-4321-8fed-cba987654321";
    const OPERATION: &str = "11111111-2222-4333-8444-555555555555";
    const OPERATION_2: &str = "aaaaaaaa-bbbb-4ccc-9ddd-eeeeeeeeeeee";
    const VERSION: &str = "kelp-text-2026-11-30";

    fn bootstrap_json(account: &str, generation: &str) -> String {
        format!(r#"{{"account_id":"{account}","generation":"{generation}"}}"#)
    }

    #[test]
    fn bootstrap_requires_canonical_lowercase_uuid4_account() {
        let parsed = parse_bootstrap(bootstrap_json(ACCOUNT, GENERATION).as_bytes()).unwrap();
        assert_eq!(parsed.account_id().as_str(), ACCOUNT);
        assert_eq!(parsed.generation().as_str(), GENERATION);
        assert!(parse_bootstrap(bootstrap_json(ACCOUNT_2, GENERATION).as_bytes()).is_ok());

        let rejected = [
            "acct-a",
            "Acct-a",
            "ab",
            "acct.a",
            "acct/a",
            "a1_",
            "",
            "84A0FE28-A0F3-47D8-B220-11AD5CABAF95",
            "{84a0fe28-a0f3-47d8-b220-11ad5cabaf95}",
            "urn:uuid:84a0fe28-a0f3-47d8-b220-11ad5cabaf95",
            "84a0fe28-a0f3-17d8-b220-11ad5cabaf95",
            "84a0fe28-a0f3-47d8-7220-11ad5cabaf95",
            "84a0fe28-a0f3-47d8-c220-11ad5cabaf95",
            "84a0fe28a0f347d8b22011ad5cabaf95",
        ];
        for account in rejected {
            assert_eq!(
                parse_bootstrap(bootstrap_json(account, GENERATION).as_bytes()).unwrap_err(),
                InvalidAccountId,
                "{account}"
            );
        }
    }

    #[test]
    fn account_id_accepts_only_canonical_lowercase_uuid4() {
        for raw in [ACCOUNT, ACCOUNT_2] {
            let parsed = AccountId::parse(raw).unwrap();
            assert_eq!(parsed.as_str(), raw);
        }
        for variant in ["8", "9", "a", "b"] {
            let raw = format!("84a0fe28-a0f3-47d8-{variant}220-11ad5cabaf95");
            assert!(AccountId::parse(&raw).is_ok(), "{raw}");
        }
        for hyphen in [8usize, 13, 18, 23] {
            let mut raw = ACCOUNT.as_bytes().to_vec();
            raw[hyphen] = b'x';
            assert_eq!(
                AccountId::parse(std::str::from_utf8(&raw).unwrap()).unwrap_err(),
                InvalidAccountId,
                "{raw:?}"
            );
        }
        let rejected = [
            "acct-a",
            "Acct-a",
            "ab",
            "acct.a",
            "acct/a",
            "a1_",
            "",
            "84a0fe28-a0f3-47d8-b220-11ad5cabaf9",
            "84a0fe28-a0f3-47d8-b220-11ad5cabaf955",
            "84a0fe28-a0f3-47d8-b220-11ad5cabaf9g",
            "84a0fe28a0f347d8b22011ad5cabaf95",
            "84A0FE28-A0F3-47D8-B220-11AD5CABAF95",
            "{84a0fe28-a0f3-47d8-b220-11ad5cabaf95}",
            "urn:uuid:84a0fe28-a0f3-47d8-b220-11ad5cabaf95",
            "84a0fe28-a0f3-17d8-b220-11ad5cabaf95",
            "84a0fe28-a0f3-47d8-7220-11ad5cabaf95",
            "84a0fe28-a0f3-47d8-c220-11ad5cabaf95",
            "84a0fe28-a0f3-47d8-1220-11ad5cabaf95",
            "00000000-0000-0000-0000-000000000000",
        ];
        for raw in rejected {
            assert_eq!(
                AccountId::parse(raw).unwrap_err(),
                InvalidAccountId,
                "{raw}"
            );
        }
    }

    #[test]
    fn bootstrap_accepts_exact_document() {
        let parsed = parse_bootstrap(bootstrap_json(ACCOUNT, GENERATION).as_bytes()).unwrap();
        assert_eq!(parsed.account_id().as_str(), ACCOUNT);
        assert_eq!(parsed.generation().as_str(), GENERATION);
    }

    #[test]
    fn bootstrap_rejects_unknown_duplicate_null_array_and_bad_ids() {
        let cases = [
            (
                bootstrap_json(ACCOUNT, GENERATION).replace('}', r#","extra":1}"#),
                UnexpectedMember,
            ),
            (
                format!(
                    r#"{{"account_id":"{ACCOUNT}","account_id":"{ACCOUNT_2}","generation":"{GENERATION}"}}"#
                ),
                DuplicateMember,
            ),
            (
                format!(
                    r#"{{"account_id":"{ACCOUNT}","\u0067eneration":"{GENERATION}","generation":"{GENERATION}"}}"#
                ),
                DuplicateMember,
            ),
            (format!(r#"{{"account_id":"{ACCOUNT}"}}"#), MissingMember),
            (
                format!(r#"{{"account_id":"{ACCOUNT}","generation":null}}"#),
                InvalidFieldType,
            ),
            (
                format!(r#"{{"account_id":5,"generation":"{GENERATION}"}}"#),
                InvalidFieldType,
            ),
            (format!(r#"["{ACCOUNT}","{GENERATION}"]"#), MalformedJson),
            (
                format!(
                    r#"{{"account_id":"{ACCOUNT}","generation":"{}"}}"#,
                    GENERATION.to_uppercase()
                ),
                InvalidUuid,
            ),
            (
                format!(
                    r#"{{"account_id":"{ACCOUNT}","generation":"01234567-89ab-1cde-8f01-23456789abcd"}}"#
                ),
                InvalidUuid,
            ),
            (
                format!(
                    r#"{{"account_id":"{ACCOUNT}","generation":"01234567-89ab-4cde-7f01-23456789abcd"}}"#
                ),
                InvalidUuid,
            ),
            (
                format!(r#"{{"account_id":"{ACCOUNT}","generation":"{{{GENERATION}}}"}}"#),
                InvalidUuid,
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(
                parse_bootstrap(body.as_bytes()).unwrap_err(),
                expected,
                "{body}"
            );
        }
    }

    #[test]
    fn access_accepts_all_five_frozen_shapes() {
        let ready = format!(
            r#"{{"status":"ready","model":"{MODEL_ALIAS}","text_policy_version":"{VERSION}"}}"#
        );
        assert_eq!(
            parse_access(ready.as_bytes()).unwrap(),
            GatewayAccess::Ready {
                text_policy_version: PolicyVersion::parse(VERSION).unwrap()
            }
        );
        assert_eq!(
            parse_access(br#"{"status":"preview_not_enabled"}"#).unwrap(),
            GatewayAccess::PreviewNotEnabled
        );
        assert_eq!(
            parse_access(br#"{"status":"preview_expired"}"#).unwrap(),
            GatewayAccess::PreviewExpired
        );
        let consent =
            format!(r#"{{"status":"consent_required","text_policy_version":"{VERSION}"}}"#);
        assert_eq!(
            parse_access(consent.as_bytes()).unwrap(),
            GatewayAccess::ConsentRequired {
                text_policy_version: PolicyVersion::parse(VERSION).unwrap()
            }
        );
        let paused = format!(r#"{{"status":"service_paused","text_policy_version":"{VERSION}"}}"#);
        assert_eq!(
            parse_access(paused.as_bytes()).unwrap(),
            GatewayAccess::ServicePaused {
                text_policy_version: PolicyVersion::parse(VERSION).unwrap()
            }
        );
    }

    #[test]
    fn access_rejects_wrong_shape_casing_and_unknown_status() {
        let cases: Vec<(Vec<u8>, GatewayWireError)> = vec![
            (
                br#"{"status":"ready","text_policy_version":"v"}"#.to_vec(),
                MissingMember,
            ),
            (
                format!(r#"{{"status":"ready","model":"other","text_policy_version":"{VERSION}"}}"#)
                    .into_bytes(),
                AccessShapeMismatch,
            ),
            (
                format!(r#"{{"status":"ready","model":null,"text_policy_version":"{VERSION}"}}"#)
                    .into_bytes(),
                InvalidFieldType,
            ),
            (
                format!(r#"{{"status":"ready","model":"{MODEL_ALIAS}","text_policy_version":null}}"#)
                    .into_bytes(),
                InvalidFieldType,
            ),
            (
                format!(r#"{{"status":"consent_required","model":"{MODEL_ALIAS}","text_policy_version":"{VERSION}"}}"#)
                    .into_bytes(),
                AccessShapeMismatch,
            ),
            (
                br#"{"status":"preview_not_enabled","text_policy_version":"v"}"#.to_vec(),
                AccessShapeMismatch,
            ),
            (
                br#"{"status":"preview_expired","model":"kelp-preview-local"}"#.to_vec(),
                AccessShapeMismatch,
            ),
            (br#"{"status":"granted"}"#.to_vec(), UnexpectedStatus),
            (br#"{"status":"Ready"}"#.to_vec(), UnexpectedStatus),
            (br#"{"status":"ready "}"#.to_vec(), UnexpectedStatus),
            (br#"{"status":5}"#.to_vec(), InvalidFieldType),
            (br#"{"status":"preview_expired","extra":0}"#.to_vec(), UnexpectedMember),
            (br#"["ready"]"#.to_vec(), MalformedJson),
            (br#""ready""#.to_vec(), MalformedJson),
        ];
        for (body, expected) in cases {
            assert_eq!(parse_access(&body).unwrap_err(), expected, "{body:?}");
        }
    }

    #[test]
    fn access_rejects_duplicate_and_escaped_duplicate_members() {
        let duplicate = br#"{"status":"ready","status":"preview_expired"}"#;
        assert_eq!(parse_access(duplicate).unwrap_err(), DuplicateMember);
        let escaped = br#"{"st\u0061tus":"ready","status":"preview_expired"}"#;
        assert_eq!(parse_access(escaped).unwrap_err(), DuplicateMember);
        let version_duplicate =
            br#"{"status":"preview_expired","text_policy_version":"a","text_policy_version":"b"}"#;
        assert_eq!(
            parse_access(version_duplicate).unwrap_err(),
            DuplicateMember
        );
    }

    #[test]
    fn consent_requires_exact_expected_version() {
        let expected = PolicyVersion::parse(VERSION).unwrap();
        let body = format!(r#"{{"status":"accepted","policy_version":"{VERSION}"}}"#);
        let ack = parse_consent(body.as_bytes(), &expected).unwrap();
        assert_eq!(ack.policy_version().as_str(), VERSION);

        let other = format!(r#"{{"status":"accepted","policy_version":"{VERSION}-next"}}"#);
        assert_eq!(
            parse_consent(other.as_bytes(), &expected).unwrap_err(),
            ConsentVersionMismatch
        );
    }

    #[test]
    fn consent_rejects_malformed_versions_and_status() {
        let expected = PolicyVersion::parse(VERSION).unwrap();
        let cases = [
            (
                br#"{"status":"Accepted","policy_version":"v"}"#.to_vec(),
                UnexpectedStatus,
            ),
            (br#"{"status":"accepted"}"#.to_vec(), MissingMember),
            (
                br#"{"status":"accepted","policy_version":null}"#.to_vec(),
                InvalidFieldType,
            ),
            (
                br#"{"status":"accepted","policy_version":"a b"}"#.to_vec(),
                InvalidPolicyVersion,
            ),
            (
                br#"{"status":"accepted","policy_version":"a\tb"}"#.to_vec(),
                InvalidPolicyVersion,
            ),
            (
                br#"{"status":"accepted","policy_version":"a\u0001b"}"#.to_vec(),
                InvalidPolicyVersion,
            ),
            (
                br#"{"status":"accepted","policy_version":"a\u007fb"}"#.to_vec(),
                InvalidPolicyVersion,
            ),
            (
                "{\"status\":\"accepted\",\"policy_version\":\"é\"}"
                    .as_bytes()
                    .to_vec(),
                InvalidPolicyVersion,
            ),
            (
                br#"{"status":"accepted","policy_version":"v","extra":1}"#.to_vec(),
                UnexpectedMember,
            ),
            (br#"["accepted","v"]"#.to_vec(), MalformedJson),
            (
                br#"{"status":"accepted","policy_version":"v","status":"accepted"}"#.to_vec(),
                DuplicateMember,
            ),
        ];
        for (body, expected_error) in cases {
            assert_eq!(
                parse_consent(&body, &expected).unwrap_err(),
                expected_error,
                "{body:?}"
            );
        }
    }

    #[test]
    fn revoke_ack_binds_requested_operation_and_generation() {
        let operation = RevocationOperation::parse(OPERATION).unwrap();
        let generation = GatewayGeneration::parse(GENERATION).unwrap();
        let body = format!(
            r#"{{"status":"revoked","operation_id":"{OPERATION}","generation":"{GENERATION}"}}"#
        );
        let ack = parse_revoke(body.as_bytes(), &operation, &generation).unwrap();
        assert_eq!(ack.operation_id().as_str(), OPERATION);
        assert_eq!(ack.generation().as_str(), GENERATION);

        let other_operation = RevocationOperation::parse(OPERATION_2).unwrap();
        assert_eq!(
            parse_revoke(body.as_bytes(), &other_operation, &generation).unwrap_err(),
            RevokeAcknowledgementMismatch
        );
        let other_generation = GatewayGeneration::parse(GENERATION_2).unwrap();
        assert_eq!(
            parse_revoke(body.as_bytes(), &operation, &other_generation).unwrap_err(),
            RevokeAcknowledgementMismatch
        );
    }

    #[test]
    fn revoke_rejects_wrong_status_extra_members_and_null() {
        let operation = RevocationOperation::parse(OPERATION).unwrap();
        let generation = GatewayGeneration::parse(GENERATION).unwrap();
        let cases = [
            (
                format!(
                    r#"{{"status":"revoking","operation_id":"{OPERATION}","generation":"{GENERATION}"}}"#
                ),
                UnexpectedStatus,
            ),
            (
                format!(
                    r#"{{"status":"Revoked","operation_id":"{OPERATION}","generation":"{GENERATION}"}}"#
                ),
                UnexpectedStatus,
            ),
            (
                format!(r#"{{"status":"revoked","operation_id":"{OPERATION}"}}"#),
                MissingMember,
            ),
            (
                format!(r#"{{"status":"revoked","operation_id":"{OPERATION}","generation":null}}"#),
                InvalidFieldType,
            ),
            (
                format!(
                    r#"{{"status":"revoked","operation_id":"{OPERATION}","generation":"{GENERATION}","extra":1}}"#
                ),
                UnexpectedMember,
            ),
            (
                format!(
                    r#"{{"status":"revoked","operation_id":"{OPERATION}","expected_generation":"{GENERATION}"}}"#
                ),
                MissingMember,
            ),
            (
                format!(
                    r#"{{"status":"revoked","operation_id":"{OPERATION}","generation":"{}"}}"#,
                    GENERATION.to_uppercase()
                ),
                InvalidUuid,
            ),
            (
                format!(r#"["revoked","{OPERATION}","{GENERATION}"]"#),
                MalformedJson,
            ),
            (
                format!(
                    r#"{{"status":"revoked","operation_id":"{OPERATION}","operation_id":"{OPERATION_2}","generation":"{GENERATION}"}}"#
                ),
                DuplicateMember,
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(
                parse_revoke(body.as_bytes(), &operation, &generation).unwrap_err(),
                expected,
                "{body}"
            );
        }
    }

    #[test]
    fn refusals_accept_exact_endpoint_status_code_pairs() {
        use GatewayEndpoint::*;
        let pairs = [
            (Bootstrap, GatewayRefusal::InvalidRequest),
            (Bootstrap, GatewayRefusal::InvalidToken),
            (Bootstrap, GatewayRefusal::PreviewNotEnabled),
            (Bootstrap, GatewayRefusal::SessionExpired),
            (Bootstrap, GatewayRefusal::ServiceUnavailable),
            (Access, GatewayRefusal::InvalidRequest),
            (Access, GatewayRefusal::InvalidToken),
            (Access, GatewayRefusal::SessionExpired),
            (Access, GatewayRefusal::ServiceUnavailable),
            (Consent, GatewayRefusal::InvalidRequest),
            (Consent, GatewayRefusal::InvalidToken),
            (Consent, GatewayRefusal::SessionExpired),
            (Consent, GatewayRefusal::Conflict),
            (Consent, GatewayRefusal::ServiceUnavailable),
            (Inference, GatewayRefusal::InvalidRequest),
            (Inference, GatewayRefusal::InvalidToken),
            (Inference, GatewayRefusal::SessionExpired),
            (Inference, GatewayRefusal::PreviewNotEnabled),
            (Inference, GatewayRefusal::PreviewExpired),
            (Inference, GatewayRefusal::ConsentRequired),
            (Inference, GatewayRefusal::TemporarilyLimited),
            (Inference, GatewayRefusal::Conflict),
            (Inference, GatewayRefusal::ServicePaused),
            (Inference, GatewayRefusal::ServiceUnavailable),
            (Replay, GatewayRefusal::InvalidRequest),
            (Replay, GatewayRefusal::InvalidToken),
            (Replay, GatewayRefusal::SessionExpired),
            (Replay, GatewayRefusal::Conflict),
            (Replay, GatewayRefusal::ServiceUnavailable),
            (Revoke, GatewayRefusal::InvalidRequest),
            (Revoke, GatewayRefusal::InvalidToken),
            (Revoke, GatewayRefusal::RevocationDenied),
            (Revoke, GatewayRefusal::ServiceUnavailable),
        ];
        for (endpoint, refusal) in pairs {
            let body = format!(r#"{{"code":"{}"}}"#, refusal.code());
            let parsed = parse_refusal(endpoint, refusal.status(), body.as_bytes()).unwrap();
            assert_eq!(parsed, refusal, "{endpoint:?} {refusal:?}");
            assert_eq!(parsed.status(), refusal.status());
            assert_eq!(parsed.code(), refusal.code());
        }

        for status in [
            DuplicateStatus::Reserved,
            DuplicateStatus::Dispatched,
            DuplicateStatus::Settled,
            DuplicateStatus::Uncertain,
            DuplicateStatus::Released,
        ] {
            let body = format!(
                r#"{{"code":"request_conflict","status":"{}"}}"#,
                status.as_str()
            );
            let parsed = parse_refusal(Inference, 409, body.as_bytes()).unwrap();
            assert_eq!(parsed, GatewayRefusal::Duplicate(status));
            assert_eq!(parsed.duplicate_status(), Some(status));
            assert_eq!(parsed.status(), 409);
            assert_eq!(parsed.code(), "request_conflict");
        }
    }

    #[test]
    fn refusals_reject_wrong_endpoint_pairs_and_unbounded_duplicates() {
        use GatewayEndpoint::*;
        let cases = [
            (
                Consent,
                409,
                r#"{"code":"request_conflict","status":"reserved"}"#,
            ),
            (
                Replay,
                409,
                r#"{"code":"request_conflict","status":"settled"}"#,
            ),
            (Bootstrap, 409, r#"{"code":"request_conflict"}"#),
            (Access, 403, r#"{"code":"preview_not_enabled"}"#),
            (Revoke, 401, r#"{"code":"session_expired"}"#),
            (Revoke, 403, r#"{"code":"preview_not_enabled"}"#),
            (
                Inference,
                409,
                r#"{"code":"request_conflict","status":"accepted"}"#,
            ),
            (Inference, 409, r#"{"code":"request_conflict","status":""}"#),
            (Inference, 403, r#"{"code":"invalid_token"}"#),
            (Inference, 401, r#"{"code":"preview_expired"}"#),
            (Inference, 200, r#"{"code":"invalid_request"}"#),
            (Inference, 502, r#"{"code":"provider_failed"}"#),
            (Inference, 501, r#"{"code":"not_implemented"}"#),
        ];
        for (endpoint, status, body) in cases {
            assert_eq!(
                parse_refusal(endpoint, status, body.as_bytes()).unwrap_err(),
                UnsupportedRefusal,
                "{endpoint:?} {status} {body}"
            );
        }
    }

    #[test]
    fn refusals_reject_unknown_extra_duplicate_and_null_members() {
        let cases = [
            (
                r#"{"code":"invalid-request"}"#.to_owned(),
                UnsupportedRefusal,
            ),
            (
                r#"{"code":"Invalid_request"}"#.to_owned(),
                UnsupportedRefusal,
            ),
            (
                r#"{"code":"invalid_request","extra":1}"#.to_owned(),
                UnexpectedMember,
            ),
            (
                r#"{"code":"invalid_request","code":"invalid_token"}"#.to_owned(),
                DuplicateMember,
            ),
            (
                r#"{"code":"invalid_request","c\u006fde":"invalid_token"}"#.to_owned(),
                DuplicateMember,
            ),
            (r#"{"status":"reserved"}"#.to_owned(), MissingMember),
            (r#"{"code":null}"#.to_owned(), InvalidFieldType),
            (r#"{"code":7}"#.to_owned(), InvalidFieldType),
            (r#"["invalid_request"]"#.to_owned(), MalformedJson),
            (r#""invalid_request""#.to_owned(), MalformedJson),
        ];
        for (body, expected) in cases {
            assert_eq!(
                parse_refusal(GatewayEndpoint::Inference, 400, body.as_bytes()).unwrap_err(),
                expected,
                "{body}"
            );
        }
        for body in [
            r#"{"code":"request_conflict","status":"reserved","status":"dispatched"}"#,
            r#"{"code":"request_conflict","st\u0061tus":"reserved","status":"dispatched"}"#,
        ] {
            assert_eq!(
                parse_refusal(GatewayEndpoint::Inference, 409, body.as_bytes()).unwrap_err(),
                DuplicateMember,
                "{body}"
            );
        }
    }

    #[test]
    fn body_cap_is_1024_and_all_frozen_documents_fit() {
        let bootstrap = bootstrap_json(ACCOUNT, GENERATION);
        assert!(bootstrap.len() < MAX_WIRE_BYTES);
        let version = "v".repeat(MAX_POLICY_VERSION_CHARS);
        let access = format!(
            r#"{{"status":"ready","model":"{MODEL_ALIAS}","text_policy_version":"{version}"}}"#
        );
        assert!(access.len() < MAX_WIRE_BYTES);
        let consent = format!(r#"{{"status":"accepted","policy_version":"{version}"}}"#);
        assert!(consent.len() < MAX_WIRE_BYTES);
        let revoke = format!(
            r#"{{"status":"revoked","operation_id":"{OPERATION}","generation":"{GENERATION}"}}"#
        );
        assert!(revoke.len() < MAX_WIRE_BYTES);

        let mut padded = bootstrap.clone().into_bytes();
        padded.resize(MAX_WIRE_BYTES, b' ');
        assert!(parse_bootstrap(&padded).is_ok());

        padded.push(b' ');
        assert_eq!(parse_bootstrap(&padded).unwrap_err(), InputTooLarge);

        assert_eq!(parse_bootstrap(&[]).unwrap_err(), MalformedJson);
        assert_eq!(
            parse_bootstrap(&vec![b' '; MAX_WIRE_BYTES + 1]).unwrap_err(),
            InputTooLarge
        );
    }

    #[test]
    fn revoke_request_encoder_uses_exact_keys() {
        let operation = RevocationOperation::parse(OPERATION).unwrap();
        let generation = GatewayGeneration::parse(GENERATION).unwrap();
        let body = encode_revoke_request(&operation, &generation).unwrap();
        assert_eq!(
            body,
            format!(r#"{{"operation_id":"{OPERATION}","expected_generation":"{GENERATION}"}}"#)
                .into_bytes()
        );
        assert!(body.len() <= MAX_WIRE_BYTES);
    }

    #[test]
    fn typed_id_wrappers_reject_arbitrary_selectors() {
        assert!(AccountId::parse(ACCOUNT).is_ok());
        assert!(AccountId::parse(ACCOUNT_2).is_ok());
        for raw in ["", "acct-a", "a1_", "Acct", "-ab", "acct.a", "acct/a"] {
            assert_eq!(
                AccountId::parse(raw).unwrap_err(),
                InvalidAccountId,
                "{raw}"
            );
        }

        for raw in [GENERATION, GENERATION_2, OPERATION, OPERATION_2] {
            assert!(GatewayGeneration::parse(raw).is_ok());
            assert!(RevocationOperation::parse(raw).is_ok());
        }
        for raw in [
            "",
            "acct-a",
            "01234567-89ab-1cde-8f01-23456789abcd",
            "01234567-89ab-4cde-7f01-23456789abcd",
            "01234567-89ab-4cde-8f01-23456789abc",
            "01234567-89ab-4cde-8f01-23456789abcde",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert_eq!(
                GatewayGeneration::parse(raw).unwrap_err(),
                InvalidUuid,
                "{raw}"
            );
            assert_eq!(
                RevocationOperation::parse(raw).unwrap_err(),
                InvalidUuid,
                "{raw}"
            );
        }

        assert!(PolicyVersion::parse(VERSION).is_ok());
        for raw in ["", "a b", "a\tb", "a\nb", "a\u{7f}b", "é"] {
            assert_eq!(
                PolicyVersion::parse(raw).unwrap_err(),
                InvalidPolicyVersion,
                "{raw:?}"
            );
        }
        assert_eq!(
            PolicyVersion::parse(&"v".repeat(MAX_POLICY_VERSION_CHARS + 1)).unwrap_err(),
            InvalidPolicyVersion
        );
    }

    #[test]
    fn error_display_and_debug_are_payload_free() {
        let body = br#"{"code":"SECRET-CODE","extra":"SECRET-VALUE"}"#;
        let error = parse_refusal(GatewayEndpoint::Inference, 400, body).unwrap_err();
        let display = format!("{error}");
        let debug = format!("{error:?}");
        assert_eq!(display, "unexpected_member");
        assert_eq!(debug, "GatewayWireError(unexpected_member)");
        assert!(!display.contains("SECRET"));
        assert!(!debug.contains("SECRET"));

        let access = parse_access(br#"{"status":"SECRET"}"#).unwrap_err();
        assert!(!format!("{access}").contains("SECRET"));
        assert!(!format!("{access:?}").contains("SECRET"));
    }

    #[test]
    fn explicit_null_is_not_absent() {
        assert_eq!(
            parse_access(br#"{"status":"preview_expired","model":null}"#).unwrap_err(),
            AccessShapeMismatch
        );
        assert_eq!(
            parse_refusal(
                GatewayEndpoint::Inference,
                400,
                br#"{"code":"invalid_request","status":null}"#
            )
            .unwrap_err(),
            InvalidFieldType
        );
    }
}
