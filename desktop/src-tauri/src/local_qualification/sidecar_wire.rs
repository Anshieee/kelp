//! Pure projection of the guarded Local Python provider request onto the
//! preview gateway inference body.
//!
//! The Local sidecar builds its upstream request in
//! `kernel/providers/openai_compatible.py`: `model`, `messages`, `stream:
//! true`, `stream_options: {include_usage: true}`, and `temperature`. The
//! Local turn loop also supplies `max_tokens` on every step. For this profile
//! the transcript is only the alternating `user`/`assistant` text pairs produced by
//! `ChatService._history_messages` plus the current user text, and `tools` is
//! empty. The gateway accepts only `{"messages": [...]}` from
//! `preview_wire_codec.parse_inference_body`, so this module validates the
//! whole provider request and emits exactly that smaller body.
//!
//! This module is an adapter projection, not a transport or authority. It
//! performs no I/O: no socket, HTTP, TLS, listener, browser, file,
//! environment, credential, clock, log or persistence access. It never
//! forwards `model`, metadata, tools, a credential or any caller selector.
//! The returned bytes are the exact compact JSON the gateway will parse:
//! `{"messages":[{"role":"user"|"assistant","content":...}]}` with no other
//! member and no trailing bytes.
//!
//! # Admission rules
//!
//! The raw body is one UTF-8 JSON object of 1..=[`MAX_RAW_BYTES`] bytes. Only
//! six members are allowed: required `model` (exactly [`LOCAL_MODEL`]),
//! required `messages`, required `stream` (`true`), and optional
//! `stream_options`, `temperature` and `max_tokens` with the pinned shapes.
//! Unknown members, duplicate member names at any object level, `null` for an
//! optional member, and non-object/non-JSON input are refused. `ObjectOnly`
//! forwards the original map to typed Serde struct visitors, which track
//! duplicate fields. `deny_unknown_fields` additionally rejects unknown keys.
//!
//! Messages must be 1..=[`MAX_MESSAGES`], odd in count, strictly alternating
//! `user`/`assistant`, starting and ending with `user`. Each content is a JSON
//! string with no NUL, at most [`MAX_CONTENT_BYTES`] UTF-8 bytes, and all
//! contents together at most [`MAX_TOTAL_CONTENT_BYTES`] UTF-8 bytes. Content
//! is preserved byte-for-byte: no trimming, Unicode normalization or role
//! rewriting. `system`, `developer`, `tool`, media, parts and every other
//! role or non-string content are refused by the typed shapes.
//!
//! Re-encoded output is bounded by [`MAX_GATEWAY_BYTES`]. JSON cannot normally
//! grow when a validated request is re-encoded, but the check is explicit so
//! a future bound change can never silently truncate a prompt.
//!
//! Every refusal is the fixed, payload-free [`ChatBodyError`]; no error,
//! `Display` or `Debug` output contains request bytes or prompt text.
//!
//! Streaming frames are deliberately not defined here. Translating a reviewed
//! `sse::CompletedStream` into provider-shaped terminal frames needs that
//! module's proof type linked into the adapter, which this unlinked projection
//! slice does not have; terminal translation stays deferred.

#![forbid(unsafe_code)]

use std::{fmt, marker::PhantomData};

use serde::de::{value::MapAccessDeserializer, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

/// Pinned model label the Local Python provider sends for this profile.
pub(crate) const LOCAL_MODEL: &str = "kelp-preview-local";

/// Hard upper bound for the provider request body, matching the gateway's
/// inference cap.
pub(crate) const MAX_RAW_BYTES: usize = 64 * 1024;

/// Hard upper bound for the projected gateway body, matching
/// `MAX_INFERENCE_BYTES` in `preview_wire_codec.py`.
pub(crate) const MAX_GATEWAY_BYTES: usize = 64 * 1024;

/// Maximum accepted messages: at most fifteen completed pairs plus the
/// current user text. The gateway itself permits 32; this profile stays one
/// below that and preserves the odd, user-bounded shape.
pub(crate) const MAX_MESSAGES: usize = 31;

/// Maximum accepted UTF-8 bytes in one message content.
pub(crate) const MAX_CONTENT_BYTES: usize = 4 * 1024;

/// Maximum accepted UTF-8 bytes across all message contents.
pub(crate) const MAX_TOTAL_CONTENT_BYTES: usize = 16 * 1024;

/// Largest accepted `max_tokens`, matching the default total output budget.
/// The Local turn loop normally sends at most `max_tokens_per_step` (1024).
pub(crate) const MAX_TOKENS: u32 = 4 * 1024;

/// Smallest accepted `temperature`; the ordinary OpenAI range.
///
/// `ChatRequest.temperature` defaults to `0.2`, which lies inside it.
pub(crate) const MIN_TEMPERATURE: f64 = 0.0;

/// Largest accepted `temperature`; the ordinary OpenAI range.
pub(crate) const MAX_TEMPERATURE: f64 = 2.0;

/// Fixed, payload-free refusal for one provider request body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChatBodyError;

impl fmt::Display for ChatBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("malformed local chat request")
    }
}

impl std::error::Error for ChatBodyError {}

/// The only accepted provider roles. Serde's lower-case rename makes the
/// accepted strings exactly `user` and `assistant`.
#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Role {
    User,
    Assistant,
}

impl Role {
    /// The exact gateway spelling of this role.
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// One provider message. `deny_unknown_fields` refuses media, parts, names,
/// tool identifiers and every other caller-supplied member.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderMessage {
    role: Role,
    content: String,
}

/// The pinned `stream_options` object; any other member is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderStreamOptions {
    include_usage: bool,
}

/// The complete guarded provider request. Field order is irrelevant to JSON
/// object parsing; `deny_unknown_fields` plus the derived visitor refuse a
/// duplicate spelling of any known member.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderRequest {
    model: String,
    messages: Vec<ObjectOnly<ProviderMessage>>,
    stream: bool,
    #[serde(default, deserialize_with = "present")]
    stream_options: Option<ObjectOnly<ProviderStreamOptions>>,
    #[serde(default, deserialize_with = "present")]
    temperature: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    max_tokens: Option<u32>,
}

/// Derived struct deserializers also accept positional sequences. Admit only
/// JSON objects, delegating the original map (including duplicates) to the
/// bounded typed struct without a lossy intermediary `Value`.
struct ObjectOnly<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = ObjectOnly<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(ObjectOnly)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

/// Deserialize a member that may be absent but must not be JSON `null`.
///
/// Without this, `Option<T>` would collapse both an absent member and an
/// explicit `null` to `None`; the envelope admits only absence.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// One message in the exact gateway projection.
#[derive(Serialize)]
struct GatewayMessage<'a> {
    role: &'static str,
    content: &'a str,
}

/// The exact gateway envelope; no model, metadata, tools or credential.
#[derive(Serialize)]
struct GatewayBody<'a> {
    messages: &'a [GatewayMessage<'a>],
}

/// Validate the guarded Local provider request and emit the exact gateway
/// inference body.
///
/// The returned vector is a fresh compact JSON document of at most
/// [`MAX_GATEWAY_BYTES`] bytes. Any malformed, unsupported or oversized input
/// yields [`ChatBodyError`] without echoing content.
pub(crate) fn project_chat_body(raw: &[u8]) -> Result<Vec<u8>, ChatBodyError> {
    if raw.is_empty() || raw.len() > MAX_RAW_BYTES {
        return Err(ChatBodyError);
    }
    let ObjectOnly(request): ObjectOnly<ProviderRequest> =
        serde_json::from_slice(raw).map_err(|_error| ChatBodyError)?;
    validate_request(&request)?;

    let mut messages = Vec::with_capacity(request.messages.len());
    for ObjectOnly(message) in &request.messages {
        messages.push(GatewayMessage {
            role: message.role.as_str(),
            content: &message.content,
        });
    }
    encode_gateway(&messages)
}

/// Enforce every semantic bound the gateway codec and this profile require.
fn validate_request(request: &ProviderRequest) -> Result<(), ChatBodyError> {
    if request.model != LOCAL_MODEL || !request.stream {
        return Err(ChatBodyError);
    }
    if let Some(ObjectOnly(options)) = &request.stream_options {
        if !options.include_usage {
            return Err(ChatBodyError);
        }
    }
    if let Some(temperature) = request.temperature {
        if !temperature.is_finite() || !(MIN_TEMPERATURE..=MAX_TEMPERATURE).contains(&temperature) {
            return Err(ChatBodyError);
        }
    }
    if let Some(max_tokens) = request.max_tokens {
        if !(1..=MAX_TOKENS).contains(&max_tokens) {
            return Err(ChatBodyError);
        }
    }

    let count = request.messages.len();
    if count == 0 || count > MAX_MESSAGES || count.is_multiple_of(2) {
        return Err(ChatBodyError);
    }

    let mut total = 0usize;
    for (index, ObjectOnly(message)) in request.messages.iter().enumerate() {
        let expected = if index.is_multiple_of(2) {
            Role::User
        } else {
            Role::Assistant
        };
        if message.role != expected {
            return Err(ChatBodyError);
        }
        let size = message.content.len();
        if size > MAX_CONTENT_BYTES || message.content.contains('\u{0}') {
            return Err(ChatBodyError);
        }
        total = total.checked_add(size).ok_or(ChatBodyError)?;
        if total > MAX_TOTAL_CONTENT_BYTES {
            return Err(ChatBodyError);
        }
    }
    Ok(())
}

/// Serialize the exact gateway envelope and enforce its raw cap.
fn encode_gateway(messages: &[GatewayMessage<'_>]) -> Result<Vec<u8>, ChatBodyError> {
    let body = GatewayBody { messages };
    let bytes = serde_json::to_vec(&body).map_err(|_error| ChatBodyError)?;
    if bytes.is_empty() || bytes.len() > MAX_GATEWAY_BYTES {
        return Err(ChatBodyError);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_positional_arrays_instead_of_objects() {
        let cases = [
            r#"["kelp-preview-local",[{"role":"user","content":"a"}],true]"#,
            r#"{"model":"kelp-preview-local","messages":[["user","a"]],"stream":true}"#,
            r#"{"model":"kelp-preview-local","messages":[{"role":"user","content":"a"}],"stream":true,"stream_options":[true]}"#,
        ];
        for raw in cases {
            assert_eq!(project_chat_body(raw.as_bytes()), Err(ChatBodyError));
        }
    }

    /// Build a provider body from raw JSON text.
    fn project(raw: &str) -> Result<Vec<u8>, ChatBodyError> {
        project_chat_body(raw.as_bytes())
    }

    /// Render a three-message transcript with the given content strings.
    fn three_messages(first: &str, second: &str, third: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "model": LOCAL_MODEL,
            "messages": [
                {"role": "user", "content": first},
                {"role": "assistant", "content": second},
                {"role": "user", "content": third},
            ],
            "stream": true,
        }))
        .expect("synthetic request serializes")
    }

    #[test]
    fn accepts_python_shaped_request_and_emits_exact_gateway_json() {
        let raw = concat!(
            r#"{"model":"kelp-preview-local","#,
            r#""messages":[{"role":"user","content":"hi"},"#,
            r#"{"role":"assistant","content":"hello"},"#,
            r#"{"role":"user","content":"again"}],"#,
            r#""stream":true,"stream_options":{"include_usage":true},"#,
            r#""temperature":0.2,"max_tokens":1024}"#,
        );
        assert_eq!(
            project(raw).unwrap(),
            br#"{"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"again"}]}"#
                .to_vec()
        );
    }

    #[test]
    fn accepts_minimal_request_without_optional_metadata() {
        let raw = concat!(
            r#"{"model":"kelp-preview-local","#,
            r#""messages":[{"role":"user","content":"hi"}],"#,
            r#""stream":true}"#,
        );
        assert_eq!(
            project(raw).unwrap(),
            br#"{"messages":[{"role":"user","content":"hi"}]}"#.to_vec()
        );
    }

    #[test]
    fn accepts_optional_metadata_boundaries() {
        for raw in [
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"x"}}],"stream":true,"temperature":0}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"x"}}],"stream":true,"temperature":2}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"x"}}],"stream":true,"max_tokens":1}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"x"}}],"stream":true,"max_tokens":{MAX_TOKENS}}}"#
            ),
        ] {
            assert!(project(&raw).is_ok(), "rejected {raw}");
        }
    }

    #[test]
    fn accepts_largest_content_and_aggregate() {
        let chunk = "a".repeat(MAX_CONTENT_BYTES);
        let raw = three_messages(&chunk, &chunk, &chunk);
        assert!(raw.len() <= MAX_RAW_BYTES);
        let output = project_chat_body(&raw).unwrap();
        assert!(output.len() <= MAX_GATEWAY_BYTES);
        let decoded: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            decoded["messages"][2]["content"].as_str().unwrap(),
            chunk.as_str()
        );

        // Five messages reach the aggregate bound exactly: four full contents
        // plus one empty final user content.
        let full = "b".repeat(MAX_CONTENT_BYTES);
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": LOCAL_MODEL,
            "messages": [
                {"role": "user", "content": full},
                {"role": "assistant", "content": full},
                {"role": "user", "content": full},
                {"role": "assistant", "content": full},
                {"role": "user", "content": ""},
            ],
            "stream": true,
        }))
        .unwrap();
        assert_eq!(4 * MAX_CONTENT_BYTES, MAX_TOTAL_CONTENT_BYTES);
        assert!(project_chat_body(&raw).is_ok());
    }

    #[test]
    fn rejects_oversized_content_and_aggregate() {
        let too_large = "a".repeat(MAX_CONTENT_BYTES + 1);
        assert!(project_chat_body(&three_messages(&too_large, "b", "c")).is_err());

        let full = "b".repeat(MAX_CONTENT_BYTES);
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": LOCAL_MODEL,
            "messages": [
                {"role": "user", "content": full},
                {"role": "assistant", "content": full},
                {"role": "user", "content": full},
                {"role": "assistant", "content": full},
                {"role": "user", "content": "c"},
            ],
            "stream": true,
        }))
        .unwrap();
        assert!(project_chat_body(&raw).is_err());
    }

    #[test]
    fn rejects_wrong_message_shapes() {
        for messages in [
            r#"[]"#,
            r#"[{"role":"user","content":"a"},{"role":"assistant","content":"b"}]"#,
            r#"[{"role":"assistant","content":"a"}]"#,
            r#"[{"role":"user","content":"a"},{"role":"assistant","content":"b"},{"role":"assistant","content":"c"}]"#,
            r#"[{"role":"user","content":"a"},{"role":"user","content":"b"},{"role":"user","content":"c"}]"#,
        ] {
            let raw = format!(r#"{{"model":"{LOCAL_MODEL}","messages":{messages},"stream":true}}"#);
            assert!(project(&raw).is_err(), "accepted {messages}");
        }

        // 30 and 32 are even; 33 is odd but over the 31-message profile bound.
        for count in [30usize, 32, 33] {
            let messages: Vec<_> = (0..count)
                .map(|index| {
                    serde_json::json!({
                        "role": if index.is_multiple_of(2) { "user" } else { "assistant" },
                        "content": "x",
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&serde_json::json!({
                "model": LOCAL_MODEL,
                "messages": messages,
                "stream": true,
            }))
            .unwrap();
            assert!(project_chat_body(&raw).is_err(), "accepted count {count}");
        }
    }

    #[test]
    fn rejects_unsupported_roles_and_content_types() {
        for role in ["system", "developer", "tool", "User", "assistant "] {
            let raw = format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"{role}","content":"a"}}],"stream":true}}"#
            );
            assert!(project(&raw).is_err(), "accepted role {role:?}");
        }
        for content in [r#"null"#, r#"[]"#, r#"{}"#, "1", "true"] {
            let raw = format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":{content}}}],"stream":true}}"#
            );
            assert!(project(&raw).is_err(), "accepted content {content}");
        }
        for raw in [
            format!(r#"{{"model":"{LOCAL_MODEL}","messages":[{{"content":"a"}}],"stream":true}}"#),
            format!(r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user"}}],"stream":true}}"#),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a","parts":[]}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a","media":[]}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a","name":"x"}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a","tool_call_id":"x"}}],"stream":true}}"#
            ),
        ] {
            assert!(project(&raw).is_err(), "accepted {raw}");
        }
    }

    #[test]
    fn rejects_wrong_model_and_stream() {
        for raw in [
            r#"{"model":"gpt-4o","messages":[{"role":"user","content":"a"}],"stream":true}"#
                .to_string(),
            r#"{"model":"kelp-preview-local ","messages":[{"role":"user","content":"a"}],"stream":true}"#
                .to_string(),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":false}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":1}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":"true"}}"#
            ),
        ] {
            assert!(project(&raw).is_err(), "accepted {raw}");
        }
    }

    #[test]
    fn rejects_extra_selector_and_metadata_members() {
        for extra in [
            r#""tools":[]"#,
            r#""tool_choice":"auto""#,
            r#""user":"x""#,
            r#""metadata":{}"#,
            r#""response_format":{"type":"text"}"#,
            r#""seed":1"#,
            r#""stop":["x"]"#,
            r#""n":1"#,
            r#""stream_options":{"include_usage":true},"extra":1"#,
        ] {
            let raw = format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true,{extra}}}"#
            );
            assert!(project(&raw).is_err(), "accepted {extra}");
        }
    }

    #[test]
    fn rejects_duplicate_members_at_every_object_level() {
        for raw in [
            format!(
                r#"{{"model":"{LOCAL_MODEL}","model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"messages":[{{"role":"user","content":"b"}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true,"temperature":0.2,"temperature":0.3}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","role":"user","content":"a"}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a","content":"b"}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true,"stream_options":{{"include_usage":true,"include_usage":true}}}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","\u006dodel":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true}}"#
            ),
            format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","\u0072ole":"user","content":"a"}}],"stream":true}}"#
            ),
        ] {
            assert!(project(&raw).is_err(), "accepted {raw}");
        }
    }

    #[test]
    fn accepts_thirty_one_alternating_messages() {
        let messages: Vec<_> = (0usize..MAX_MESSAGES)
            .map(|index| {
                serde_json::json!({
                    "role": if index.is_multiple_of(2) { "user" } else { "assistant" },
                    "content": "x",
                })
            })
            .collect();
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": LOCAL_MODEL,
            "messages": messages,
            "stream": true,
        }))
        .unwrap();
        let output = project_chat_body(&raw).unwrap();
        let decoded: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(decoded["messages"].as_array().unwrap().len(), MAX_MESSAGES);
    }

    #[test]
    fn rejects_malformed_stream_options() {
        for options in [
            "null",
            "{}",
            r#"{"include_usage":false}"#,
            r#"{"include_usage":1}"#,
            r#"{"include_usage":"true"}"#,
            r#"{"include_usage":true,"x":1}"#,
        ] {
            let raw = format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true,"stream_options":{options}}}"#
            );
            assert!(project(&raw).is_err(), "accepted {options}");
        }
    }

    #[test]
    fn rejects_malformed_metadata() {
        for field in ["temperature", "max_tokens"] {
            for value in ["null", r#""x""#, "true", "[]", "{}"] {
                let raw = format!(
                    r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true,"{field}":{value}}}"#
                );
                assert!(project(&raw).is_err(), "accepted {field}={value}");
            }
        }

        for value in ["-0.1", "2.1", "1e400", "NaN", "Infinity"] {
            let raw = format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true,"temperature":{value}}}"#
            );
            assert!(project(&raw).is_err(), "accepted temperature {value}");
        }

        for value in ["0", "-1", "1.5", "1e2", "4097", "999999999999999999999999"] {
            let raw = format!(
                r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a"}}],"stream":true,"max_tokens":{value}}}"#
            );
            assert!(project(&raw).is_err(), "accepted max_tokens {value}");
        }
    }

    #[test]
    fn rejects_nul_invalid_utf8_and_bad_json() {
        let raw = format!(
            r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"a\u0000b"}}],"stream":true}}"#
        );
        assert!(project(&raw).is_err());

        let mut invalid = three_messages("a", "b", "c");
        let position = invalid
            .windows(3)
            .position(|window| window == b"\"a\"")
            .expect("synthetic content present");
        invalid[position + 1] = 0xff;
        assert!(project_chat_body(&invalid).is_err());

        for raw in [
            "",
            "null",
            "[]",
            "{}",
            "{",
            r#"{"model":"kelp-preview-local","messages":[{"role":"user","content":"a"}],"stream":true} trailing"#,
        ] {
            assert!(project(raw).is_err(), "accepted {raw:?}");
        }
    }

    #[test]
    fn enforces_raw_cap_and_accepts_trailing_json_whitespace_at_it() {
        let base = three_messages("a", "b", "c");
        assert!(base.len() < MAX_RAW_BYTES);

        let mut exact = base.clone();
        exact.resize(MAX_RAW_BYTES, b' ');
        assert_eq!(exact.len(), MAX_RAW_BYTES);
        assert!(project_chat_body(&exact).is_ok());

        let mut over = base;
        over.resize(MAX_RAW_BYTES + 1, b' ');
        assert!(project_chat_body(&over).is_err());
    }

    #[test]
    fn unicode_content_is_preserved_verbatim() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": LOCAL_MODEL,
            "messages": [
                {"role": "user", "content": "é😀\n"},
                {"role": "assistant", "content": "}a}b\"c\\d"},
                {"role": "user", "content": "  spaces  "},
            ],
            "stream": true,
        }))
        .unwrap();
        let output = project_chat_body(&raw).unwrap();
        assert_eq!(
            output,
            "{\"messages\":[{\"role\":\"user\",\"content\":\"é😀\\n\"},{\"role\":\"assistant\",\"content\":\"}a}b\\\"c\\\\d\"},{\"role\":\"user\",\"content\":\"  spaces  \"}]}"
                .as_bytes()
        );
    }

    #[test]
    fn gateway_encoding_rejects_output_over_cap_instead_of_truncating() {
        let control = "\u{1}".repeat(MAX_CONTENT_BYTES);
        let messages: Vec<_> = (0usize..3)
            .map(|index| GatewayMessage {
                role: if index.is_multiple_of(2) {
                    "user"
                } else {
                    "assistant"
                },
                content: control.as_str(),
            })
            .collect();
        // Three maximal control-heavy contents are within the content and
        // aggregate bounds, but JSON escaping takes the projection over 64 KiB.
        const { assert!(3 * MAX_CONTENT_BYTES <= MAX_TOTAL_CONTENT_BYTES) };
        assert!(encode_gateway(&messages).is_err());

        let small = [GatewayMessage {
            role: "user",
            content: "a",
        }];
        assert!(encode_gateway(&small).is_ok());
    }

    #[test]
    fn error_display_and_debug_are_content_free() {
        let raw = format!(
            r#"{{"model":"{LOCAL_MODEL}","messages":[{{"role":"user","content":"SECRET-PROMPT"}}],"stream":true,"tools":[]}}"#
        );
        let error = project(&raw).unwrap_err();
        assert_eq!(error, ChatBodyError);
        let rendered = format!("{error}");
        assert_eq!(rendered, "malformed local chat request");
        assert!(!rendered.contains("SECRET"));
        assert_eq!(format!("{error:?}"), "ChatBodyError");
    }
}
