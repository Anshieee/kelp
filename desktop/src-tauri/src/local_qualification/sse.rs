//! Strict incremental decoder for the closed local-qualification preview wire.
//!
//! The only accepted byte stream is exactly what
//! `local-qualification-gateway/preview_wire_codec.py` renders with
//! `encode_delta(1, ..)`, `encode_delta(2, ..)` and `encode_finish()`, followed
//! by a clean end of body:
//!
//! ```text
//! id: 1
//! event: delta
//! data: {"text":"<json string>"}
//!
//! id: 2
//! event: delta
//! data: {"text":"<json string>"}
//!
//! id: 3
//! event: terminal
//! data: {"finish_reason":"stop"}
//!
//! data: [DONE]
//!
//! ```
//!
//! Records are delimited by LF only; a CR anywhere in the stream is rejected,
//! so the accepted wire is byte-exact rather than merely SSE-shaped. Each
//! record is validated line by line and a text delta is released only once its
//! record terminator has been seen, in `id: 1` then `id: 2` order.
//!
//! [`SseDecoder::feed`] returns validated text deltas and nothing else: it has
//! no success or terminal return path, so no feed can be mistaken for
//! completion. Terminal proof comes solely from
//! [`SseDecoder::finish_at_eof`], which consumes the decoder and succeeds only
//! for the complete four-record sequence, with no trailing byte and no pending
//! line fragment. A caller must never invoke it on a transport error; this
//! module makes no claim about bytes it has not seen.
//!
//! Any violation poisons the decoder: every later `feed` and `finish_at_eof`
//! fails, so an invalid stream can never resume or report completion.
//! Buffers are bounded by [`MAX_RECORD_BYTES`] and [`MAX_STREAM_BYTES`];
//! [`MAX_DELTA_UTF8_BYTES`] matches the codec's per-delta content bound. The
//! error type carries no caller payload and formats fixed text.
//!
//! [`parse_finalized_replay`] reuses the same record parser and the same
//! non-minting end-of-body check to validate the committed suffix served for
//! `?after=N` (`0..=3` in `preview_wire_codec.py`). It returns a typed
//! [`ReplaySuffix`], never a [`CompletedStream`], starts directly at the first
//! expected record without synthesizing an earlier prefix, and performs no
//! encoding or dispatch. A future transport must call it only after a clean
//! decoded end of body for the expected replay route.

#![forbid(unsafe_code)]

use std::fmt;

/// Maximum UTF-8 byte length of one accepted delta text, matching
/// `MAX_DELTA_BYTES` in `preview_wire_codec.py`.
pub(crate) const MAX_DELTA_UTF8_BYTES: usize = 4 * 1024;

/// Maximum accepted bytes for one SSE line and therefore one record.
///
/// The codec escapes with `ensure_ascii`, whose worst case is six ASCII bytes
/// per input byte (`\u0001`), i.e. 24 576 payload bytes for a maximal delta
/// plus the fixed `data: {"text":` head and `}` tail. 32 KiB bounds the
/// partial-line buffer with headroom for that expansion.
pub(crate) const MAX_RECORD_BYTES: usize = 32 * 1024;

/// Maximum accepted bytes for the whole stream: two delta records, the
/// terminal record and the `[DONE]` record, each below [`MAX_RECORD_BYTES`].
pub(crate) const MAX_STREAM_BYTES: usize = 4 * MAX_RECORD_BYTES;

/// Exact first line of a delta record, varying only by sequence number.
const DELTA_ID_ONE: &[u8] = b"id: 1";
/// Exact first line of the second delta record.
const DELTA_ID_TWO: &[u8] = b"id: 2";
/// Exact first line of the terminal record.
const TERMINAL_ID: &[u8] = b"id: 3";
/// Exact event line of a delta record.
const DELTA_EVENT: &[u8] = b"event: delta";
/// Exact event line of the terminal record.
const TERMINAL_EVENT: &[u8] = b"event: terminal";
/// Exact `data:` head of a delta record, including the JSON key and colon.
const DELTA_DATA_HEAD: &[u8] = b"data: {\"text\":";
/// Exact terminal data line; no other field or value is accepted.
const TERMINAL_DATA: &[u8] = b"data: {\"finish_reason\":\"stop\"}";
/// Exact sole line of the final record; the codec emits no `id:`/`event:` here.
const DONE_DATA: &[u8] = b"data: [DONE]";

/// Fixed, payload-free refusal from the preview decoder.
///
/// Display and Debug never echo frame bytes, text, or identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SseDecodeError;

impl fmt::Display for SseDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("malformed preview stream")
    }
}

impl std::error::Error for SseDecodeError {}

/// Proof that a decoder consumed the complete exact sequence and clean EOF.
///
/// The private field keeps other modules from constructing it; only
/// [`SseDecoder::finish_at_eof`] can mint one.
#[derive(Debug)]
pub(crate) struct CompletedStream {
    _proof: (),
}

/// Closed replay cursor: the last committed sequence the client already holds.
///
/// Mirrors the only route digits accepted by `_REPLAY_PATH` in
/// `preview_wire_codec.py`, i.e. `after=([0-3])`. No other cursor exists, so a
/// replay suffix can never ask the parser to skip or repeat a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplayCursor {
    /// `after=0`: both deltas, then terminal and `[DONE]`.
    Zero,
    /// `after=1`: delta 2, then terminal and `[DONE]`.
    One,
    /// `after=2`: terminal and `[DONE]` only.
    Two,
    /// `after=3`: exactly an empty body.
    Three,
}

impl ReplayCursor {
    /// Parse the single ASCII digit from the accepted `after=` route value.
    ///
    /// Returns `None` for every byte outside `b'0'..=b'3'`, so a future
    /// transport cannot widen the closed cursor range.
    pub(crate) const fn from_route_digit(digit: u8) -> Option<Self> {
        match digit {
            b'0' => Some(Self::Zero),
            b'1' => Some(Self::One),
            b'2' => Some(Self::Two),
            b'3' => Some(Self::Three),
            _ => None,
        }
    }

    /// First record expected in this cursor's suffix.
    const fn starting_stage(self) -> Stage {
        match self {
            Self::Zero => Stage::DeltaOne,
            Self::One => Stage::DeltaTwo,
            Self::Two => Stage::Terminal,
            Self::Three => Stage::Complete,
        }
    }

    /// Sequence number of the first returned delta, if this suffix has one.
    const fn first_delta_sequence(self) -> Option<u8> {
        match self {
            Self::Zero => Some(1),
            Self::One => Some(2),
            Self::Two | Self::Three => None,
        }
    }
}

/// Validated committed replay suffix, with no live-completion proof.
///
/// Deliberately distinct from [`CompletedStream`]: replay validation proves a
/// committed suffix was reproduced exactly, not that a live dispatch stream
/// reached a clean end of body. `deltas` holds the ordered `(sequence, text)`
/// pairs the suffix carries; the terminal and `[DONE]` records are validated
/// but expose no text. Only [`ReplayCursor::Three`] has an exactly empty
/// body, which [`Self::is_empty`] reports.
pub(crate) struct ReplaySuffix {
    cursor: ReplayCursor,
    deltas: Vec<(u8, String)>,
}

impl ReplaySuffix {
    /// Cursor this suffix was validated for.
    pub(crate) fn cursor(&self) -> ReplayCursor {
        self.cursor
    }

    /// Ordered `(sequence, text)` deltas in this suffix, at most two.
    pub(crate) fn deltas(&self) -> &[(u8, String)] {
        &self.deltas
    }

    /// True only for the exact empty body served for `after=3`.
    pub(crate) fn is_empty(&self) -> bool {
        self.cursor == ReplayCursor::Three
    }
}

impl fmt::Debug for ReplaySuffix {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Keep replay body text out of Debug output.
        formatter
            .debug_struct("ReplaySuffix")
            .field("cursor", &self.cursor)
            .field("delta_count", &self.deltas.len())
            .finish()
    }
}

/// One accepted position in the fixed four-record sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Next record is `id: 1`, `event: delta`.
    DeltaOne,
    /// Next record is `id: 2`, `event: delta`.
    DeltaTwo,
    /// Next record is the fixed terminal record.
    Terminal,
    /// Next record is `data: [DONE]`.
    Done,
    /// The sequence is complete; no further byte is legal.
    Complete,
}

/// Incremental decoder for the accepted preview response body.
pub(crate) struct SseDecoder {
    stage: Stage,
    /// Lines already accepted in the current record, before its blank line.
    line_index: u8,
    /// Bytes of the current, not yet LF-terminated line.
    line: Vec<u8>,
    /// Text parsed from the current delta record's data line, released only
    /// when that record's blank terminator arrives.
    pending_text: Option<String>,
    /// Bytes accepted so far, bounded by [`MAX_STREAM_BYTES`].
    total_bytes: usize,
    finished: bool,
    poisoned: bool,
}

impl SseDecoder {
    /// Start a decoder for a fresh response body.
    pub(crate) fn new() -> Self {
        Self::start_at(Stage::DeltaOne)
    }

    /// Start a decoder at a replay suffix position.
    ///
    /// Deliberately private: callers cannot begin the live decoder at a later
    /// stage, so [`Self::finish_at_eof`] can only ever prove the complete live
    /// sequence. Replay uses this to enter at the cursor's first expected
    /// record without synthesizing an earlier prefix.
    fn start_at(stage: Stage) -> Self {
        Self {
            stage,
            line_index: 0,
            line: Vec::new(),
            pending_text: None,
            total_bytes: 0,
            finished: stage == Stage::Complete,
            poisoned: false,
        }
    }

    /// Consume the next body chunk and return any newly completed text deltas.
    ///
    /// Returns one [`MAX_DELTA_UTF8_BYTES`]-bounded text for each delta record
    /// whose blank terminator was reached in this chunk, in wire order. It
    /// never yields a terminal marker: completion is only available from
    /// [`Self::finish_at_eof`]. On error the decoder is poisoned and any deltas
    /// parsed from this chunk are discarded, so a caller never sees a partial
    /// success.
    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Result<Vec<String>, SseDecodeError> {
        let mut deltas = Vec::new();
        if self.poisoned {
            return Err(SseDecodeError);
        }
        if chunk.is_empty() {
            return Ok(deltas);
        }
        if self.finished || chunk.len() > MAX_STREAM_BYTES.saturating_sub(self.total_bytes) {
            return Err(self.poison());
        }
        self.total_bytes += chunk.len();

        for &byte in chunk {
            if self.finished {
                return Err(self.poison());
            }
            if byte == b'\n' {
                let line = std::mem::take(&mut self.line);
                let accepted = self.accept_line(&line, &mut deltas);
                if accepted.is_err() {
                    return Err(self.poison());
                }
            } else {
                if byte == b'\r' {
                    return Err(self.poison());
                }
                if self.line.len() >= MAX_RECORD_BYTES {
                    return Err(self.poison());
                }
                self.line.push(byte);
            }
        }
        Ok(deltas)
    }

    /// Prove the complete sequence at end of body.
    ///
    /// Consumes the decoder. Succeeds only after all four records were accepted
    /// exactly, no trailing byte was fed in any chunk, and no partial line
    /// remains. Call this only when the transport reported a clean end of body.
    pub(crate) fn finish_at_eof(self) -> Result<CompletedStream, SseDecodeError> {
        self.validate_at_eof()?;
        Ok(CompletedStream { _proof: () })
    }

    /// Verify exact completion without minting [`CompletedStream`].
    ///
    /// Shared by the live proof path and replay validation, so replay can
    /// never acquire the exclusive liveness proof and the two paths cannot
    /// drift in their end-of-body rules.
    fn validate_at_eof(&self) -> Result<(), SseDecodeError> {
        if self.poisoned
            || !self.finished
            || self.stage != Stage::Complete
            || self.line_index != 0
            || !self.line.is_empty()
            || self.pending_text.is_some()
        {
            return Err(SseDecodeError);
        }
        Ok(())
    }

    /// Accept one LF-terminated line, or end the current record for an empty
    /// line.
    fn accept_line(&mut self, line: &[u8], deltas: &mut Vec<String>) -> Result<(), SseDecodeError> {
        if line.is_empty() {
            return self.end_record(deltas);
        }
        let index = self.line_index;
        match self.stage {
            Stage::DeltaOne | Stage::DeltaTwo => match index {
                0 => {
                    let expected: &[u8] = match self.stage {
                        Stage::DeltaOne => DELTA_ID_ONE,
                        Stage::DeltaTwo => DELTA_ID_TWO,
                        _ => return Err(SseDecodeError),
                    };
                    if line != expected {
                        return Err(SseDecodeError);
                    }
                }
                1 => {
                    if line != DELTA_EVENT {
                        return Err(SseDecodeError);
                    }
                }
                2 => {
                    self.pending_text = Some(parse_delta_data(line)?);
                }
                _ => return Err(SseDecodeError),
            },
            Stage::Terminal => match index {
                0 => {
                    if line != TERMINAL_ID {
                        return Err(SseDecodeError);
                    }
                }
                1 => {
                    if line != TERMINAL_EVENT {
                        return Err(SseDecodeError);
                    }
                }
                2 => {
                    if line != TERMINAL_DATA {
                        return Err(SseDecodeError);
                    }
                }
                _ => return Err(SseDecodeError),
            },
            Stage::Done => match index {
                0 => {
                    if line != DONE_DATA {
                        return Err(SseDecodeError);
                    }
                }
                _ => return Err(SseDecodeError),
            },
            Stage::Complete => return Err(SseDecodeError),
        }
        self.line_index = index + 1;
        Ok(())
    }

    /// Finish the current record, releasing a delta only after its terminator.
    fn end_record(&mut self, deltas: &mut Vec<String>) -> Result<(), SseDecodeError> {
        let expected_lines = match self.stage {
            Stage::DeltaOne | Stage::DeltaTwo | Stage::Terminal => 3,
            Stage::Done => 1,
            Stage::Complete => return Err(SseDecodeError),
        };
        if self.line_index != expected_lines {
            return Err(SseDecodeError);
        }
        match self.stage {
            Stage::DeltaOne | Stage::DeltaTwo => {
                let text = self.pending_text.take().ok_or(SseDecodeError)?;
                deltas.push(text);
                self.stage = if self.stage == Stage::DeltaOne {
                    Stage::DeltaTwo
                } else {
                    Stage::Terminal
                };
            }
            Stage::Terminal => {
                if self.pending_text.is_some() {
                    return Err(SseDecodeError);
                }
                self.stage = Stage::Done;
            }
            Stage::Done => {
                self.stage = Stage::Complete;
                self.finished = true;
            }
            Stage::Complete => return Err(SseDecodeError),
        }
        self.line_index = 0;
        Ok(())
    }

    /// Move to the failed state and report the fixed refusal.
    fn poison(&mut self) -> SseDecodeError {
        self.poisoned = true;
        self.line = Vec::new();
        self.pending_text = None;
        SseDecodeError
    }
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Validate one finalised replay suffix for `cursor` and return its contents.
///
/// The caller must invoke this only after decoding a clean HTTP end of body for
/// the expected replay route. This function performs no transport, I/O,
/// dispatch, or encoding, and it never creates or returns a [`CompletedStream`]
/// (not even for `after=0`). It reuses the same record parser and the same
/// non-minting end-of-body check as the live decoder, starting directly at the
/// cursor's first expected record rather than synthesizing an earlier prefix.
pub(crate) fn parse_finalized_replay(
    cursor: ReplayCursor,
    body: &[u8],
) -> Result<ReplaySuffix, SseDecodeError> {
    let mut decoder = SseDecoder::start_at(cursor.starting_stage());
    let texts = decoder.feed(body)?;
    decoder.validate_at_eof()?;

    let mut deltas = Vec::with_capacity(texts.len());
    if let Some(first) = cursor.first_delta_sequence() {
        for (offset, text) in texts.into_iter().enumerate() {
            let offset = u8::try_from(offset).map_err(|_error| SseDecodeError)?;
            let sequence = first.checked_add(offset).ok_or(SseDecodeError)?;
            if sequence > 2 {
                return Err(SseDecodeError);
            }
            deltas.push((sequence, text));
        }
    } else if !texts.is_empty() {
        return Err(SseDecodeError);
    }
    Ok(ReplaySuffix { cursor, deltas })
}

/// Validate one delta `data:` line and return its exact text.
///
/// The line must be byte-exactly `data: {"text":<json string>}`: fixed head,
/// no space after the colon, no trailing bytes, and a single JSON string value.
/// `ensure_ascii` makes every accepted data line pure ASCII, so a raw non-ASCII
/// byte is rejected. The exact framing requires one JSON string and no extra
/// object fields, including duplicates. Serde decodes only that string and
/// rejects invalid escapes and lone surrogates; this function then enforces the
/// codec's empty, NUL and UTF-8 size rules. The string body is validated rather than
/// re-encoded, so any valid JSON escape spelling of the same text is accepted
/// while the frame stays byte-exact. Text is returned unchanged: no trimming
/// or normalization.
fn parse_delta_data(line: &[u8]) -> Result<String, SseDecodeError> {
    if !line.starts_with(DELTA_DATA_HEAD) || !line.is_ascii() || line.last() != Some(&b'}') {
        return Err(SseDecodeError);
    }
    let inner = &line[DELTA_DATA_HEAD.len()..line.len() - 1];
    if inner.len() < 2 || inner.first() != Some(&b'"') || inner.last() != Some(&b'"') {
        return Err(SseDecodeError);
    }
    let text: String = serde_json::from_slice(inner).map_err(|_error| SseDecodeError)?;
    if text.is_empty() || text.len() > MAX_DELTA_UTF8_BYTES || text.contains('\u{0}') {
        return Err(SseDecodeError);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact terminal record followed by the exact `[DONE]` record, matching
    /// `encode_finish()`.
    const TERMINAL_AND_DONE: &str = concat!(
        "id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n",
        "data: [DONE]\n\n",
    );
    const TERMINAL_FRAME: &str = "id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n";
    const DONE_FRAME: &str = "data: [DONE]\n\n";

    /// Render one delta record around an already-quoted JSON string literal.
    fn delta_frame(seq: u8, json_string: &str) -> Vec<u8> {
        format!("id: {seq}\nevent: delta\ndata: {{\"text\":{json_string}}}\n\n").into_bytes()
    }

    /// Render a delta record around an arbitrary raw data payload.
    fn raw_frame(seq: u8, payload: &str) -> Vec<u8> {
        format!("id: {seq}\nevent: delta\ndata: {payload}\n\n").into_bytes()
    }

    /// Render the accepted four-record stream for two JSON string literals.
    fn wire(json_one: &str, json_two: &str) -> Vec<u8> {
        let mut bytes = delta_frame(1, json_one);
        bytes.extend_from_slice(&delta_frame(2, json_two));
        bytes.extend_from_slice(TERMINAL_AND_DONE.as_bytes());
        bytes
    }

    /// Decode a whole stream in one chunk and require clean completion.
    fn decode_all(stream: &[u8]) -> Result<Vec<String>, SseDecodeError> {
        let mut decoder = SseDecoder::new();
        let deltas = decoder.feed(stream)?;
        decoder.finish_at_eof()?;
        Ok(deltas)
    }

    #[test]
    fn wire_shape_is_pinned() {
        assert_eq!(MAX_DELTA_UTF8_BYTES, 4_096);
        let stream = String::from_utf8(wire("\"alpha\"", "\"beta\"")).unwrap();
        assert_eq!(
            stream,
            concat!(
                "id: 1\nevent: delta\ndata: {\"text\":\"alpha\"}\n\n",
                "id: 2\nevent: delta\ndata: {\"text\":\"beta\"}\n\n",
                "id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n",
                "data: [DONE]\n\n",
            )
        );
    }

    #[test]
    fn accepts_whole_stream() {
        let mut decoder = SseDecoder::new();
        let deltas = decoder.feed(&wire("\"alpha\"", "\"beta\"")).unwrap();
        assert_eq!(deltas, ["alpha", "beta"]);
        assert!(decoder.finish_at_eof().is_ok());
    }

    #[test]
    fn accepts_every_split_point() {
        let stream = wire("\"he\\\"llo\\\\n\"", "\"\\u00e9\\ud83d\\ude00\"");
        for split in 0..=stream.len() {
            let mut decoder = SseDecoder::new();
            let mut deltas = decoder.feed(&stream[..split]).unwrap();
            assert!(deltas.len() <= 2, "too many deltas at split {split}");
            deltas.extend(decoder.feed(&stream[split..]).unwrap());
            assert!(
                decoder.finish_at_eof().is_ok(),
                "completion failed at split {split}"
            );
            assert_eq!(deltas, ["he\"llo\\n", "é😀"], "split {split}");
        }
    }

    #[test]
    fn accepts_one_byte_at_a_time() {
        let stream = wire("\"alpha\"", "\"beta\"");
        let mut decoder = SseDecoder::new();
        let mut deltas = Vec::new();
        for byte in &stream {
            deltas.extend(decoder.feed(std::slice::from_ref(byte)).unwrap());
        }
        assert_eq!(deltas, ["alpha", "beta"]);
        assert!(decoder.finish_at_eof().is_ok());
    }

    #[test]
    fn releases_deltas_before_terminal_frames() {
        let mut decoder = SseDecoder::new();
        assert_eq!(
            decoder.feed(&delta_frame(1, "\"alpha\"")).unwrap(),
            ["alpha"]
        );
        assert_eq!(decoder.feed(&delta_frame(2, "\"beta\"")).unwrap(), ["beta"]);
        assert!(decoder.feed(TERMINAL_FRAME.as_bytes()).unwrap().is_empty());
        assert!(decoder.feed(DONE_FRAME.as_bytes()).unwrap().is_empty());
        assert!(decoder.finish_at_eof().is_ok());
    }

    #[test]
    fn finish_fails_before_done_record() {
        let mut decoder = SseDecoder::new();
        decoder.feed(&delta_frame(1, "\"alpha\"")).unwrap();
        assert!(decoder.finish_at_eof().is_err());

        let mut decoder = SseDecoder::new();
        decoder.feed(&delta_frame(1, "\"alpha\"")).unwrap();
        decoder.feed(&delta_frame(2, "\"beta\"")).unwrap();
        decoder.feed(TERMINAL_FRAME.as_bytes()).unwrap();
        assert!(decoder.finish_at_eof().is_err());
    }

    #[test]
    fn finish_requires_no_pending_fragment() {
        let stream = wire("\"a\"", "\"b\"");
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(&stream[..stream.len() - 1]).is_ok());
        assert!(decoder.finish_at_eof().is_err());
    }

    #[test]
    fn rejects_every_truncated_prefix() {
        let stream = wire("\"alpha\"", "\"beta\"");
        for end in 0..stream.len() {
            let mut decoder = SseDecoder::new();
            assert!(
                decoder.feed(&stream[..end]).is_ok(),
                "prefix feed failed at {end}"
            );
            assert!(
                decoder.finish_at_eof().is_err(),
                "false completion at prefix {end}"
            );
        }
        assert!(decode_all(&stream).is_ok());
    }

    #[test]
    fn rejects_extra_byte_after_every_prefix() {
        let stream = wire("\"alpha\"", "\"beta\"");
        for end in 0..stream.len() {
            for extra in *b"X\n\r" {
                let mut input = stream[..end].to_vec();
                input.push(extra);
                if input == stream {
                    // This one reconstruction is the accepted stream itself.
                    continue;
                }
                let mut decoder = SseDecoder::new();
                let completion = match decoder.feed(&input) {
                    Ok(_) => decoder.finish_at_eof().is_ok(),
                    Err(_) => false,
                };
                assert!(!completion, "extra {extra:?} completed at prefix {end}");
            }
        }
    }

    #[test]
    fn rejects_extra_bytes_after_done_in_same_chunk() {
        for suffix in ["X", "\n", " ", "data: [DONE]\n\n", "id: 3\n"] {
            let mut stream = wire("\"alpha\"", "\"beta\"");
            stream.extend_from_slice(suffix.as_bytes());
            let mut decoder = SseDecoder::new();
            assert!(decoder.feed(&stream).is_err(), "suffix {suffix:?} accepted");
            assert!(
                decoder.finish_at_eof().is_err(),
                "suffix {suffix:?} completed"
            );
        }
    }

    #[test]
    fn rejects_extra_bytes_after_done_in_later_chunk() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(&wire("\"alpha\"", "\"beta\"")).unwrap().len() == 2);
        assert!(decoder.feed(b"X").is_err());
        assert!(decoder.finish_at_eof().is_err());

        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(&wire("\"alpha\"", "\"beta\"")).unwrap().len() == 2);
        assert!(decoder.feed(DONE_FRAME.as_bytes()).is_err());
        assert!(decoder.finish_at_eof().is_err());
    }

    #[test]
    fn empty_chunk_after_done_stays_complete() {
        let mut decoder = SseDecoder::new();
        decoder.feed(&wire("\"alpha\"", "\"beta\"")).unwrap();
        assert!(decoder.feed(b"").unwrap().is_empty());
        assert!(decoder.finish_at_eof().is_ok());
    }

    #[test]
    fn rejects_finish_only_premature_done_and_out_of_order() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(TERMINAL_AND_DONE.as_bytes()).is_err());

        let mut decoder = SseDecoder::new();
        assert_eq!(decoder.feed(&delta_frame(1, "\"a\"")).unwrap(), ["a"]);
        assert!(decoder.feed(DONE_FRAME.as_bytes()).is_err());

        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(&delta_frame(2, "\"a\"")).is_err());

        let mut decoder = SseDecoder::new();
        decoder.feed(&delta_frame(1, "\"a\"")).unwrap();
        assert!(decoder.feed(TERMINAL_FRAME.as_bytes()).is_err());

        let mut decoder = SseDecoder::new();
        decoder.feed(&delta_frame(1, "\"a\"")).unwrap();
        decoder.feed(&delta_frame(2, "\"b\"")).unwrap();
        assert!(decoder.feed(DONE_FRAME.as_bytes()).is_err());
    }

    #[test]
    fn rejects_duplicate_and_skipped_ids() {
        let mut decoder = SseDecoder::new();
        decoder.feed(&delta_frame(1, "\"a\"")).unwrap();
        assert!(decoder.feed(&delta_frame(1, "\"b\"")).is_err());

        let mut decoder = SseDecoder::new();
        decoder.feed(&delta_frame(1, "\"a\"")).unwrap();
        decoder.feed(&delta_frame(2, "\"b\"")).unwrap();
        assert!(decoder.feed(&delta_frame(2, "\"c\"")).is_err());

        let mut decoder = SseDecoder::new();
        decoder.feed(&delta_frame(1, "\"a\"")).unwrap();
        decoder.feed(&delta_frame(2, "\"b\"")).unwrap();
        decoder.feed(TERMINAL_FRAME.as_bytes()).unwrap();
        assert!(decoder.feed(TERMINAL_FRAME.as_bytes()).is_err());
    }

    #[test]
    fn rejects_formatting_mutations() {
        let good = String::from_utf8(wire("\"a\"", "\"b\"")).unwrap();
        let cases = [
            good.replace('\n', "\r\n"),
            good.replace("id: 1", "id:1"),
            good.replace("id: 1", "id: 1 "),
            good.replace("event: delta", "event:delta"),
            good.replace("event: delta", "event: deltas"),
            good.replace("event: terminal", "event: finish"),
            good.replace("id: 3", "id: 4"),
            good.replace("data: {\"text\":\"a\"}", "data:{\"text\":\"a\"}"),
            good.replace("data: [DONE]", "data: [DONE] "),
            good.replace("data: [DONE]", "event: done\ndata: [DONE]"),
            good.replace(
                "data: {\"finish_reason\":\"stop\"}",
                "data: {\"finish_reason\":\"length\"}",
            ),
            good.replace(
                "data: {\"finish_reason\":\"stop\"}",
                "data: {\"finish_reason\":\"stop\",\"x\":1}",
            ),
            good.replacen("\n\n", "\n", 1),
            good.replace(
                "data: {\"text\":\"a\"}\n\n",
                "data: {\"text\":\"a\"}\nretry: 1\n\n",
            ),
            format!("\n{good}"),
        ];
        for case in cases {
            assert!(decode_all(case.as_bytes()).is_err(), "accepted {case:?}");
        }
    }

    #[test]
    fn rejects_invalid_payloads() {
        let cases = [
            "{\"text\":\"\"}",
            "{\"text\":\"\\u0000\"}",
            "{\"text\":0}",
            "{\"text\":null}",
            "{\"text\":[\"a\"]}",
            "{\"text\":true}",
            "{\"text\":\"a\",\"extra\":1}",
            "{\"text\":\"a\",\"text\":\"b\"}",
            "{\"text\": \"a\"}",
            "{\"text\":\"a\" }",
            " {\"text\":\"a\"}",
            "{\"text\":\"a\"}x",
            "{\"txt\":\"a\"}",
            "{}",
            "{\"text\":\"\\ud800\"}",
            "{\"text\":\"\\udfff\"}",
            "{\"text\":{\"a\":1}}",
            "{\"text\":\"é\"}",
            "{\"text\":\"\\u00e9\"} ",
        ];
        for payload in cases {
            let mut decoder = SseDecoder::new();
            assert!(
                decoder.feed(&raw_frame(1, payload)).is_err(),
                "accepted {payload:?}"
            );
            assert!(decoder.finish_at_eof().is_err(), "completed {payload:?}");
        }
    }

    #[test]
    fn accepts_escaped_text_verbatim() {
        let json = "\"a\\\"b\\\\c\\n\\r\\t\\u00e9\\ud83d\\ude00\"";
        let stream = wire(json, "\"}a}b\"");
        assert_eq!(decode_all(&stream).unwrap(), ["a\"b\\c\n\r\té😀", "}a}b"]);
    }

    #[test]
    fn rejects_non_ascii_and_nul_wire_bytes_without_recovery() {
        for raw in [b"\xff\n".as_slice(), b"id: \x80\n", b"id: 1\nevent: \x00\n"] {
            let mut decoder = SseDecoder::new();
            assert!(decoder.feed(raw).is_err());
            assert!(decoder.feed(b"").is_err());
            assert!(decoder.finish_at_eof().is_err());
        }
    }

    #[test]
    fn bounds_delta_text_by_utf8_bytes() {
        let largest = "a".repeat(MAX_DELTA_UTF8_BYTES);
        let stream = wire(&format!("\"{largest}\""), "\"b\"");
        assert_eq!(decode_all(&stream).unwrap(), [largest, "b".to_string()]);

        let too_long = "a".repeat(MAX_DELTA_UTF8_BYTES + 1);
        assert!(decode_all(&wire(&format!("\"{too_long}\""), "\"b\"")).is_err());

        // Multi-byte text counts UTF-8 bytes, not characters, and the codec's
        // ensure_ascii form spells each two-byte character as six ASCII bytes.
        let multibyte = "\\u00e9".repeat(MAX_DELTA_UTF8_BYTES / 2);
        assert!(decode_all(&wire(&format!("\"{multibyte}\""), "\"b\"")).is_ok());
        let multibyte_over = "\\u00e9".repeat(MAX_DELTA_UTF8_BYTES / 2 + 1);
        assert!(decode_all(&wire(&format!("\"{multibyte_over}\""), "\"b\"")).is_err());
    }

    #[test]
    fn accepts_worst_case_ascii_expansion() {
        let escaped = "\\u0001".repeat(MAX_DELTA_UTF8_BYTES);
        let inner = format!("\"{escaped}\"");
        let stream = wire(&inner, "\"b\"");
        assert!(stream.len() < MAX_STREAM_BYTES);
        let text = "\u{1}".repeat(MAX_DELTA_UTF8_BYTES);
        assert_eq!(decode_all(&stream).unwrap(), [text, "b".to_string()]);
    }

    #[test]
    fn rejects_oversized_line_and_stream() {
        let mut decoder = SseDecoder::new();
        let huge = "a".repeat(MAX_RECORD_BYTES + 1);
        assert!(decoder
            .feed(format!("id: 1\nevent: delta\ndata: {huge}").as_bytes())
            .is_err());
        assert!(decoder.finish_at_eof().is_err());

        let mut decoder = SseDecoder::new();
        let oversized = vec![b'a'; MAX_STREAM_BYTES + 1];
        assert!(decoder.feed(&oversized).is_err());
        assert!(decoder.finish_at_eof().is_err());
    }

    #[test]
    fn poison_is_sticky() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.feed(b"bogus\n").is_err());
        assert!(decoder.feed(&delta_frame(1, "\"a\"")).is_err());
        assert!(decoder.feed(b"").is_err());
        assert!(decoder.finish_at_eof().is_err());
    }

    #[test]
    fn error_display_is_content_free() {
        let error = decode_all(b"id: 1\nevent: delta\ndata: {\"text\":\"a\",\"SECRET\":\"x\"}\n\n")
            .unwrap_err();
        let rendered = format!("{error}");
        assert_eq!(rendered, "malformed preview stream");
        assert!(!rendered.contains("SECRET"));
        assert_eq!(format!("{error:?}"), "SseDecodeError");
    }

    /// Exact committed suffix served for `after=0`: both deltas, terminal and
    /// `[DONE]`.
    fn replay_after_zero() -> Vec<u8> {
        wire("\"alpha\"", "\"beta\"")
    }

    /// Exact committed suffix served for `after=1`: delta 2, terminal and
    /// `[DONE]`.
    fn replay_after_one() -> Vec<u8> {
        let mut body = delta_frame(2, "\"beta\"");
        body.extend_from_slice(TERMINAL_AND_DONE.as_bytes());
        body
    }

    /// Exact committed suffix served for `after=2`: terminal and `[DONE]`.
    fn replay_after_two() -> Vec<u8> {
        TERMINAL_AND_DONE.as_bytes().to_vec()
    }

    #[test]
    fn accepts_each_exact_finalized_replay_suffix() {
        let zero = parse_finalized_replay(ReplayCursor::Zero, &replay_after_zero()).unwrap();
        assert_eq!(zero.cursor(), ReplayCursor::Zero);
        assert_eq!(
            zero.deltas(),
            [(1u8, "alpha".to_string()), (2u8, "beta".to_string())]
        );
        assert!(!zero.is_empty());

        let one = parse_finalized_replay(ReplayCursor::One, &replay_after_one()).unwrap();
        assert_eq!(one.cursor(), ReplayCursor::One);
        assert_eq!(one.deltas(), [(2u8, "beta".to_string())]);
        assert!(!one.is_empty());

        let two = parse_finalized_replay(ReplayCursor::Two, &replay_after_two()).unwrap();
        assert_eq!(two.cursor(), ReplayCursor::Two);
        assert!(two.deltas().is_empty());
        // The body is the non-empty terminal plus `[DONE]` suffix.
        assert!(!two.is_empty());

        let three = parse_finalized_replay(ReplayCursor::Three, b"").unwrap();
        assert_eq!(three.cursor(), ReplayCursor::Three);
        assert!(three.deltas().is_empty());
        assert!(three.is_empty());
    }

    #[test]
    fn route_digit_api_accepts_only_the_closed_cursor_range() {
        for (digit, cursor) in [
            (b'0', ReplayCursor::Zero),
            (b'1', ReplayCursor::One),
            (b'2', ReplayCursor::Two),
            (b'3', ReplayCursor::Three),
        ] {
            assert_eq!(ReplayCursor::from_route_digit(digit), Some(cursor));
        }
        for digit in [
            b'4', b'5', b'9', b'a', b'A', b'-', b'+', b' ', b'\n', b'\0', 0x80, 0xff,
        ] {
            assert_eq!(
                ReplayCursor::from_route_digit(digit),
                None,
                "digit {digit:?}"
            );
        }
    }

    #[test]
    fn rejects_wrong_cursor_and_sequence_ids() {
        let cases = [
            (ReplayCursor::Zero, replay_after_one()),
            (ReplayCursor::Zero, replay_after_two()),
            (ReplayCursor::Zero, Vec::new()),
            (ReplayCursor::One, replay_after_zero()),
            (ReplayCursor::One, replay_after_two()),
            (ReplayCursor::One, Vec::new()),
            (ReplayCursor::Two, replay_after_zero()),
            (ReplayCursor::Two, replay_after_one()),
            (ReplayCursor::Two, Vec::new()),
            (ReplayCursor::Three, replay_after_zero()),
            (ReplayCursor::Three, replay_after_one()),
            (ReplayCursor::Three, replay_after_two()),
        ];
        for (cursor, body) in cases {
            assert!(
                parse_finalized_replay(cursor, &body).is_err(),
                "{cursor:?} accepted the wrong body"
            );
        }

        let mut wrong_second = delta_frame(1, "\"alpha\"");
        wrong_second.extend_from_slice(&delta_frame(3, "\"beta\""));
        wrong_second.extend_from_slice(TERMINAL_AND_DONE.as_bytes());
        assert!(parse_finalized_replay(ReplayCursor::Zero, &wrong_second).is_err());

        let wrong_terminal_id = String::from_utf8(replay_after_two())
            .unwrap()
            .replace("id: 3", "id: 2");
        assert!(parse_finalized_replay(ReplayCursor::Two, wrong_terminal_id.as_bytes()).is_err());
    }

    #[test]
    fn rejects_every_incomplete_replay_prefix() {
        for (cursor, body) in [
            (ReplayCursor::Zero, replay_after_zero()),
            (ReplayCursor::One, replay_after_one()),
            (ReplayCursor::Two, replay_after_two()),
        ] {
            for end in 0..body.len() {
                assert!(
                    parse_finalized_replay(cursor, &body[..end]).is_err(),
                    "{cursor:?} accepted prefix {end}"
                );
            }
            assert!(
                parse_finalized_replay(cursor, &body).is_ok(),
                "{cursor:?} rejected its full suffix"
            );
        }
    }

    #[test]
    fn after_three_accepts_only_the_exact_empty_body() {
        assert!(parse_finalized_replay(ReplayCursor::Three, b"")
            .unwrap()
            .is_empty());
        for body in [
            b" ".as_slice(),
            b"\n",
            b"\r",
            b"\r\n",
            b"\0",
            b"X",
            b"data: [DONE]\n\n",
            b"id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n",
        ] {
            assert!(
                parse_finalized_replay(ReplayCursor::Three, body).is_err(),
                "{body:?} accepted after 3"
            );
        }
        for reference in [replay_after_zero(), replay_after_one(), replay_after_two()] {
            for end in 1..=reference.len() {
                assert!(
                    parse_finalized_replay(ReplayCursor::Three, &reference[..end]).is_err(),
                    "prefix {end} accepted after 3"
                );
            }
        }
    }

    #[test]
    fn rejects_trailing_bytes_after_each_suffix() {
        for (cursor, body) in [
            (ReplayCursor::Zero, replay_after_zero()),
            (ReplayCursor::One, replay_after_one()),
            (ReplayCursor::Two, replay_after_two()),
        ] {
            for suffix in [
                "X",
                " ",
                "\n",
                "\r",
                "data: [DONE]\n\n",
                "id: 3\nevent: terminal\ndata: {\"finish_reason\":\"stop\"}\n\n",
            ] {
                let mut input = body.clone();
                input.extend_from_slice(suffix.as_bytes());
                assert!(
                    parse_finalized_replay(cursor, &input).is_err(),
                    "{cursor:?} accepted trailing {suffix:?}"
                );
            }
        }
    }

    #[test]
    fn rejects_malformed_replay_records_and_payloads() {
        let good = String::from_utf8(replay_after_zero()).unwrap();
        let cases = [
            good.replace('\n', "\r\n"),
            good.replace("id: 1", "id: 01"),
            good.replace("event: delta", "event: delta "),
            good.replace("id: 3", "id: 4"),
            good.replace("event: terminal", "event: finish"),
            good.replace(
                "data: {\"finish_reason\":\"stop\"}",
                "data: {\"finish_reason\":\"length\"}",
            ),
            good.replace(
                "data: {\"finish_reason\":\"stop\"}",
                "data: {\"finish_reason\":\"stop\",\"x\":1}",
            ),
            good.replace("data: [DONE]", "data: [DONE] "),
            good.replace("data: [DONE]", "event: done\ndata: [DONE]"),
            format!("\n{good}"),
            good.replacen("\n\n", "\n", 1),
        ];
        for case in cases {
            assert!(
                parse_finalized_replay(ReplayCursor::Zero, case.as_bytes()).is_err(),
                "accepted {case:?}"
            );
        }

        for payload in [
            "{\"text\":\"a\",}",
            "{\"text\":\"\\ud800\"}",
            "{\"text\":\"a\"}x",
            "{\"text\":\"a\",\"text\":\"b\"}",
            "{\"text\":\"\"}",
            "{\"text\":\"\\u0000\"}",
            "{\"text\": \"a\"}",
            "{\"text\":\"é\"}",
        ] {
            let mut body = raw_frame(1, payload);
            body.extend_from_slice(&delta_frame(2, "\"b\""));
            body.extend_from_slice(TERMINAL_AND_DONE.as_bytes());
            assert!(
                parse_finalized_replay(ReplayCursor::Zero, &body).is_err(),
                "accepted {payload:?}"
            );
        }
    }

    #[test]
    fn replay_preserves_text_and_stream_bounds() {
        let largest = "a".repeat(MAX_DELTA_UTF8_BYTES);
        let body = wire(&format!("\"{largest}\""), "\"b\"");
        let parsed = parse_finalized_replay(ReplayCursor::Zero, &body).unwrap();
        assert_eq!(parsed.deltas()[0], (1u8, largest));

        let too_long = "a".repeat(MAX_DELTA_UTF8_BYTES + 1);
        assert!(parse_finalized_replay(
            ReplayCursor::Zero,
            &wire(&format!("\"{too_long}\""), "\"b\"")
        )
        .is_err());

        let oversized = vec![b'a'; MAX_STREAM_BYTES + 1];
        for cursor in [
            ReplayCursor::Zero,
            ReplayCursor::One,
            ReplayCursor::Two,
            ReplayCursor::Three,
        ] {
            assert!(parse_finalized_replay(cursor, &oversized).is_err());
        }
    }

    #[test]
    fn replay_outcome_is_typed_and_not_a_liveness_proof() {
        assert_ne!(
            std::any::type_name::<ReplaySuffix>(),
            std::any::type_name::<CompletedStream>()
        );

        // The replay path must not synthesize the earlier live prefix.
        let after_one = replay_after_one();
        let mut live = SseDecoder::new();
        assert!(live.feed(&after_one).is_err());
        let replay = parse_finalized_replay(ReplayCursor::One, &after_one).unwrap();
        assert_eq!(replay.deltas(), [(2u8, "beta".to_string())]);

        let after_two = replay_after_two();
        let mut live = SseDecoder::new();
        assert!(live.feed(&after_two).is_err());
        let replay = parse_finalized_replay(ReplayCursor::Two, &after_two).unwrap();
        assert!(!replay.is_empty());
    }

    #[test]
    fn replay_debug_and_errors_are_content_free() {
        let body = wire("\"REPLAY_SECRET_ONE\"", "\"REPLAY_SECRET_TWO\"");
        let parsed = parse_finalized_replay(ReplayCursor::Zero, &body).unwrap();
        let rendered = format!("{parsed:?}");
        assert!(!rendered.contains("REPLAY_SECRET"));
        assert!(rendered.contains("Zero"));

        let malformed = raw_frame(1, "{\"text\":\"REPLAY_SECRET_ONE\",}");
        let error = parse_finalized_replay(ReplayCursor::Zero, &malformed).unwrap_err();
        assert_eq!(error.to_string(), "malformed preview stream");
        assert_eq!(format!("{error:?}"), "SseDecodeError");
        assert!(!format!("{error:?}").contains("REPLAY_SECRET"));
    }
}
