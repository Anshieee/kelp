//! Private protocol adapter for the frozen Python stdio fixture. Not a production transport.

use super::replay_journal::{self, JournalError, Scope};
use super::{Event, StreamBoundary, Terminal, CANARY};
use crate::auth::AccountId;
use live_reader::{ActiveReader, Binding, Claim, ReaderError};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

const FRAME_LIMIT: usize = 16 * 1024; // Includes the trailing LF.
const EXCHANGE_LIMIT: Duration = Duration::from_secs(5);
const CLEANUP_LIMIT: Duration = Duration::from_millis(100);
const PYTHON: &str = "/usr/bin/python3";
const WORKER: &str = "/fixture/worker/stream_worker.py";
const GATEWAY: &str = "/fixture/worker/gateway.py";
const WORK_DIR: &str = "/work/worker";
const HOME: &str = "/work/home";
const PREVIEW_REPLAY_DIR: &str = "/work/preview-replay";
// Fixed harness-owned ID in the combined run's disposable /work, never from Python.
const PREVIEW_LAUNCH: &str = "combined-preview-fixture-launch";
const PREVIEW_REQUEST: &str = "550e8400-e29b-41d4-a716-446655440020";
const PREVIEW_PROBE: &str = "550e8400-e29b-41d4-a716-446655440021";
const PREVIEW_CANCEL_REQUEST: &str = "550e8400-e29b-41d4-a716-446655440023";
const PREVIEW_REVOKED_REQUEST: &str = "550e8400-e29b-41d4-a716-446655440024";
const PREVIEW_PARTIAL: &str = "Hello, ";

// These are intentionally the only diagnostics crossing the adapter. Do not
// derive Debug for command structs or responses that can contain frame bodies.
#[derive(Debug)]
enum Fault {
    Isolation,
    Frame,
    Phase,
    Deadline,
    Io,
    Eof,
    Stderr,
    Worker,
    Cleanup,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Frame {
    Ready {
        v: u8,
        fake_sends: u64,
    },
    Delta {
        v: u8,
        text: String,
    },
    Result {
        v: u8,
        #[serde(deserialize_with = "string_enum")]
        code: Status,
        fake_sends: u64,
        #[serde(default, deserialize_with = "present_units")]
        usage_units: Option<u64>,
    },
    Error {
        v: u8,
        #[serde(deserialize_with = "string_enum")]
        code: ErrorCode,
        fake_sends: u64,
    },
}

fn string_enum<'de, D, T>(input: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    // Serde enums otherwise accept an externally tagged object as well as a string.
    let name = String::deserialize(input)?;
    T::deserialize(serde::de::value::StringDeserializer::new(name))
}

fn present_units<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(input).map(Some) // Explicit null is not equivalent to absent.
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    PreviewNotEnabled,
    InvalidCredential,
    InvalidPayload,
    UnsupportedModel,
    BudgetExceeded,
    StoreFailure,
    Denied,
    Duplicate,
    RequestIdConflict,
    Settled,
    Uncertain,
    Cancelled,
    InputEof, // Recognized on the wire, but EOF is not sent during an active exchange.
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ErrorCode {
    InvalidFrame,
    InvalidPhase,
    AccountingUncertain,
    WorkerFailure,
}

fn parse_frame(wire: &[u8]) -> Result<Frame, Fault> {
    let body = wire.strip_suffix(b"\n").ok_or(Fault::Frame)?;
    if wire.len() > FRAME_LIMIT
        || body.ends_with(b"\r")
        || body.contains(&b'\n')
        || body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{')
    {
        return Err(Fault::Frame);
    }
    // Deserialize to typed fields directly, not to Value (which loses
    // duplicate keys before validation).
    let frame = serde_json::from_slice(body).map_err(|_| Fault::Frame)?;
    let v = match &frame {
        Frame::Result {
            v,
            code,
            usage_units,
            ..
        } => {
            if (*code == Status::Settled) != usage_units.is_some() {
                return Err(Fault::Frame);
            }
            *v
        }
        Frame::Delta { v, text } if !text.is_empty() => *v,
        Frame::Delta { .. } => return Err(Fault::Frame),
        Frame::Ready { v, .. } | Frame::Error { v, .. } => *v,
    };
    if v != 1 {
        return Err(Fault::Frame);
    }
    Ok(frame)
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum CommandFrame<'a> {
    Setup {
        v: u8,
        accounts: &'a [Account<'a>; 2],
    },
    Infer {
        v: u8,
        credential: &'a str,
        payload: Payload<'a>,
    },
    Continue {
        v: u8,
    },
    Cancel {
        v: u8,
    },
}

#[derive(Serialize)]
pub(crate) struct Account<'a> {
    account_id: &'a str,
    credential: &'a str,
    expires_at: i64,
    granted: bool,
}

impl<'a> Account<'a> {
    pub(crate) fn from_issuer_binding(
        account_id: &'a AccountId,
        capability: &'a str,
        expires_at: i64,
        granted: bool,
    ) -> Self {
        Self {
            account_id: account_id.as_str(),
            credential: capability,
            expires_at,
            granted,
        }
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    request_id: &'a str,
    model: &'static str,
    text: &'a str,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    New,
    AwaitingReady,
    Idle,
    First,
    Barrier,
    Continued(u8),
    Cancelling,
    Closed,
}

enum Observation {
    Ready,
    Delta,
    Result(Status, u64),
}

#[derive(Default)]
struct Protocol {
    phase: Phase,
    sends: u64,
    stream: StreamBoundary,
    // Private identity captured per started stream. It is never derived from
    // reader input, so identical metadata on another adapter cannot match it.
    binding: Option<Binding>,
}

impl Protocol {
    fn advance(&mut self, from: Phase, to: Phase) -> Result<(), Fault> {
        if self.phase != from {
            return Err(Fault::Phase);
        }
        self.phase = to;
        Ok(())
    }

    fn setup(&mut self) -> Result<(), Fault> {
        self.advance(Phase::New, Phase::AwaitingReady)
    }

    fn infer(&mut self, owner: &Account<'_>, request_id: &str) -> Result<(), Fault> {
        // Bind to the trusted account object whose credential is sent below.
        let binding =
            Binding::new(owner.account_id, PREVIEW_LAUNCH, request_id).map_err(|_| Fault::Phase)?;
        // Replacing the stream is only visible to old readers through the
        // binding's private identity; reset before any new delta can be pushed.
        self.advance(Phase::Idle, Phase::First)?;
        self.binding = Some(binding);
        self.stream = StreamBoundary::default();
        Ok(())
    }

    fn start_reader(&self, claim: Claim<'_>) -> Result<ActiveReader, ReaderError> {
        let binding = self.binding.as_ref().ok_or(ReaderError::Unbound)?;
        ActiveReader::start(binding, claim)
    }

    fn resume_reader(
        &self,
        claim: Claim<'_>,
        checkpoint: &live_reader::Checkpoint,
    ) -> Result<ActiveReader, ReaderError> {
        let binding = self.binding.as_ref().ok_or(ReaderError::Unbound)?;
        let consumed = self.stream.replay_from(0).len();
        ActiveReader::resume(binding, claim, checkpoint, consumed)
    }

    fn poll_reader<'s>(&'s self, reader: &mut ActiveReader) -> Result<&'s [Event], ReaderError> {
        let binding = self.binding.as_ref().ok_or(ReaderError::Unbound)?;
        reader.poll(binding, &self.stream)
    }

    fn control(&mut self, cancel: bool) -> Result<(), Fault> {
        self.advance(
            Phase::Barrier,
            if cancel {
                Phase::Cancelling
            } else {
                Phase::Continued(0)
            },
        )
    }

    fn accept(&mut self, frame: Frame) -> Result<Observation, Fault> {
        match (self.phase, frame) {
            (Phase::AwaitingReady, Frame::Ready { fake_sends: 0, .. }) => {
                self.phase = Phase::Idle;
                Ok(Observation::Ready)
            }
            (Phase::First, Frame::Delta { text, .. }) => {
                self.sends = self.sends.checked_add(1).ok_or(Fault::Phase)?;
                self.phase = Phase::Barrier;
                self.stream.push_delta(&text);
                Ok(Observation::Delta)
            }
            // The frozen fake sends exactly two further deltas after continue.
            (Phase::Continued(count @ 0..=1), Frame::Delta { text, .. }) => {
                self.phase = Phase::Continued(count + 1);
                self.stream.push_delta(&text);
                Ok(Observation::Delta)
            }
            (
                phase,
                Frame::Result {
                    code,
                    fake_sends,
                    usage_units,
                    ..
                },
            ) if fake_sends == self.sends => {
                let terminal = match (phase, code, usage_units) {
                    (Phase::Continued(2), Status::Settled, Some(3)) => Terminal::Success,
                    (Phase::Cancelling, Status::Cancelled, None) => Terminal::Cancelled,
                    (Phase::Continued(2) | Phase::Cancelling, Status::Uncertain, None) => {
                        Terminal::Failed
                    }
                    (
                        Phase::First,
                        Status::PreviewNotEnabled
                        | Status::InvalidCredential
                        | Status::InvalidPayload
                        | Status::UnsupportedModel
                        | Status::BudgetExceeded
                        | Status::StoreFailure
                        | Status::Denied
                        | Status::Duplicate
                        | Status::RequestIdConflict,
                        None,
                    ) => Terminal::Failed,
                    _ => return Err(Fault::Phase),
                };
                self.stream.finish(terminal);
                self.phase = Phase::Idle;
                Ok(Observation::Result(code, fake_sends))
            }
            (
                Phase::AwaitingReady | Phase::First | Phase::Continued(_) | Phase::Cancelling,
                Frame::Error {
                    code:
                        ErrorCode::InvalidFrame
                        | ErrorCode::InvalidPhase
                        | ErrorCode::AccountingUncertain
                        | ErrorCode::WorkerFailure,
                    fake_sends,
                    ..
                },
            ) if fake_sends == self.sends => Err(Fault::Worker),
            _ => Err(Fault::Phase),
        }
    }

    fn fail(&mut self) {
        if matches!(
            self.phase,
            Phase::First | Phase::Barrier | Phase::Continued(_) | Phase::Cancelling
        ) {
            self.stream.finish(Terminal::Failed);
        }
        self.phase = Phase::Closed;
    }
}

fn isolation_guard() -> Result<(), Fault> {
    if env::var_os("KELP_PREVIEW_STREAM_PRIVATE_NS").as_deref() != Some("1".as_ref())
        || env::var_os("HOME").as_deref() != Some(HOME.as_ref())
        || [
            "DISPLAY",
            "XAUTHORITY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "DBUS_SESSION_BUS_ADDRESS",
            "DBUS_SYSTEM_BUS_ADDRESS",
        ]
        .iter()
        .any(|name| env::var_os(name).is_some())
        || !Path::new(WORK_DIR).is_dir()
        || !Path::new(HOME).is_dir()
        || ![PYTHON, WORKER, GATEWAY]
            .iter()
            .all(|path| Path::new(path).is_file())
        || !matches!(
            Path::new("/run/dbus/system_bus_socket").try_exists(),
            Ok(false)
        )
        || !matches!(Path::new("/tmp/.X11-unix").try_exists(), Ok(false))
    {
        return Err(Fault::Isolation);
    }
    match fs::read_dir("/home") {
        Ok(mut entries) => {
            if entries.next().is_none() {
                Ok(())
            } else {
                Err(Fault::Isolation)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(Fault::Isolation),
    }
}

/// Run the existing worker guard before the combined test starts Chromium.
/// The combined scenario also needs the separately pinned revocation operator;
/// the inference-only guard itself remains unchanged.
pub(crate) fn validate_worker_context() -> Result<(), &'static str> {
    isolation_guard().map_err(|_| "worker requires the private harness")?;
    if !Path::new(revocation::REVOKER).is_file() {
        return Err("worker requires the private harness");
    }
    Ok(())
}

/// Exercise only the fixture worker. Its inputs have no slot for a browser
/// bundle, Access verdict, issuer, subject, or session ID.
pub(crate) fn verify_bound_preview_round_trip(
    granted: Account<'_>,
    denied: Account<'_>,
) -> Result<(), &'static str> {
    const PROMPT: &str = "An invented account preview fixture prompt.";
    let accounts = [granted, denied];
    let [granted, denied] = &accounts;
    let mut worker = Worker::start().map_err(|_| "isolated worker start")?;
    worker.setup(&accounts).map_err(|_| "setup command")?;
    if !matches!(worker.next(), Ok(Observation::Ready)) {
        return Err("expected ready with zero sends");
    }

    // No Rust-side admission check: the denied browser's capability is sent
    // to Python and must resolve to an authenticated but ungranted account.
    worker
        .infer(denied, PREVIEW_REQUEST, PROMPT)
        .map_err(|_| "denied infer command")?;
    expect_no_dispatch(&mut worker, Status::PreviewNotEnabled, 0)?;

    // Exercise the frozen worker's model-input rejection separately from
    // Rust's delta filter. The fixture marker must not cause a fake send.
    worker
        .infer(granted, PREVIEW_PROBE, CANARY)
        .map_err(|_| "marker probe command")?;
    expect_no_dispatch(&mut worker, Status::InvalidPayload, 0)?;

    worker
        .infer(granted, PREVIEW_REQUEST, PROMPT)
        .map_err(|_| "granted infer command")?;
    let partial = [Event::Text(PREVIEW_PARTIAL.to_owned())];
    expect_delta(&mut worker, &partial, PREVIEW_PARTIAL)?;

    // Active-reader reconnect. The first view consumes the first partial only,
    // then detaches while the real worker is blocked at its barrier awaiting
    // the existing explicit continue. No reader operation dispatches anything.
    let checkpoint = {
        let mut reader = start_active_reader(&worker, granted, PREVIEW_LAUNCH, PREVIEW_REQUEST)
            .map_err(|_| "start first active reader")?;
        let first = worker
            .protocol
            .poll_reader(&mut reader)
            .map_err(|_| "read first partial")?;
        if first != partial.as_slice() || reader.cursor() != 1 {
            return Err("active reader did not consume exactly the first partial");
        }
        reader.detach()
    };

    // A valid granted checkpoint plus the actual other signed-in account must
    // not resume, even while the real worker is blocked at its barrier.
    if resume_active_reader(
        &worker,
        denied,
        PREVIEW_LAUNCH,
        PREVIEW_REQUEST,
        &checkpoint,
    )
    .err()
        != Some(ReaderError::Scope)
    {
        return Err("active reader accepted the other issuer's account");
    }

    let mut reader = resume_active_reader(
        &worker,
        granted,
        PREVIEW_LAUNCH,
        PREVIEW_REQUEST,
        &checkpoint,
    )
    .map_err(|_| "resume active reader at the exact end")?;
    if !worker
        .protocol
        .poll_reader(&mut reader)
        .map_err(|_| "poll pending reader")?
        .is_empty()
    {
        return Err("active reader released records while the worker was pending");
    }

    worker.control(false).map_err(|_| "continue at barrier")?;
    // First post-continue delta is only a marker prefix: no event, no bytes.
    expect_delta(&mut worker, &partial, PREVIEW_PARTIAL)?;
    if !worker
        .protocol
        .poll_reader(&mut reader)
        .map_err(|_| "poll split marker")?
        .is_empty()
    {
        return Err("active reader released an unresolved marker prefix");
    }
    let filtered = [partial[0].clone(), Event::Text("[filtered]".to_owned())];
    expect_delta(&mut worker, &filtered, "Hello, [filtered]")?;
    let suffix = worker
        .protocol
        .poll_reader(&mut reader)
        .map_err(|_| "poll filtered suffix")?;
    if suffix != [filtered[1].clone()].as_slice() {
        return Err("active reader did not reconnect for only the filtered suffix");
    }
    if !matches!(worker.next(), Ok(Observation::Result(Status::Settled, 1))) {
        return Err("expected settled with one send");
    }
    let terminal = worker
        .protocol
        .poll_reader(&mut reader)
        .map_err(|_| "poll genuine terminal")?;
    if terminal != [Event::Terminal(Terminal::Success)].as_slice() || reader.cursor() != 3 {
        return Err("active reader did not observe the genuine terminal exactly once");
    }
    let settled = reader.detach();
    let [first, second] = filtered;
    expect_sinks(
        &worker.protocol.stream,
        &[first, second, Event::Terminal(Terminal::Success)],
        "Hello, [filtered]",
    )?;

    // Preserve only the settled, filtered stream before the retry resets it.
    // The combined harness disposes of /work, including this fresh private directory.
    let replay_dir = Path::new(PREVIEW_REPLAY_DIR);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(replay_dir)
        .map_err(|_| "create private replay directory")?;
    let scope = Scope::new(granted.account_id, PREVIEW_LAUNCH, PREVIEW_REQUEST)
        .map_err(|_| "invalid fixture replay scope")?;
    replay_journal::store(replay_dir, scope, &worker.protocol.stream)
        .map_err(|_| "store finalized preview")?;

    // The same-worker duplicate is a separate check for no redispatch, not replay.
    worker
        .infer(granted, PREVIEW_REQUEST, PROMPT)
        .map_err(|_| "equivalent retry command")?;
    // The replacement has a fresh private stream identity. A fresh claim for
    // the current account still cannot resume the settled checkpoint.
    if resume_active_reader(&worker, granted, PREVIEW_LAUNCH, PREVIEW_REQUEST, &settled).err()
        != Some(ReaderError::Stale)
    {
        return Err("active reader survived stream replacement");
    }
    expect_no_dispatch(&mut worker, Status::Duplicate, 1)?;

    worker
        .infer(granted, PREVIEW_CANCEL_REQUEST, PROMPT)
        .map_err(|_| "cancellation infer command")?;
    expect_delta(&mut worker, &partial, PREVIEW_PARTIAL)?;
    worker.control(true).map_err(|_| "cancel at barrier")?;
    // The frozen worker emits Cancelled only after the uncertain accounting
    // state is committed. Check through the protocol, not the worker database.
    expect_cancelled(&mut worker)?;
    worker
        .infer(granted, PREVIEW_CANCEL_REQUEST, PROMPT)
        .map_err(|_| "cancelled request retry command")?;
    expect_no_dispatch(&mut worker, Status::Duplicate, 2)?;

    // The separate one-shot operator commits durable denial in the same
    // disposable store. Only its exact correlated acknowledgement can confirm
    // the operation; any failure remains unconfirmed and is never retried here.
    revocation::revoke_account(granted)?;
    // The retained original capability is resubmitted through the same running
    // worker. Revocation must surface as the fixed denial, not as an invalid or
    // expired credential, a duplicate, a new dispatch, or local success.
    worker
        .infer(granted, PREVIEW_REVOKED_REQUEST, PROMPT)
        .map_err(|_| "revoked infer command")?;
    if !matches!(worker.next(), Ok(Observation::Result(Status::Denied, 2))) {
        return Err("expected revoked capability denial with two sends");
    }
    expect_sinks(
        &worker.protocol.stream,
        &[Event::Terminal(Terminal::Failed)],
        "",
    )?;

    worker.shutdown().map_err(|_| "clean worker EOF and exit")?;

    // Reopen the finalized snapshot only after clean exit; this is neither
    // in-flight resume nor crash recovery and does not start another worker.
    verify_finalized_preview_replay(replay_dir, granted.account_id, denied.account_id)
}

fn reader_claim<'a>(
    owner: &'a Account<'_>,
    launch: &'a str,
    request: &'a str,
) -> Result<Claim<'a>, ReaderError> {
    Claim::new(owner.account_id, launch, request)
}

fn start_active_reader(
    worker: &Worker,
    owner: &Account<'_>,
    launch: &str,
    request: &str,
) -> Result<ActiveReader, ReaderError> {
    worker
        .protocol
        .start_reader(reader_claim(owner, launch, request)?)
}

fn resume_active_reader(
    worker: &Worker,
    owner: &Account<'_>,
    launch: &str,
    request: &str,
    checkpoint: &live_reader::Checkpoint,
) -> Result<ActiveReader, ReaderError> {
    worker
        .protocol
        .resume_reader(reader_claim(owner, launch, request)?, checkpoint)
}

fn expect_cancelled(worker: &mut Worker) -> Result<(), &'static str> {
    if !matches!(worker.next(), Ok(Observation::Result(Status::Cancelled, 2))) {
        return Err("expected cancelled with two sends");
    }
    expect_sinks(
        &worker.protocol.stream,
        &[
            Event::Text(PREVIEW_PARTIAL.to_owned()),
            Event::Terminal(Terminal::Cancelled),
        ],
        PREVIEW_PARTIAL,
    )
}

fn expect_no_dispatch(worker: &mut Worker, status: Status, sends: u64) -> Result<(), &'static str> {
    if !matches!(worker.next(), Ok(Observation::Result(code, total)) if code == status && total == sends)
    {
        return Err(match status {
            Status::PreviewNotEnabled => "expected ungranted denial with zero sends",
            Status::InvalidPayload => "expected marker rejection with zero sends",
            Status::Duplicate => "expected duplicate with no extra send",
            _ => "unexpected no-dispatch assertion",
        });
    }
    expect_sinks(
        &worker.protocol.stream,
        &[Event::Terminal(Terminal::Failed)],
        "",
    )
}

fn verify_finalized_preview_replay(
    dir: &Path,
    granted_account: &str,
    ungranted_account: &str,
) -> Result<(), &'static str> {
    const CURSOR: usize = 1;
    let scope = |account, launch, request| {
        Scope::new(account, launch, request).map_err(|_| "invalid fixture replay scope")
    };
    let matching = scope(granted_account, PREVIEW_LAUNCH, PREVIEW_REQUEST)?;
    let expected = [
        Event::Text(PREVIEW_PARTIAL.to_owned()),
        Event::Text("[filtered]".to_owned()),
        Event::Terminal(Terminal::Success),
    ];
    let full = replay_journal::replay(dir, matching, 0).map_err(|_| "reopen finalized preview")?;
    if full != expected {
        return Err("unexpected finalized preview replay");
    }
    let suffix =
        replay_journal::replay(dir, matching, CURSOR).map_err(|_| "resume finalized preview")?;
    if suffix != expected[CURSOR..] {
        return Err("unexpected finalized preview replay suffix");
    }

    for (other, failure) in [
        (
            scope(ungranted_account, PREVIEW_LAUNCH, PREVIEW_REQUEST)?,
            "expected replay rejection for ungranted account",
        ),
        (
            scope(
                "550e8400-e29b-41d4-a716-446655440022",
                PREVIEW_LAUNCH,
                PREVIEW_REQUEST,
            )?,
            "expected replay rejection for unrelated account",
        ),
        (
            scope(granted_account, "other-fixture-launch", PREVIEW_REQUEST)?,
            "expected replay rejection for wrong launch",
        ),
        (
            scope(granted_account, PREVIEW_LAUNCH, PREVIEW_PROBE)?,
            "expected replay rejection for wrong request",
        ),
    ] {
        if replay_journal::replay(dir, other, CURSOR) != Err(JournalError::ScopeMismatch) {
            return Err(failure);
        }
    }
    // Two text records and one terminal: four consumed records is out of range.
    if replay_journal::replay(dir, matching, 4) != Err(JournalError::InvalidCursor) {
        return Err("expected replay rejection for out-of-range cursor");
    }
    Ok(())
}

fn expect_delta(worker: &mut Worker, events: &[Event], message: &str) -> Result<(), &'static str> {
    if !matches!(worker.next(), Ok(Observation::Delta)) {
        return Err("expected worker delta before terminal");
    }
    expect_sinks(&worker.protocol.stream, events, message)
}

fn expect_sinks(
    stream: &StreamBoundary,
    events: &[Event],
    message: &str,
) -> Result<(), &'static str> {
    if stream.live == events
        && stream.replay_from(0) == events
        && stream.assistant_message == message
    {
        Ok(())
    } else {
        Err("unexpected filtered sink events or message")
    }
}

fn poll_timeout(now: Instant, deadline: Instant) -> Result<i32, Fault> {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return Err(Fault::Deadline);
    }
    Ok(remaining
        .as_nanos()
        .div_ceil(1_000_000)
        .min(i32::MAX as u128) as i32)
}

fn nonblocking(fd: RawFd) -> Result<(), Fault> {
    // SAFETY: fd is borrowed from a live owned pipe handle.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: Same live descriptor. F_SETFL takes an integer flag argument.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(Fault::Io);
    }
    Ok(())
}

#[derive(Default)]
struct CommandWire(Vec<u8>);

impl Write for CommandWire {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > FRAME_LIMIT - self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_command(command: CommandFrame<'_>) -> Result<Vec<u8>, Fault> {
    let mut wire = CommandWire::default();
    serde_json::to_writer(&mut wire, &command).map_err(|_| Fault::Frame)?;
    wire.write_all(b"\n").map_err(|_| Fault::Frame)?;
    Ok(wire.0)
}

fn read_stdout(reader: &mut impl Read, buffered: &mut Vec<u8>) -> Result<(), Fault> {
    let mut chunk = [0; 4096];
    let capacity = FRAME_LIMIT.saturating_sub(buffered.len()).min(chunk.len());
    if capacity == 0 {
        return Err(Fault::Frame);
    }
    match reader.read(&mut chunk[..capacity]) {
        Ok(0) if buffered.is_empty() => Err(Fault::Eof),
        Ok(0) => Err(Fault::Frame),
        Ok(read) => {
            buffered.extend_from_slice(&chunk[..read]);
            Ok(())
        }
        Err(error) if retry_io(&error) => Ok(()),
        Err(_) => Err(Fault::Io),
    }
}

trait FixtureChild: Send {
    fn kill(&mut self) -> io::Result<()>;
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    fn wait(&mut self) -> io::Result<ExitStatus>;
}

impl FixtureChild for Child {
    fn kill(&mut self) -> io::Result<()> {
        Child::kill(self)
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Child::wait(self)
    }
}

struct Worker {
    child: Option<Box<dyn FixtureChild>>,
    reaper: Sender<Box<dyn FixtureChild>>,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    stderr_open: bool,
    buffered: Vec<u8>,
    deadline: Instant,
    protocol: Protocol,
}

impl Worker {
    fn start() -> Result<Self, Fault> {
        isolation_guard()?;
        let reaper = start_reaper()?;
        let mut child = Command::new(PYTHON)
            .args(["-I", "-B", WORKER])
            .env_clear()
            .current_dir(WORK_DIR)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Fault::Io)?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            drop(pipes);
            terminate(Box::new(child), &reaper)?;
            return Err(Fault::Io);
        };
        let fds = [stdin.as_raw_fd(), stdout.as_raw_fd(), stderr.as_raw_fd()];
        let mut worker = Self {
            child: Some(Box::new(child)),
            reaper,
            stdin: Some(stdin),
            stdout,
            stderr,
            stderr_open: true,
            buffered: Vec::with_capacity(FRAME_LIMIT),
            deadline: Instant::now(),
            protocol: Protocol::default(),
        };
        worker.checked(fds.into_iter().try_for_each(nonblocking))?;
        Ok(worker)
    }

    fn setup(&mut self, accounts: &[Account<'_>; 2]) -> Result<(), Fault> {
        self.deadline = Instant::now() + EXCHANGE_LIMIT;
        let result = self
            .protocol
            .setup()
            .and_then(|()| self.send(CommandFrame::Setup { v: 1, accounts }));
        self.checked(result)
    }

    fn infer(&mut self, owner: &Account<'_>, request_id: &str, text: &str) -> Result<(), Fault> {
        self.deadline = Instant::now() + EXCHANGE_LIMIT;
        let result = self.protocol.infer(owner, request_id).and_then(|()| {
            self.send(CommandFrame::Infer {
                v: 1,
                credential: owner.credential,
                payload: Payload {
                    request_id,
                    model: "kelp-preview-text-1",
                    text,
                },
            })
        });
        self.checked(result)
    }

    fn control(&mut self, cancel: bool) -> Result<(), Fault> {
        let result = self.protocol.control(cancel).and_then(|()| {
            self.send(if cancel {
                CommandFrame::Cancel { v: 1 }
            } else {
                CommandFrame::Continue { v: 1 }
            })
        });
        self.checked(result)
    }

    fn next(&mut self) -> Result<Observation, Fault> {
        let result = match self.protocol.phase {
            Phase::AwaitingReady | Phase::First | Phase::Continued(_) | Phase::Cancelling => self
                .read_frame()
                .and_then(|frame| self.protocol.accept(frame)),
            _ => Err(Fault::Phase),
        };
        self.checked(result)
    }

    fn checked<T>(&mut self, result: Result<T, Fault>) -> Result<T, Fault> {
        result.or_else(|fault| {
            self.abort()?;
            Err(fault)
        })
    }

    fn send(&mut self, command: CommandFrame<'_>) -> Result<(), Fault> {
        let wire = encode_command(command)?;
        let mut pending = wire.as_slice();
        while !pending.is_empty() {
            if !self.buffered.is_empty() {
                return Err(Fault::Phase);
            }
            let fd = self.stdin.as_ref().ok_or(Fault::Io)?.as_raw_fd();
            self.wait_pipe(Some(fd))?;
            match self.stdin.as_mut().ok_or(Fault::Io)?.write(pending) {
                Ok(0) => return Err(Fault::Io),
                Ok(written) => pending = &pending[written..],
                Err(error) if retry_io(&error) => {}
                Err(_) => return Err(Fault::Io),
            }
        }
        Ok(())
    }

    fn read_frame(&mut self) -> Result<Frame, Fault> {
        loop {
            poll_timeout(Instant::now(), self.deadline)?;
            if let Some(lf) = self.buffered.iter().position(|byte| *byte == b'\n') {
                self.check_pending_output(false)?;
                let frame = parse_frame(&self.buffered[..=lf])?;
                if matches!(frame, Frame::Ready { .. } | Frame::Result { .. }) {
                    // Ready and result end an exchange. Reject suffix bytes
                    // already buffered or currently queued on stdout before
                    // entering Idle or publishing a terminal. Do not wait for
                    // or make any claim about future writes.
                    if lf + 1 != self.buffered.len() {
                        return Err(Fault::Phase);
                    }
                    self.check_pending_output(true)?;
                }
                self.buffered.drain(..=lf);
                return Ok(frame);
            }
            if self.buffered.len() == FRAME_LIMIT {
                return Err(Fault::Frame);
            }
            self.wait_pipe(None)?;
            read_stdout(&mut self.stdout, &mut self.buffered)?;
        }
    }

    fn check_pending_output(&mut self, stdout_suffix: bool) -> Result<(), Fault> {
        if !stdout_suffix && !self.stderr_open {
            return Ok(());
        }
        let mut pipes = [
            libc::pollfd {
                fd: if stdout_suffix {
                    self.stdout.as_raw_fd()
                } else {
                    -1
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if self.stderr_open {
                    self.stderr.as_raw_fd()
                } else {
                    -1
                },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            poll_timeout(Instant::now(), self.deadline)?;
            // SAFETY: pipes is writable; the descriptors belong to Worker,
            // and poll ignores negative descriptors.
            let ready = unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as libc::nfds_t, 0) };
            if ready >= 0 {
                poll_timeout(Instant::now(), self.deadline)?;
                let [stdout, stderr] = pipes.map(|pipe| pipe.revents);
                self.check_stderr_events(stderr)?;
                if stdout & (libc::POLLERR | libc::POLLNVAL) != 0 {
                    return Err(Fault::Io);
                }
                return if stdout & libc::POLLIN != 0 {
                    Err(Fault::Phase)
                } else {
                    Ok(()) // Bare stdout HUP has no suffix bytes.
                };
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(Fault::Io);
            }
        }
    }

    fn check_stderr_events(&mut self, events: libc::c_short) -> Result<(), Fault> {
        if events & libc::POLLIN != 0 {
            return Err(Fault::Stderr);
        }
        if events & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(Fault::Io);
        }
        if events & libc::POLLHUP != 0 {
            self.stderr_open = false;
        }
        Ok(())
    }

    // Monitor both output pipes even during a nonblocking write. A single
    // stderr byte is a failure; do not read, retain or disclose its contents.
    fn wait_pipe(&mut self, writing: Option<RawFd>) -> Result<(), Fault> {
        let mut pipes = [
            libc::pollfd {
                fd: self.stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if self.stderr_open {
                    self.stderr.as_raw_fd()
                } else {
                    -1
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: writing.unwrap_or(-1),
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        loop {
            let timeout = poll_timeout(Instant::now(), self.deadline)?;
            // SAFETY: `pipes` is a writable array of three pollfd structs; its
            // live descriptors are owned by Worker, and -1 is ignored by poll.
            let ready =
                unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as libc::nfds_t, timeout) };
            if ready == 0 {
                return Err(Fault::Deadline);
            }
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Fault::Io);
            }
            poll_timeout(Instant::now(), self.deadline)?;
            let [stdout, stderr, stdin] = pipes.map(|pipe| pipe.revents);
            self.check_stderr_events(stderr)?;
            if (stdout | stdin) & (libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(Fault::Io);
            }
            if !self.stderr_open {
                pipes[1].fd = -1;
            }
            if writing.is_none() && stdout & (libc::POLLIN | libc::POLLHUP) != 0 {
                return Ok(());
            }
            if writing.is_some() {
                if stdout & libc::POLLIN != 0 {
                    return Err(Fault::Phase);
                }
                if (stdout | stdin) & libc::POLLHUP != 0 {
                    return Err(Fault::Eof);
                }
                if stdin & libc::POLLOUT != 0 {
                    return Ok(());
                }
            }
        }
    }

    fn shutdown(mut self) -> Result<(), Fault> {
        let result = self.finish_shutdown();
        self.checked(result)
    }

    fn finish_shutdown(&mut self) -> Result<(), Fault> {
        self.protocol.advance(Phase::Idle, Phase::Closed)?;
        self.deadline = Instant::now() + EXCHANGE_LIMIT;
        self.stdin.take();
        match self.read_frame() {
            Err(Fault::Eof) => {}
            Err(fault) => return Err(fault),
            Ok(_) => return Err(Fault::Phase),
        }
        let child = self.child.as_deref_mut().ok_or(Fault::Io)?;
        let status = reap_before(child, self.deadline)?;
        // Already reaped. Still check stderr for writes after stdout EOF.
        self.child.take();
        self.check_pending_output(false)?;
        if status.success() {
            Ok(())
        } else {
            Err(Fault::Worker)
        }
    }

    fn abort(&mut self) -> Result<(), Fault> {
        self.stdin.take();
        self.protocol.fail();
        if let Some(child) = self.child.take() {
            terminate(child, &self.reaper)?;
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Drop has no diagnostic channel and must not wait for child exit.
        self.stdin.take();
        if let Some(child) = self.child.take() {
            hand_off(child, &self.reaper);
        }
    }
}

fn retry_io(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

fn start_reaper() -> Result<Sender<Box<dyn FixtureChild>>, Fault> {
    let (sender, pending) = mpsc::channel::<Box<dyn FixtureChild>>();
    thread::Builder::new()
        .name("preview-fixture-reaper".into())
        .spawn(move || {
            if let Ok(mut child) = pending.recv() {
                let _ = child.kill();
                let _ = child.wait();
            }
        })
        .map_err(|_| Fault::Cleanup)?;
    Ok(sender)
}

fn hand_off(child: Box<dyn FixtureChild>, reaper: &Sender<Box<dyn FixtureChild>>) {
    // The prestarted receiver can only exit after the sole Child is sent or
    // after the sender is dropped. Sending on this unbounded channel cannot wait.
    let sent = reaper.send(child);
    debug_assert!(sent.is_ok(), "fixture reaper disconnected before handoff");
}

fn reap_before(child: &mut dyn FixtureChild, deadline: Instant) -> Result<ExitStatus, Fault> {
    loop {
        poll_timeout(Instant::now(), deadline)?;
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(1)),
            ),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(Fault::Io),
        }
    }
}

fn terminate(
    mut child: Box<dyn FixtureChild>,
    reaper: &Sender<Box<dyn FixtureChild>>,
) -> Result<(), Fault> {
    let deadline = Instant::now() + CLEANUP_LIMIT;
    let killed = child.kill().is_ok();
    if reap_before(child.as_mut(), deadline).is_err() {
        hand_off(child, reaper);
        return Err(Fault::Cleanup);
    }
    if killed {
        Ok(())
    } else {
        Err(Fault::Cleanup)
    }
}

mod live_reader;
mod revocation;
mod tests;
