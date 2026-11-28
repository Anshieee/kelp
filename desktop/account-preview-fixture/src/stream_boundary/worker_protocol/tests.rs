use super::*;
use crate::stream_boundary::{Event, CANARY};

#[test]
fn finalized_replay_requires_rejection_of_the_ungranted_account() {
    use ring::rand::{SecureRandom, SystemRandom};

    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let scratch = {
        let random = SystemRandom::new();
        let parent = env::temp_dir();
        (0..8)
            .find_map(|_| {
                let mut bytes = [0; 16];
                random.fill(&mut bytes).expect("replay scratch randomness");
                let path = parent.join(format!(
                    "kelp-preview-replay-{:032x}",
                    u128::from_be_bytes(bytes)
                ));
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => Some(Scratch(path)),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(_) => panic!("create private replay scratch directory"),
                }
            })
            .expect("replay scratch directory name retries exhausted")
    };
    let granted = "account-granted";
    let scope = replay_journal::Scope::new(granted, PREVIEW_LAUNCH, PREVIEW_REQUEST).unwrap();
    let mut stream = StreamBoundary::default();
    stream.push_delta(PREVIEW_PARTIAL);
    stream.push_delta(CANARY);
    stream.finish(Terminal::Success);
    replay_journal::store(&scratch.0, scope, &stream).expect("store finalized synthetic snapshot");

    assert_eq!(
        verify_finalized_preview_replay(&scratch.0, granted, "account-ungranted"),
        Ok(())
    );
    // If the ungranted probe is omitted, these two invocations both succeed.
    // Aliasing the stored account makes that probe return records, not a rejection.
    assert_eq!(
        verify_finalized_preview_replay(&scratch.0, granted, granted),
        Err("expected replay rejection for ungranted account")
    );

    // Recreate a valid snapshot with the same scope and suffix but a
    // different first event. Suffix replay alone would miss the change.
    fs::remove_file(scratch.0.join("replay.snapshot")).expect("remove synthetic snapshot");
    let mut changed = StreamBoundary::default();
    changed.push_delta("A different fictional first event.");
    changed.push_delta(CANARY);
    changed.finish(Terminal::Success);
    replay_journal::store(&scratch.0, scope, &changed).expect("store replacement test snapshot");
    assert_eq!(
        verify_finalized_preview_replay(&scratch.0, granted, "account-ungranted"),
        Err("unexpected finalized preview replay")
    );
}

#[test]
fn validates_exact_v1_response_shapes_without_losing_duplicates() {
    for good in [
        &b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\n"[..],
        b"{\"v\":1,\"type\":\"delta\",\"text\":\"caf\xc3\xa9\"}\n",
        b"{\"v\":1,\"type\":\"result\",\"code\":\"settled\",\"fake_sends\":1,\"usage_units\":3}\n",
        b"{\"v\":1,\"type\":\"result\",\"code\":\"duplicate\",\"fake_sends\":1}\n",
        b"{\"v\":1,\"type\":\"error\",\"code\":\"invalid_phase\",\"fake_sends\":1}\n",
    ] {
        assert!(parse_frame(good).is_ok(), "valid v1 response rejected");
    }
    for bad in [
        &b"{\"v\":1,\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\n"[..],
        b"{\"v\":1,\"type\":\"ready\",\"type\":\"ready\",\"fake_sends\":0}\n",
        b"{\"v\":1,\"type\":\"delta\",\"te\\u0078t\":\"a\",\"text\":\"b\"}\n",
        b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0,\"extra\":0}\n",
        b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":\"0\"}\n",
        b"{\"v\":true,\"type\":\"ready\",\"fake_sends\":0}\n",
        b"{\"v\":1.0,\"type\":\"ready\",\"fake_sends\":0}\n",
        b"{\"v\":2,\"type\":\"ready\",\"fake_sends\":0}\n",
        b"{\"type\":\"ready\",\"fake_sends\":0}\n",
        b"{\"v\":1,\"type\":\"ready\"}\n",
        b"{\"v\":1,\"type\":\"result\",\"code\":\"settled\",\"fake_sends\":1}\n",
        b"{\"v\":1,\"type\":\"result\",\"code\":\"duplicate\",\"fake_sends\":1,\"usage_units\":null}\n",
        b"{\"v\":1,\"type\":\"result\",\"code\":\"duplicate\",\"fake_sends\":1,\"usage_units\":3}\n",
        b"{\"v\":1,\"type\":\"result\",\"code\":\"not_a_wire_status\",\"fake_sends\":1}\n",
        b"{\"v\":1,\"type\":\"result\",\"code\":{\"settled\":null},\"fake_sends\":1,\"usage_units\":3}\n",
        b"{\"v\":1,\"type\":\"error\",\"code\":\"settled\",\"fake_sends\":1}\n",
        b"[1,\"ready\",0]\n",
    ] {
        assert!(matches!(parse_frame(bad), Err(Fault::Frame)));
    }
}

#[test]
fn rejects_partial_crlf_non_utf8_coalesced_and_oversize_wire_frames() {
    for bad in [
        &b""[..],
        b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}",
        b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\r\n",
        b"{\"v\":1,\"type\":\"delta\",\"text\":\"\xff\"}\n",
        b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\n\n",
        b"{\"v\":1,\n\"type\":\"ready\",\"fake_sends\":0}\n",
    ] {
        assert!(matches!(parse_frame(bad), Err(Fault::Frame)));
    }
    let mut wire = b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}".to_vec();
    wire.resize(FRAME_LIMIT - 1, b' ');
    wire.push(b'\n');
    assert!(parse_frame(&wire).is_ok());
    wire.insert(wire.len() - 1, b' ');
    assert!(matches!(parse_frame(&wire), Err(Fault::Frame)));
}

#[test]
fn stdout_eof_is_distinct_from_a_truncated_frame() {
    let mut buffered = Vec::new();
    assert!(matches!(
        read_stdout(&mut &b""[..], &mut buffered),
        Err(Fault::Eof)
    ));
    let fragment = &b"{\"v\":1,\"type\":\"delta\""[..];
    read_stdout(&mut &fragment[..], &mut buffered).expect("buffer stdout fragment");
    assert!(buffered == fragment);
    assert!(matches!(
        read_stdout(&mut &b""[..], &mut buffered),
        Err(Fault::Frame)
    ));
    buffered.resize(FRAME_LIMIT, b' ');
    assert!(matches!(
        read_stdout(&mut &b"\n"[..], &mut buffered),
        Err(Fault::Frame)
    ));
}

#[test]
fn serializes_only_the_v1_infer_fields_and_caps_the_wire() {
    let infer = |text| CommandFrame::Infer {
        v: 1,
        credential: "invented",
        payload: Payload {
            request_id: "550e8400-e29b-41d4-a716-446655440010",
            model: "kelp-preview-text-1",
            text,
        },
    };
    let wire = encode_command(infer("fictional\ninput")).expect("bounded command");
    assert!(wire == b"{\"op\":\"infer\",\"v\":1,\"credential\":\"invented\",\"payload\":{\"request_id\":\"550e8400-e29b-41d4-a716-446655440010\",\"model\":\"kelp-preview-text-1\",\"text\":\"fictional\\ninput\"}}\n",
        "unexpected infer serialization");
    assert!(matches!(
        encode_command(infer(&"a".repeat(FRAME_LIMIT))),
        Err(Fault::Frame)
    ));
}

#[test]
fn rejects_control_commands_outside_the_barrier() {
    let mut protocol = Protocol::default();
    assert!(matches!(protocol.infer(), Err(Fault::Phase)));
    protocol.setup().expect("start setup");
    assert!(matches!(protocol.setup(), Err(Fault::Phase)));
    assert!(matches!(protocol.control(false), Err(Fault::Phase)));
    accept(
        &mut protocol,
        b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\n",
    )
    .expect("first ready");
    assert!(matches!(protocol.setup(), Err(Fault::Phase)));
    assert!(matches!(protocol.control(true), Err(Fault::Phase)));
    protocol.infer().expect("infer");
    assert!(matches!(protocol.control(false), Err(Fault::Phase)));
    accept(
        &mut protocol,
        b"{\"v\":1,\"type\":\"delta\",\"text\":\"Hello, \"}\n",
    )
    .expect("first delta");
    assert!(matches!(protocol.infer(), Err(Fault::Phase)));
    protocol.control(false).expect("continue at barrier");
    assert!(matches!(protocol.control(true), Err(Fault::Phase)));
}

#[test]
fn invalid_phase_counts_late_frames_and_eof_do_not_create_success() {
    let mut protocol = awaiting_response();
    assert!(matches!(
        accept(
            &mut protocol,
            b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\n"
        ),
        Err(Fault::Phase)
    ));
    assert!(matches!(accept(&mut protocol, SETTLED), Err(Fault::Phase)));
    assert!(matches!(
        accept(
            &mut protocol,
            b"{\"v\":1,\"type\":\"result\",\"code\":\"duplicate\",\"fake_sends\":1}\n"
        ),
        Err(Fault::Phase)
    ));
    protocol.fail();
    assert!(matches!(
        protocol.stream.live.as_slice(),
        [Event::Terminal(Terminal::Failed)]
    ));

    let mut protocol = awaiting_response();
    accept(&mut protocol, FIRST).expect("first delta");
    assert!(matches!(accept(&mut protocol, FIRST), Err(Fault::Phase)));
    assert!(matches!(accept(&mut protocol, SETTLED), Err(Fault::Phase)));
    protocol.control(false).expect("continue");
    assert!(matches!(accept(&mut protocol, SETTLED), Err(Fault::Phase)));
    assert!(matches!(
        accept(
            &mut protocol,
            b"{\"v\":1,\"type\":\"delta\",\"text\":\"KEL\"}\n"
        ),
        Ok(Observation::Delta)
    ));
    protocol.fail(); // Worker maps EOF and other transport failures here.
    assert!(matches!(accept(&mut protocol, SETTLED), Err(Fault::Phase)));
    assert_sinks(&protocol.stream, "Hello, ", Some(Terminal::Failed));

    let mut protocol = awaiting_response();
    accept(&mut protocol, FIRST).expect("first delta");
    protocol.control(true).expect("cancel");
    assert!(matches!(accept(&mut protocol, SETTLED), Err(Fault::Phase)));
    assert!(matches!(accept(&mut protocol, FIRST), Err(Fault::Phase)));
    assert!(matches!(
        accept(&mut protocol, CANCELLED),
        Ok(Observation::Result(Status::Cancelled, 1))
    ));
    assert!(matches!(accept(&mut protocol, FIRST), Err(Fault::Phase)));
    assert_sinks(&protocol.stream, "Hello, ", Some(Terminal::Cancelled));

    let mut protocol = awaiting_response();
    accept(&mut protocol, FIRST).expect("first delta");
    protocol.control(false).expect("continue");
    accept(
        &mut protocol,
        b"{\"v\":1,\"type\":\"delta\",\"text\":\"there\"}\n",
    )
    .expect("second delta");
    assert!(matches!(accept(&mut protocol, SETTLED), Err(Fault::Phase)));
    accept(
        &mut protocol,
        b"{\"v\":1,\"type\":\"delta\",\"text\":\"!\"}\n",
    )
    .expect("third delta");
    assert!(matches!(accept(&mut protocol, FIRST), Err(Fault::Phase)));
    assert!(matches!(
        accept(&mut protocol, b"{\"v\":1,\"type\":\"result\",\"code\":\"settled\",\"fake_sends\":1,\"usage_units\":2}\n"),
        Err(Fault::Phase)
    ));
    assert!(matches!(
        accept(&mut protocol, SETTLED),
        Ok(Observation::Result(Status::Settled, 1))
    ));
    assert!(matches!(accept(&mut protocol, SETTLED), Err(Fault::Phase)));
    assert!(matches!(accept(&mut protocol, FIRST), Err(Fault::Phase)));
    protocol.fail();
    assert_sinks(&protocol.stream, "Hello, there!", Some(Terminal::Success));
}

#[test]
fn expired_deadline_is_not_refreshed_and_positive_submillisecond_time_rounds_up() {
    let now = Instant::now();
    assert!(matches!(poll_timeout(now, now), Err(Fault::Deadline)));
    assert!(matches!(
        poll_timeout(now, now + Duration::from_micros(1)),
        Ok(1)
    ));
    assert!(matches!(
        poll_timeout(now, now + Duration::from_micros(1001)),
        Ok(2)
    ));
    assert!(matches!(
        poll_timeout(now + Duration::from_micros(1001), now),
        Err(Fault::Deadline)
    ));
}

const FIRST: &[u8] = b"{\"v\":1,\"type\":\"delta\",\"text\":\"Hello, \"}\n";
const READY: &[u8] = b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\n";
const CONTINUED: &[u8] =
    b"{\"v\":1,\"type\":\"delta\",\"text\":\"there\"}\n{\"v\":1,\"type\":\"delta\",\"text\":\"!\"}\n";
const SETTLED: &[u8] =
    b"{\"v\":1,\"type\":\"result\",\"code\":\"settled\",\"fake_sends\":1,\"usage_units\":3}\n";
const CANCELLED: &[u8] = b"{\"v\":1,\"type\":\"result\",\"code\":\"cancelled\",\"fake_sends\":1}\n";

fn worker_pipes(protocol: Protocol) -> (Worker, io::PipeWriter, io::PipeWriter) {
    let (stdout, stdout_writer) = io::pipe().expect("mock stdout pipe");
    let (stderr, stderr_writer) = io::pipe().expect("mock stderr pipe");
    let worker = Worker {
        child: None,
        reaper: std::sync::mpsc::channel().0,
        stdin: None,
        stdout: std::os::fd::OwnedFd::from(stdout).into(),
        stderr: std::os::fd::OwnedFd::from(stderr).into(),
        stderr_open: true,
        buffered: Vec::new(),
        deadline: Instant::now() + EXCHANGE_LIMIT,
        protocol,
    };
    nonblocking(worker.stdout.as_raw_fd()).expect("nonblocking mock stdout");
    nonblocking(worker.stderr.as_raw_fd()).expect("nonblocking mock stderr");
    (worker, stdout_writer, stderr_writer)
}

fn continued_worker(suffix: &[u8]) -> (Worker, io::PipeWriter, io::PipeWriter) {
    let mut protocol = awaiting_response();
    accept(&mut protocol, FIRST).expect("first delta");
    protocol.control(false).expect("continue");
    let (mut worker, mut stdout, stderr) = worker_pipes(protocol);
    stdout
        .write_all(&[CONTINUED, SETTLED, suffix].concat())
        .expect("queue coalesced worker output");
    assert!(matches!(worker.next(), Ok(Observation::Delta)));
    assert!(matches!(worker.next(), Ok(Observation::Delta)));
    assert!(worker.buffered.starts_with(SETTLED));
    (worker, stdout, stderr)
}

#[test]
fn bound_cancellation_rejects_wrong_terminal_extra_send_and_extra_text() {
    const SECOND_CANCELLED: &[u8] =
        b"{\"v\":1,\"type\":\"result\",\"code\":\"cancelled\",\"fake_sends\":2}\n";
    const FAILURE: Result<(), &str> = Err("expected cancelled with two sends");
    for (case, wire, expected) in [
        ("cancelled", SECOND_CANCELLED.to_vec(), Ok(())),
        (
            "wrong terminal",
            b"{\"v\":1,\"type\":\"result\",\"code\":\"uncertain\",\"fake_sends\":2}\n".to_vec(),
            FAILURE,
        ),
        (
            "extra send",
            b"{\"v\":1,\"type\":\"result\",\"code\":\"cancelled\",\"fake_sends\":3}\n".to_vec(),
            FAILURE,
        ),
        (
            "delta before terminal",
            [FIRST, SECOND_CANCELLED].concat(),
            FAILURE,
        ),
        (
            "delta after terminal",
            [SECOND_CANCELLED, FIRST].concat(),
            FAILURE,
        ),
    ] {
        let (mut worker, mut stdout, _stderr) = continued_worker(b"");
        assert!(matches!(
            worker.next(),
            Ok(Observation::Result(Status::Settled, 1))
        ));
        worker.protocol.infer().expect("fresh infer");
        stdout.write_all(FIRST).expect("queue ordinary partial");
        assert!(matches!(worker.next(), Ok(Observation::Delta)));
        worker.protocol.control(true).expect("cancel at barrier");
        stdout
            .write_all(&wire)
            .expect("queue cancellation response");
        assert_eq!(expect_cancelled(&mut worker), expected, "{case}");
    }
}

#[test]
fn queued_stderr_rejects_already_buffered_result() {
    let (mut worker, _stdout, mut stderr) = continued_worker(b"");
    stderr.write_all(b"invented").expect("queue stderr");
    drop(stderr); // Pending bytes still count when poll also observes HUP.
    assert!(matches!(worker.next(), Err(Fault::Stderr)));
    assert!(worker.protocol.phase == Phase::Closed);
    assert_sinks(
        &worker.protocol.stream,
        "Hello, there!",
        Some(Terminal::Failed),
    );
}

#[test]
fn buffered_suffix_rejects_ready_before_entering_idle() {
    for suffix in [FIRST, b"{"] {
        let mut protocol = Protocol::default();
        protocol.setup().expect("setup");
        let (mut worker, mut stdout, _stderr) = worker_pipes(protocol);
        stdout
            .write_all(&[READY, suffix].concat())
            .expect("queue ready and suffix");
        assert!(
            matches!(worker.next(), Err(Fault::Phase)),
            "accepted ready with suffix"
        );
        assert!(worker.protocol.phase == Phase::Closed);
    }
}

#[test]
fn buffered_suffix_rejects_result_before_publication() {
    for suffix in [FIRST, b"{"] {
        let (mut worker, _stdout, _stderr) = continued_worker(suffix);
        assert!(
            matches!(worker.next(), Err(Fault::Phase)),
            "accepted result with suffix"
        );
        assert!(worker.protocol.phase == Phase::Closed);
        assert_sinks(
            &worker.protocol.stream,
            "Hello, there!",
            Some(Terminal::Failed),
        );
    }
}

#[test]
fn stdout_suffix_queued_after_buffering_ready_prevents_idle() {
    let mut protocol = Protocol::default();
    protocol.setup().expect("setup");
    let (mut worker, mut stdout, _stderr) = worker_pipes(protocol);
    stdout.write_all(READY).expect("queue ready");
    read_stdout(&mut worker.stdout, &mut worker.buffered).expect("buffer ready");
    assert!(worker.buffered == READY);
    stdout.write_all(b"{").expect("queue late stdout suffix");
    assert!(matches!(worker.next(), Err(Fault::Phase)));
    assert!(worker.protocol.phase == Phase::Closed);
}

#[test]
fn stdout_suffix_queued_after_buffering_result_prevents_publication() {
    let (mut worker, mut stdout, _stderr) = continued_worker(b"");
    assert!(worker.buffered == SETTLED);
    stdout.write_all(b"{").expect("queue late stdout suffix");
    drop(stdout); // Queued bytes take precedence over HUP.
    assert!(matches!(worker.next(), Err(Fault::Phase)));
    assert!(worker.protocol.phase == Phase::Closed);
    assert_sinks(
        &worker.protocol.stream,
        "Hello, there!",
        Some(Terminal::Failed),
    );
}

#[test]
fn stdout_hangup_without_queued_bytes_does_not_reject_buffered_result() {
    let (mut worker, stdout, _stderr) = continued_worker(b"");
    assert!(worker.buffered == SETTLED);
    drop(stdout);
    assert!(matches!(
        worker.next(),
        Ok(Observation::Result(Status::Settled, 1))
    ));
    assert_sinks(
        &worker.protocol.stream,
        "Hello, there!",
        Some(Terminal::Success),
    );
}

#[test]
fn coalesced_deltas_before_result_are_valid_without_a_suffix() {
    let (mut worker, _stdout, _stderr) = continued_worker(b"");
    assert!(matches!(
        worker.next(),
        Ok(Observation::Result(Status::Settled, 1))
    ));
    assert!(worker.protocol.phase == Phase::Idle);
    assert_sinks(
        &worker.protocol.stream,
        "Hello, there!",
        Some(Terminal::Success),
    );
}

struct FakeChild {
    pending: bool,
    kill_fails: bool,
    input: Option<io::PipeReader>,
}

impl FixtureChild for FakeChild {
    fn kill(&mut self) -> io::Result<()> {
        if let Some(input) = self.input.as_mut() {
            assert!(
                matches!(input.read(&mut [0]), Ok(0)),
                "input must close before kill"
            );
        }
        if self.kill_fails {
            Err(io::Error::other("invented kill failure"))
        } else {
            Ok(())
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        Ok((!self.pending).then(|| std::os::unix::process::ExitStatusExt::from_raw(0)))
    }

    fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        panic!("blocking wait must not run on the caller")
    }
}

#[test]
fn cleanup_timeout_reports_failure_and_hands_off_unreaped_child() {
    let (mut worker, _stdout, _stderr) = worker_pipes(awaiting_response());
    let (reaper, pending) = std::sync::mpsc::channel();
    worker.reaper = reaper;
    worker.child = Some(Box::new(FakeChild {
        pending: true,
        kill_fails: false,
        input: None,
    }));
    worker.deadline = Instant::now();
    assert!(matches!(worker.next(), Err(Fault::Cleanup)));
    assert!(pending.try_recv().is_ok(), "unreaped child lost");
    assert!(worker.protocol.phase == Phase::Closed);
    assert_sinks(&worker.protocol.stream, "", Some(Terminal::Failed));
}

#[test]
fn cleanup_reports_kill_failure_even_when_child_exits() {
    let (mut worker, _stdout, _stderr) = worker_pipes(awaiting_response());
    let (reaper, pending) = std::sync::mpsc::channel();
    worker.reaper = reaper;
    worker.child = Some(Box::new(FakeChild {
        pending: false,
        kill_fails: true,
        input: None,
    }));
    worker.deadline = Instant::now();
    assert!(matches!(worker.next(), Err(Fault::Cleanup)));
    assert!(pending.try_recv().is_err(), "reaped child handed off");
}

#[test]
fn cleanup_closes_input_before_kill_and_preserves_original_fault_on_success() {
    let (mut worker, _stdout, _stderr) = worker_pipes(awaiting_response());
    let (input, writer) = io::pipe().expect("mock input pipe");
    nonblocking(input.as_raw_fd()).expect("nonblocking mock input");
    worker.stdin = Some(std::os::fd::OwnedFd::from(writer).into());
    worker.child = Some(Box::new(FakeChild {
        pending: false,
        kill_fails: false,
        input: Some(input),
    }));
    worker.deadline = Instant::now();
    assert!(matches!(worker.next(), Err(Fault::Deadline)));
}

#[test]
fn cleanup_on_drop_closes_input_and_hands_off_without_waiting() {
    let (mut worker, _stdout, _stderr) = worker_pipes(awaiting_response());
    let (mut input, writer) = io::pipe().expect("mock input pipe");
    nonblocking(input.as_raw_fd()).expect("nonblocking mock input");
    let (reaper, pending) = std::sync::mpsc::channel();
    worker.reaper = reaper;
    worker.stdin = Some(std::os::fd::OwnedFd::from(writer).into());
    worker.child = Some(Box::new(FakeChild {
        pending: true,
        kill_fails: false,
        input: None,
    }));
    drop(worker);
    assert!(matches!(input.read(&mut [0]), Ok(0)));
    assert!(pending.try_recv().is_ok(), "unreaped child lost on drop");
}

fn accept(protocol: &mut Protocol, frame: &[u8]) -> Result<Observation, Fault> {
    protocol.accept(parse_frame(frame)?)
}

fn awaiting_response() -> Protocol {
    let mut protocol = Protocol::default();
    protocol.setup().expect("setup");
    accept(
        &mut protocol,
        b"{\"v\":1,\"type\":\"ready\",\"fake_sends\":0}\n",
    )
    .expect("ready");
    protocol.infer().expect("infer");
    protocol
}

fn assert_sinks(stream: &StreamBoundary, expected: &str, terminal: Option<Terminal>) {
    assert!(stream.assistant_message == expected, "stored message");
    assert!(
        stream.live == stream.replay_from(0),
        "live and replay order"
    );
    let mut actual_terminal = None;
    let mut text = String::new();
    for event in stream.replay_from(0) {
        assert!(actual_terminal.is_none(), "event after terminal");
        match event {
            Event::Text(delta) => text.push_str(delta),
            Event::Terminal(outcome) => actual_terminal = Some(*outcome),
        }
    }
    assert!(text == expected, "live and replay text");
    assert!(!text.contains(CANARY), "unfiltered sink");
    assert!(actual_terminal == terminal, "wrong terminal");
}

#[test]
#[ignore = "requires the dedicated disposable Bubblewrap worker protocol harness"]
fn ignored_isolated_python_worker_round_trip() {
    const GRANTED: &str = "invented-worker-granted-credential";
    const DENIED: &str = "invented-worker-denied-credential";
    const PROMPT: &str = "An invented streaming fixture prompt.";
    const FIRST_ID: &str = "550e8400-e29b-41d4-a716-446655440010";
    const SECOND_ID: &str = "550e8400-e29b-41d4-a716-446655440011";
    let accounts = [
        Account {
            account_id: "550e8400-e29b-41d4-a716-446655440000",
            credential: GRANTED,
            expires_at: i64::MAX,
            granted: true,
        },
        Account {
            account_id: "550e8400-e29b-41d4-a716-446655440001",
            credential: DENIED,
            expires_at: i64::MAX,
            granted: false,
        },
    ];
    let mut worker = Worker::start().expect("isolated worker start");
    worker.setup(&accounts).expect("setup command");
    assert!(matches!(worker.next(), Ok(Observation::Ready)));

    worker
        .infer(DENIED, FIRST_ID, PROMPT)
        .expect("denied infer command");
    assert!(matches!(
        worker.next(),
        Ok(Observation::Result(Status::PreviewNotEnabled, 0))
    ));
    assert_sinks(&worker.protocol.stream, "", Some(Terminal::Failed));

    worker
        .infer(GRANTED, FIRST_ID, PROMPT)
        .expect("granted infer command");
    assert!(matches!(worker.next(), Ok(Observation::Delta)));
    assert_sinks(&worker.protocol.stream, "Hello, ", None);
    worker.control(false).expect("continue at barrier");
    assert!(matches!(worker.next(), Ok(Observation::Delta)));
    assert_sinks(&worker.protocol.stream, "Hello, ", None);
    assert!(matches!(worker.next(), Ok(Observation::Delta)));
    assert_sinks(&worker.protocol.stream, "Hello, [filtered]", None);
    assert!(matches!(
        worker.next(),
        Ok(Observation::Result(Status::Settled, 1))
    ));
    assert_sinks(
        &worker.protocol.stream,
        "Hello, [filtered]",
        Some(Terminal::Success),
    );

    worker
        .infer(GRANTED, FIRST_ID, PROMPT)
        .expect("duplicate infer command");
    assert!(matches!(
        worker.next(),
        Ok(Observation::Result(Status::Duplicate, 1))
    ));
    assert_sinks(&worker.protocol.stream, "", Some(Terminal::Failed));

    worker
        .infer(GRANTED, SECOND_ID, PROMPT)
        .expect("fresh infer command");
    assert!(matches!(worker.next(), Ok(Observation::Delta)));
    assert_sinks(&worker.protocol.stream, "Hello, ", None);
    worker.control(true).expect("cancel at barrier");
    assert!(matches!(
        worker.next(),
        Ok(Observation::Result(Status::Cancelled, 2))
    ));
    assert_sinks(
        &worker.protocol.stream,
        "Hello, ",
        Some(Terminal::Cancelled),
    );
    worker.shutdown().expect("clean worker EOF and exit");
}
