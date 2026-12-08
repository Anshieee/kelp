//! Pure provider-shaped SSE encoder for the local preview sidecar.
//!
//! The Local sidecar serves the Python provider in
//! `kernel/providers/openai_compatible.py`. Its stream loop consumes
//! blank-line-delimited `data:` events: `_SseDecoder` joins the `data:` lines of
//! one event, `consume` ignores empty payloads, treats `[DONE]` as the end
//! marker, parses every other payload as a JSON object, and `_StreamState.handle`
//! appends each non-empty string `choices[*].delta.content` while recording a
//! non-empty `choices[*].finish_reason`. A stream without either `[DONE]` or a
//! `finish_reason` is a truncated response, not a success.
//!
//! This module turns the preview gateway's validated mini-wire deltas
//! ([`super::sse`]) into exactly those downstream frames:
//!
//! ```text
//! data: {"choices":[{"index":0,"delta":{"content":"<json string>"}}]}
//!
//! data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}
//!
//! data: [DONE]
//!
//! ```
//!
//! Provisional records are available from [`encode_delta`] and contain no
//! `finish_reason` and no `[DONE]` marker, so no delta can claim completion.
//! Completed frames are available only from [`encode_success`], which consumes
//! the opaque [`super::sse::CompletedStream`] proof minted exclusively by
//! `SseDecoder::finish_at_eof` after the exact terminal record, the exact
//! `[DONE]` record and a clean end of body. This module cannot construct that
//! proof itself, defines no second proof type, and exposes no unconditional
//! finish writer or hook. An adapter must not call [`encode_success`] after a
//! transport error, because only a clean EOF can produce the proof.
//!
//! Encoding is typed Serde JSON, so quotes, backslashes, CR, LF and control
//! characters are escaped inside the JSON string and cannot open a second SSE
//! frame or inject a `[DONE]`/`finish_reason` success semantic. Text is never
//! trimmed or normalized.
//!
//! # Bounds
//!
//! One delta text is 1..=[`MAX_DELTA_UTF8_BYTES`] UTF-8 bytes with no NUL,
//! matching the gateway codec and [`super::sse`]. The rendered frame is bounded
//! by [`MAX_WIRE_BYTES`], sized for the worst-case Serde escape of a maximal
//! delta. [`encode_success`] re-checks the same bound even though its two fixed
//! frames are far smaller.
//!
//! The module performs no I/O: no socket, HTTP, TLS, file, environment, clock,
//! log, credential or persistence access. Every refusal is the fixed,
//! payload-free [`DownstreamEncodeError`]; no error text contains input bytes.

#![forbid(unsafe_code)]

use std::fmt;

use serde::Serialize;

use super::sse::{CompletedStream, MAX_DELTA_UTF8_BYTES};

/// Largest byte buffer either public encoder may return.
///
/// A delta frame has 56 fixed bytes around its text: `data: ` (6),
/// `{"choices":[{"index":0,"delta":{"content":"` (43), `"}}]}` (5) and the
/// blank-line terminator (2). Serde's worst case for one accepted input byte is
/// the six-byte `\u0001` escape (NUL is refused), so a maximal delta fits
/// exactly.
pub(crate) const MAX_WIRE_BYTES: usize = 56 + MAX_DELTA_UTF8_BYTES * 6;

/// Fixed, payload-free refusal for one downstream frame.
///
/// Display and Debug never echo text, frame bytes or identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DownstreamEncodeError;

impl fmt::Display for DownstreamEncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("malformed downstream provider frame")
    }
}

impl std::error::Error for DownstreamEncodeError {}

/// One provisional chunk, in field order `choices`, then `index`, `delta`,
/// then `content`.
#[derive(Serialize)]
struct DeltaChunk<'a> {
    choices: [DeltaChoice<'a>; 1],
}

#[derive(Serialize)]
struct DeltaChoice<'a> {
    index: u8,
    delta: DeltaContent<'a>,
}

#[derive(Serialize)]
struct DeltaContent<'a> {
    content: &'a str,
}

/// One terminal chunk. The empty delta keeps the ordinary provider shape while
/// the only completion signal is the fixed `finish_reason`.
#[derive(Serialize)]
struct TerminalChunk {
    choices: [TerminalChoice; 1],
}

#[derive(Serialize)]
struct TerminalChoice {
    index: u8,
    delta: EmptyDelta,
    finish_reason: &'static str,
}

#[derive(Serialize)]
struct EmptyDelta {}

/// Render one provisional provider-shaped delta frame.
///
/// The text must be 1..=[`MAX_DELTA_UTF8_BYTES`] UTF-8 bytes with no NUL. It is
/// encoded as a typed JSON string value and returned unchanged on decode: no
/// trimming, normalization or framing interpretation. The frame never carries
/// a `finish_reason` or a `[DONE]` marker.
pub(crate) fn encode_delta(text: &str) -> Result<Vec<u8>, DownstreamEncodeError> {
    if text.is_empty() || text.len() > MAX_DELTA_UTF8_BYTES || text.contains('\u{0}') {
        return Err(DownstreamEncodeError);
    }
    encode_frame(&DeltaChunk {
        choices: [DeltaChoice {
            index: 0,
            delta: DeltaContent { content: text },
        }],
    })
}

/// Render the fixed terminal `finish_reason: "stop"` and `[DONE]` frames.
///
/// The [`CompletedStream`] argument is the opaque proof minted only by
/// `SseDecoder::finish_at_eof` after the exact gateway sequence and a clean end
/// of body. It is consumed here, so no caller can obtain these frames from a
/// delta, a partial stream or a transport error.
pub(crate) fn encode_success(proven: CompletedStream) -> Result<Vec<u8>, DownstreamEncodeError> {
    // Taking the proof by value is the authorization: it is moved in here and
    // released only on return, so this encoder can never be reached without
    // `SseDecoder::finish_at_eof` having minted it after a clean EOF.
    let _proof = proven;
    let mut bytes = encode_frame(&TerminalChunk {
        choices: [TerminalChoice {
            index: 0,
            delta: EmptyDelta {},
            finish_reason: "stop",
        }],
    })?;
    bytes.extend_from_slice(b"data: [DONE]\n\n");
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(DownstreamEncodeError);
    }
    Ok(bytes)
}

/// Serialize one typed value as a single SSE `data:` frame.
fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, DownstreamEncodeError> {
    let payload = serde_json::to_vec(value).map_err(|_error| DownstreamEncodeError)?;
    let mut bytes = Vec::with_capacity(b"data: ".len() + payload.len() + b"\n\n".len());
    bytes.extend_from_slice(b"data: ");
    bytes.extend_from_slice(&payload);
    bytes.extend_from_slice(b"\n\n");
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(DownstreamEncodeError);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_qualification::sse::SseDecoder;
    use serde_json::Value;

    /// Exact terminal record followed by the exact `[DONE]` record, matching
    /// the accepted gateway codec.
    const TERMINAL_AND_DONE: &str = concat!(
        "id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n",
        "data: [DONE]\n\n",
    );

    /// Render one accepted gateway delta record around a JSON string literal.
    fn delta_frame(seq: u8, json_string: &str) -> Vec<u8> {
        format!("id: {seq}\nevent: delta\ndata: {{\"text\":{json_string}}}\n\n").into_bytes()
    }

    /// Render the exact accepted four-record gateway stream.
    fn accepted_stream(json_one: &str, json_two: &str) -> Vec<u8> {
        let mut bytes = delta_frame(1, json_one);
        bytes.extend_from_slice(&delta_frame(2, json_two));
        bytes.extend_from_slice(TERMINAL_AND_DONE.as_bytes());
        bytes
    }

    /// Mint the opaque completion proof only through the accepted decoder.
    fn completed() -> CompletedStream {
        let stream = accepted_stream("\"alpha\"", "\"beta\"");
        let mut decoder = SseDecoder::new();
        let deltas = decoder.feed(&stream).unwrap();
        assert_eq!(deltas, ["alpha", "beta"]);
        decoder.finish_at_eof().unwrap()
    }

    /// Parse the single data payload of one rendered frame.
    fn payload(frame: &[u8]) -> Value {
        let rendered = std::str::from_utf8(frame).unwrap();
        assert!(rendered.starts_with("data: "), "{rendered:?}");
        assert!(rendered.ends_with("\n\n"), "{rendered:?}");
        let body = &rendered["data: ".len()..rendered.len() - 2];
        assert!(!body.contains('\n'), "raw LF inside payload");
        assert!(!body.contains('\r'), "raw CR inside payload");
        serde_json::from_str(body).unwrap()
    }

    /// Require the exact provisional shape and return its content.
    fn provisional_content(frame: &[u8]) -> String {
        let value = payload(frame);
        let object = value.as_object().unwrap();
        assert_eq!(object.len(), 1);
        let choices = object["choices"].as_array().unwrap();
        assert_eq!(choices.len(), 1);
        let choice = choices[0].as_object().unwrap();
        assert_eq!(choice.len(), 2);
        assert_eq!(choice["index"], 0);
        assert!(choice.get("finish_reason").is_none());
        let delta = choice["delta"].as_object().unwrap();
        assert_eq!(delta.len(), 1);
        delta["content"].as_str().unwrap().to_owned()
    }

    #[test]
    fn provisional_frame_is_exact_minimal_provider_shape() {
        let frame = encode_delta("alpha").unwrap();
        assert_eq!(
            frame,
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"alpha\"}}]}\n\n"
        );
        assert_eq!(provisional_content(&frame), "alpha");
        assert!(!frame.windows(13).any(|window| window == b"finish_reason"));
        assert!(!frame.windows(6).any(|window| window == b"[DONE]"));
    }

    #[test]
    fn delta_text_is_preserved_without_trimming() {
        for text in [
            " leading",
            "trailing ",
            "  ",
            "\ttab\t",
            "\n",
            "\r",
            "\r\n",
            "a\nb\r\nc",
            "\u{1}\u{7}\u{1f}",
        ] {
            let frame = encode_delta(text).unwrap();
            assert_eq!(provisional_content(&frame), text, "{text:?}");
            assert_eq!(
                frame.iter().filter(|byte| **byte == b'\n').count(),
                2,
                "raw LF escaped for {text:?}"
            );
        }
    }

    #[test]
    fn marker_text_cannot_forge_a_frame_or_completion() {
        let text = concat!(
            "before\n",
            "data: [DONE]\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"},",
            "\"finish_reason\":\"stop\"}]}\n\n",
            "after",
        );
        let frame = encode_delta(text).unwrap();
        assert_eq!(provisional_content(&frame), text);
        assert_eq!(
            frame.iter().filter(|byte| **byte == b'\n').count(),
            2,
            "marker text must stay on one data line"
        );
        // Even the literal marker text stays a JSON string value: the frame
        // still has exactly one choices entry, no finish key and no raw LF.
        let expected = format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{}}}}}]}}\n\n",
            serde_json::to_string(text).unwrap()
        );
        assert_eq!(frame, expected.as_bytes());
    }

    #[test]
    fn quotes_backslashes_and_unicode_round_trip() {
        let text = "\"quote\" \\backslash\\ /slash/ {brace} : colon é 😀 \u{2028}";
        let frame = encode_delta(text).unwrap();
        assert_eq!(provisional_content(&frame), text);
        assert_eq!(frame.windows(2).filter(|pair| *pair == b"\n\n").count(), 1);
    }

    #[test]
    fn rejects_empty_oversized_and_nul() {
        assert_eq!(encode_delta(""), Err(DownstreamEncodeError));
        assert_eq!(encode_delta("a\u{0}b"), Err(DownstreamEncodeError));
        assert_eq!(encode_delta("\u{0}"), Err(DownstreamEncodeError));

        let largest = "a".repeat(MAX_DELTA_UTF8_BYTES);
        assert_eq!(
            provisional_content(&encode_delta(&largest).unwrap()),
            largest
        );
        let too_long = "a".repeat(MAX_DELTA_UTF8_BYTES + 1);
        assert_eq!(encode_delta(&too_long), Err(DownstreamEncodeError));

        let multibyte = "é".repeat(MAX_DELTA_UTF8_BYTES / 2);
        assert_eq!(multibyte.len(), MAX_DELTA_UTF8_BYTES);
        assert_eq!(
            provisional_content(&encode_delta(&multibyte).unwrap()),
            multibyte
        );
        let multibyte_over = "é".repeat(MAX_DELTA_UTF8_BYTES / 2 + 1);
        assert_eq!(encode_delta(&multibyte_over), Err(DownstreamEncodeError));

        let emoji = "😀".repeat(MAX_DELTA_UTF8_BYTES / 4);
        assert_eq!(provisional_content(&encode_delta(&emoji).unwrap()), emoji);
        let emoji_over = "😀".repeat(MAX_DELTA_UTF8_BYTES / 4 + 1);
        assert_eq!(encode_delta(&emoji_over), Err(DownstreamEncodeError));
    }

    #[test]
    fn wire_cap_bounds_the_worst_case_escape() {
        assert_eq!(MAX_DELTA_UTF8_BYTES, 4_096);
        assert_eq!(MAX_WIRE_BYTES, 24_632);
        let worst = "\u{1}".repeat(MAX_DELTA_UTF8_BYTES);
        let frame = encode_delta(&worst).unwrap();
        assert_eq!(frame.len(), MAX_WIRE_BYTES);
        assert_eq!(provisional_content(&frame), worst);
        assert_eq!(encode_delta("a").unwrap().len(), 57);
    }

    #[test]
    fn success_requires_completed_stream_and_has_fixed_terminal() {
        let frame = encode_success(completed()).unwrap();
        assert_eq!(
            frame,
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{},",
                "\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )
            .as_bytes()
        );
        assert!(frame.len() <= MAX_WIRE_BYTES);
        let terminal = &frame[..frame.len() - "data: [DONE]\n\n".len()];
        let value = payload(terminal);
        let choices = value["choices"].as_array().unwrap();
        assert_eq!(choices.len(), 1);
        let choice = choices[0].as_object().unwrap();
        assert_eq!(choice.len(), 3);
        assert_eq!(choice["index"], 0);
        assert_eq!(choice["delta"], serde_json::json!({}));
        assert_eq!(choice["finish_reason"], "stop");
        assert!(frame.ends_with(b"data: [DONE]\n\n"));
    }

    #[test]
    fn success_is_unavailable_until_terminal_done_and_clean_eof() {
        let stream = accepted_stream("\"a\"", "\"b\"");
        for end in 0..stream.len() {
            let mut decoder = SseDecoder::new();
            decoder.feed(&stream[..end]).unwrap();
            assert!(
                decoder.finish_at_eof().is_err(),
                "completion at prefix {end}"
            );
        }

        let mut decoder = SseDecoder::new();
        decoder.feed(&stream).unwrap();
        assert!(decoder.finish_at_eof().is_ok());

        // Feeding the exact terminal alone, or stopping right after either
        // delta, never yields proof: premature terminal bytes poison the
        // decoder instead.
        for partial in [
            TERMINAL_AND_DONE.as_bytes().to_vec(),
            delta_frame(1, "\"a\""),
            [delta_frame(1, "\"a\""), delta_frame(2, "\"b\"")].concat(),
        ] {
            let mut decoder = SseDecoder::new();
            let unavailable = match decoder.feed(&partial) {
                Ok(_) => decoder.finish_at_eof().is_err(),
                Err(_) => true,
            };
            assert!(unavailable);
        }
    }

    #[test]
    fn api_requires_the_opaque_sse_completion_proof() {
        // A function-item coercion pins both public signatures. Completed
        // output cannot be requested without `sse::CompletedStream`, whose
        // private field only `SseDecoder::finish_at_eof` can mint; there is no
        // local proof type or unconditional finish writer.
        let _: fn(CompletedStream) -> Result<Vec<u8>, DownstreamEncodeError> = encode_success;
        let _: fn(&str) -> Result<Vec<u8>, DownstreamEncodeError> = encode_delta;
    }

    /// Minimal reimplementation of the Python provider's stream loop:
    /// `_SseDecoder` framing plus `_StreamState.handle` content/finish fields.
    #[derive(Default)]
    struct ProviderConsumer {
        line: Vec<u8>,
        data: Vec<Vec<u8>>,
        skip_lf: bool,
        text: String,
        finish_reason: Option<String>,
        saw_done: bool,
        failed: bool,
    }

    impl ProviderConsumer {
        fn feed(&mut self, chunk: &[u8]) {
            for &byte in chunk {
                if self.skip_lf {
                    self.skip_lf = false;
                    if byte == b'\n' {
                        continue;
                    }
                }
                match byte {
                    b'\r' => {
                        self.skip_lf = true;
                        self.end_line();
                    }
                    b'\n' => self.end_line(),
                    _ => self.line.push(byte),
                }
            }
        }

        fn close(&mut self) {
            if !self.line.is_empty() {
                self.end_line();
            }
            self.dispatch();
        }

        fn end_line(&mut self) {
            let line = std::mem::take(&mut self.line);
            if line.is_empty() {
                self.dispatch();
                return;
            }
            if line.starts_with(b":") {
                return;
            }
            let Some(value) = line.strip_prefix(b"data:") else {
                return;
            };
            let value = value.strip_prefix(b" ").unwrap_or(value);
            self.data.push(value.to_vec());
        }

        fn dispatch(&mut self) {
            if self.data.is_empty() {
                return;
            }
            let payload = self.data.join(b"\n".as_slice());
            self.data.clear();
            let Ok(data) = String::from_utf8(payload) else {
                self.failed = true;
                return;
            };
            let trimmed = data.trim();
            if trimmed.is_empty() {
                return;
            }
            if trimmed == "[DONE]" {
                self.saw_done = true;
                return;
            }
            let Ok(value) = serde_json::from_str::<Value>(&data) else {
                self.failed = true;
                return;
            };
            let Some(object) = value.as_object() else {
                self.failed = true;
                return;
            };
            let Some(choices) = object.get("choices").and_then(Value::as_array) else {
                return;
            };
            for choice in choices {
                let Some(choice) = choice.as_object() else {
                    continue;
                };
                if let Some(finish) = choice.get("finish_reason").and_then(Value::as_str) {
                    if !finish.is_empty() {
                        self.finish_reason = Some(finish.to_owned());
                    }
                }
                let Some(content) = choice
                    .get("delta")
                    .and_then(Value::as_object)
                    .and_then(|delta| delta.get("content"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                if !content.is_empty() {
                    self.text.push_str(content);
                }
            }
        }
    }

    #[test]
    fn provider_consumer_reassembles_every_split_point() {
        let first = "a\"b\\c\n\r\té😀";
        let second = "x\ndata: [DONE]\n\ndata: {\"choices\":[]}";
        let mut stream = encode_delta(first).unwrap();
        stream.extend_from_slice(&encode_delta(second).unwrap());
        stream.extend_from_slice(&encode_success(completed()).unwrap());

        for split in 0..=stream.len() {
            let mut consumer = ProviderConsumer::default();
            consumer.feed(&stream[..split]);
            consumer.feed(&stream[split..]);
            consumer.close();
            assert!(!consumer.failed, "split {split}");
            assert_eq!(consumer.text, format!("{first}{second}"), "split {split}");
            assert_eq!(consumer.finish_reason.as_deref(), Some("stop"));
            assert!(consumer.saw_done);
        }
    }

    #[test]
    fn error_display_is_content_free() {
        let error = encode_delta("SECRET\u{0}").unwrap_err();
        let rendered = format!("{error}");
        assert_eq!(rendered, "malformed downstream provider frame");
        assert!(!rendered.contains("SECRET"));
        assert_eq!(format!("{error:?}"), "DownstreamEncodeError");
    }
}
