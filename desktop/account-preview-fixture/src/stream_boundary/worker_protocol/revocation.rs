//! Fixed one-shot fixture revocation operator client. Not a production
//! management transport: it launches the committed test-only process with
//! fixed arguments and accepts exactly one correlated committed frame.

use super::{
    hand_off, isolation_guard, nonblocking, poll_timeout, reap_before, retry_io, start_reaper,
    terminate, Account, Fault, FixtureChild, EXCHANGE_LIMIT, FRAME_LIMIT, PYTHON, WORK_DIR,
};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::Instant;

pub(super) const REVOKER: &str = "/fixture/worker/revoke_worker.py";
pub(super) const UNCONFIRMED: &str = "fixture revocation unconfirmed";

/// Exact one-LF request. Only the trusted canonical account ID is embedded;
/// there is no credential, path, secret, or extra operation control.
pub(super) fn request_wire(account_id: &str) -> Result<Vec<u8>, Fault> {
    if !canonical_account_id(account_id) {
        return Err(Fault::Phase);
    }
    Ok(format!("{{\"v\":1,\"op\":\"revoke\",\"account_id\":\"{account_id}\"}}\n").into_bytes())
}

/// Exact correlated acknowledgement expected from the operator on success.
pub(super) fn acknowledgement_wire(account_id: &str) -> Result<Vec<u8>, Fault> {
    if !canonical_account_id(account_id) {
        return Err(Fault::Phase);
    }
    Ok(format!(
        "{{\"v\":1,\"type\":\"revocation\",\"code\":\"committed\",\"account_id\":\"{account_id}\"}}\n"
    )
    .into_bytes())
}

/// Exact canonical lowercase UUID shape, matching the frozen operator helper.
fn canonical_account_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)
            }
        })
}

/// The only caller-visible outcome. Every transport, correlation, stderr or
/// exit failure stays unconfirmed: no local success and no automatic retry.
pub(crate) fn revoke_account(account: &Account<'_>) -> Result<(), &'static str> {
    let request = request_wire(account.account_id).map_err(|_| UNCONFIRMED)?;
    let expected = acknowledgement_wire(account.account_id).map_err(|_| UNCONFIRMED)?;
    let mut revoker = Revoker::start().map_err(|_| UNCONFIRMED)?;
    revoker
        .exchange(&request, &expected)
        .map_err(|_| UNCONFIRMED)
}

/// One bounded one-shot process. The caller has already validated the fixed
/// paths and trusted account; this type only performs the exchange.
pub(super) struct Revoker {
    child: Option<Box<dyn FixtureChild>>,
    reaper: Sender<Box<dyn FixtureChild>>,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    deadline: Instant,
}

impl Revoker {
    pub(super) fn start() -> Result<Self, Fault> {
        isolation_guard()?;
        let reaper = start_reaper()?;
        let deadline = Instant::now() + EXCHANGE_LIMIT;
        let mut child = Command::new(PYTHON)
            .args(["-I", "-B", REVOKER])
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
        let mut revoker = Self {
            child: Some(Box::new(child)),
            reaper,
            stdin: Some(stdin),
            stdout,
            stderr,
            deadline,
        };
        if let Err(fault) = fds.into_iter().try_for_each(nonblocking) {
            revoker.abort()?;
            return Err(fault);
        }
        Ok(revoker)
    }

    /// Write the exact request, close stdio input, require exact stdout bytes
    /// followed by EOF, empty stderr through EOF, and a clean exit. The single
    /// deadline is fixed at start and shared by every bounded poll and reap.
    pub(super) fn exchange(&mut self, request: &[u8], expected: &[u8]) -> Result<(), Fault> {
        self.write_request(request)?;
        // EOF is part of the operator protocol: it reads one frame then one
        // byte, so the pipe must close before any acknowledgement is legal.
        self.stdin.take();
        self.read_through_eof(expected)?;
        let child = self.child.as_deref_mut().ok_or(Fault::Io)?;
        let status = reap_before(child, self.deadline)?;
        // Already reaped: Drop must not hand this child off again.
        self.child.take();
        if status.success() {
            // The child may have completed between the last reap poll and the
            // deadline. Re-check the same monotonic deadline before accepting
            // exit 0; an already-reaped child is not handed off on failure.
            poll_timeout(Instant::now(), self.deadline)?;
            Ok(())
        } else {
            Err(Fault::Worker)
        }
    }

    fn write_request(&mut self, request: &[u8]) -> Result<(), Fault> {
        let mut pending = request;
        while !pending.is_empty() {
            let fd = self.stdin.as_ref().ok_or(Fault::Io)?.as_raw_fd();
            self.wait_writable(fd)?;
            match self.stdin.as_mut().ok_or(Fault::Io)?.write(pending) {
                Ok(0) => return Err(Fault::Io),
                Ok(written) => pending = &pending[written..],
                Err(error) if retry_io(&error) => {}
                Err(_) => return Err(Fault::Io),
            }
        }
        Ok(())
    }

    fn wait_writable(&mut self, fd: RawFd) -> Result<(), Fault> {
        let mut stderr_open = true;
        loop {
            let mut pipes = [
                libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if stderr_open {
                        self.stderr.as_raw_fd()
                    } else {
                        -1
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let timeout = poll_timeout(Instant::now(), self.deadline)?;
            // SAFETY: `pipes` is a writable two-element array; its descriptors
            // belong to live owned handles and poll ignores negative ones.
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
            let [input, error] = pipes.map(|pipe| pipe.revents);
            if error & libc::POLLIN != 0 {
                return Err(Fault::Stderr);
            }
            if error & (libc::POLLERR | libc::POLLNVAL) != 0
                || input & (libc::POLLERR | libc::POLLNVAL) != 0
            {
                return Err(Fault::Io);
            }
            if error & libc::POLLHUP != 0 {
                stderr_open = false;
            }
            if input & libc::POLLHUP != 0 {
                return Err(Fault::Eof);
            }
            if input & libc::POLLOUT != 0 {
                return Ok(());
            }
        }
    }

    fn read_through_eof(&mut self, expected: &[u8]) -> Result<(), Fault> {
        let mut buffered = Vec::with_capacity(expected.len());
        let mut stdout_open = true;
        let mut stderr_open = true;
        while stdout_open || stderr_open {
            let mut pipes = [
                libc::pollfd {
                    fd: if stdout_open {
                        self.stdout.as_raw_fd()
                    } else {
                        -1
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if stderr_open {
                        self.stderr.as_raw_fd()
                    } else {
                        -1
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let timeout = poll_timeout(Instant::now(), self.deadline)?;
            // SAFETY: `pipes` is a writable two-element array; its descriptors
            // belong to live owned handles and poll ignores negative ones.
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
            let [output, error] = pipes.map(|pipe| pipe.revents);
            if error & (libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(Fault::Io);
            }
            // A single diagnostic byte is a failure; its content is never read,
            // retained or disclosed. Data takes precedence over a same-poll HUP.
            if error & libc::POLLIN != 0 {
                return Err(Fault::Stderr);
            }
            if error & libc::POLLHUP != 0 {
                stderr_open = false;
            }
            if output & (libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(Fault::Io);
            }
            if output & libc::POLLIN != 0 {
                let capacity = FRAME_LIMIT.saturating_sub(buffered.len()).min(4096);
                if capacity == 0 {
                    return Err(Fault::Frame);
                }
                let mut chunk = [0; 4096];
                match self.stdout.read(&mut chunk[..capacity]) {
                    Ok(0) => stdout_open = false,
                    Ok(read) => {
                        buffered.extend_from_slice(&chunk[..read]);
                        // Reject any byte after the exact expected frame, even
                        // if it arrives after the frame was already matched.
                        if buffered.len() > expected.len() {
                            return Err(Fault::Frame);
                        }
                    }
                    Err(io_error) if retry_io(&io_error) => {}
                    Err(_) => return Err(Fault::Io),
                }
            } else if output & libc::POLLHUP != 0 {
                stdout_open = false;
            }
        }
        if buffered == expected {
            Ok(())
        } else {
            Err(Fault::Frame)
        }
    }

    fn abort(&mut self) -> Result<(), Fault> {
        self.stdin.take();
        if let Some(child) = self.child.take() {
            terminate(child, &self.reaper)?;
        }
        Ok(())
    }
}

impl Drop for Revoker {
    fn drop(&mut self) {
        // Drop has no diagnostic channel: close input and hand off a child
        // that was not reaped, matching the worker's existing cleanup path.
        self.stdin.take();
        if let Some(child) = self.child.take() {
            hand_off(child, &self.reaper);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::mpsc;
    use std::time::Duration;

    const ID: &str = "550e8400-e29b-41d4-a716-446655440024";
    const OTHER: &str = "550e8400-e29b-41d4-a716-446655440025";

    struct FakeChild {
        status: Option<i32>,
        ready_after: Option<Instant>,
    }

    impl FixtureChild for FakeChild {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
            if let Some(ready_at) = self.ready_after.take() {
                std::thread::sleep(ready_at.saturating_duration_since(Instant::now()));
                return Ok(Some(std::process::ExitStatus::from_raw(0)));
            }
            let Some(code) = self.status else {
                return Ok(None);
            };
            Ok(Some(std::process::ExitStatus::from_raw(code << 8)))
        }

        fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
            panic!("blocking wait must not run on the caller")
        }
    }

    struct Mock {
        revoker: Revoker,
        pending: mpsc::Receiver<Box<dyn FixtureChild>>,
        input: io::PipeReader,
        stdout: io::PipeWriter,
        stderr: io::PipeWriter,
    }

    fn mock_parts(
        child: FakeChild,
        limit: Duration,
    ) -> (
        Revoker,
        mpsc::Receiver<Box<dyn FixtureChild>>,
        io::PipeReader,
        io::PipeWriter,
        io::PipeWriter,
    ) {
        let (stdout, stdout_writer) = io::pipe().expect("mock stdout pipe");
        let (stderr, stderr_writer) = io::pipe().expect("mock stderr pipe");
        let (input, input_writer) = io::pipe().expect("mock input pipe");
        let (reaper, pending) = mpsc::channel();
        let stdin = OwnedFd::from(input_writer).into();
        let revoker = Revoker {
            child: Some(Box::new(child)),
            reaper,
            stdin: Some(stdin),
            stdout: OwnedFd::from(stdout).into(),
            stderr: OwnedFd::from(stderr).into(),
            deadline: Instant::now() + limit,
        };
        for fd in [
            revoker.stdin.as_ref().expect("mock stdin").as_raw_fd(),
            revoker.stdout.as_raw_fd(),
            revoker.stderr.as_raw_fd(),
        ] {
            nonblocking(fd).expect("nonblocking mock pipe");
        }
        (revoker, pending, input, stdout_writer, stderr_writer)
    }

    fn mock(status: Option<i32>, limit: Duration) -> Mock {
        let (revoker, pending, input, stdout, stderr) = mock_parts(
            FakeChild {
                status,
                ready_after: None,
            },
            limit,
        );
        Mock {
            revoker,
            pending,
            input,
            stdout,
            stderr,
        }
    }

    fn wait_until_consumed(writer: &io::PipeWriter) {
        let fd = writer.as_raw_fd();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let mut available: libc::c_int = 0;
            // SAFETY: fd is a live pipe descriptor and FIONREAD writes one int.
            let status = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) };
            assert_eq!(status, 0, "FIONREAD failed");
            if available == 0 {
                return;
            }
            assert!(Instant::now() < deadline, "ack was not consumed");
            std::thread::yield_now();
        }
    }

    fn wires() -> (Vec<u8>, Vec<u8>) {
        (
            request_wire(ID).expect("request"),
            acknowledgement_wire(ID).expect("acknowledgement"),
        )
    }

    #[test]
    fn accepts_exact_ack_after_eof_and_clean_exit() {
        let (request, expected) = wires();
        let mut mock = mock(Some(0), Duration::from_secs(1));
        mock.stdout.write_all(&expected).expect("queue ack");
        drop(mock.stdout);
        drop(mock.stderr);
        mock.revoker
            .exchange(&request, &expected)
            .expect("exact committed acknowledgement");
        let mut received = Vec::new();
        let mut chunk = [0; 128];
        loop {
            match mock.input.read(&mut chunk).expect("read request bytes") {
                0 => break,
                read => received.extend_from_slice(&chunk[..read]),
            }
        }
        assert_eq!(received, request, "request bytes or EOF changed");
        assert!(mock.revoker.child.is_none(), "reaped child was handed off");
        assert!(mock.pending.try_recv().is_err(), "reaped child handed off");
    }

    #[test]
    fn rejects_coalesced_suffix_after_the_exact_ack() {
        let (request, expected) = wires();
        let mut mock = mock(Some(0), Duration::from_secs(1));
        mock.stdout
            .write_all(&[expected.as_slice(), b"{"].concat())
            .expect("queue ack and suffix");
        drop(mock.stdout);
        drop(mock.stderr);
        assert!(matches!(
            mock.revoker.exchange(&request, &expected),
            Err(Fault::Frame)
        ));
    }

    #[test]
    fn rejects_suffix_after_the_ack_is_consumed() {
        let (request, expected) = wires();
        let (mut revoker, pending, _input, mut stdout, stderr) = mock_parts(
            FakeChild {
                status: Some(0),
                ready_after: None,
            },
            Duration::from_secs(1),
        );
        stdout.write_all(&expected).expect("queue ack");
        let sender = std::thread::spawn(move || {
            wait_until_consumed(&stdout);
            stdout.write_all(b"{").expect("queue late suffix");
            drop(stdout);
            drop(stderr);
        });
        assert!(matches!(
            revoker.exchange(&request, &expected),
            Err(Fault::Frame)
        ));
        assert!(sender.join().is_ok(), "late suffix sender panicked");
        drop(revoker);
        assert!(pending.try_recv().is_ok(), "unreaped child lost");
        assert!(pending.try_recv().is_err(), "child handed off twice");
    }

    #[test]
    fn rejects_stderr_after_the_ack_is_consumed() {
        let (request, expected) = wires();
        let (mut revoker, pending, _input, mut stdout, mut stderr) = mock_parts(
            FakeChild {
                status: Some(0),
                ready_after: None,
            },
            Duration::from_secs(1),
        );
        stdout.write_all(&expected).expect("queue ack");
        let sender = std::thread::spawn(move || {
            wait_until_consumed(&stdout);
            stderr.write_all(b"x").expect("queue late diagnostic");
            drop(stderr);
            drop(stdout);
        });
        assert!(matches!(
            revoker.exchange(&request, &expected),
            Err(Fault::Stderr)
        ));
        assert!(sender.join().is_ok(), "late stderr sender panicked");
        drop(revoker);
        assert!(pending.try_recv().is_ok(), "unreaped child lost");
        assert!(pending.try_recv().is_err(), "child handed off twice");
    }

    #[test]
    fn rejects_truncated_or_wrong_target_acknowledgements() {
        let (request, expected) = wires();
        for output in [
            expected[..expected.len() - 1].to_vec(),
            acknowledgement_wire(OTHER).expect("other acknowledgement"),
        ] {
            let mut mock = mock(Some(0), Duration::from_secs(1));
            mock.stdout.write_all(&output).expect("queue bad ack");
            drop(mock.stdout);
            drop(mock.stderr);
            assert!(matches!(
                mock.revoker.exchange(&request, &expected),
                Err(Fault::Frame)
            ));
        }
    }

    #[test]
    fn requires_stdout_eof_after_the_exact_ack() {
        let (request, expected) = wires();
        let mut mock = mock(Some(0), Duration::from_millis(20));
        mock.stdout.write_all(&expected).expect("queue ack");
        drop(mock.stderr);
        assert!(matches!(
            mock.revoker.exchange(&request, &expected),
            Err(Fault::Deadline)
        ));
    }

    #[test]
    fn requires_stderr_eof_after_the_exact_ack() {
        let (request, expected) = wires();
        let (mut revoker, pending, _input, mut stdout, stderr) = mock_parts(
            FakeChild {
                status: Some(0),
                ready_after: None,
            },
            Duration::from_millis(100),
        );
        stdout.write_all(&expected).expect("queue ack");
        drop(stdout);
        assert!(matches!(
            revoker.exchange(&request, &expected),
            Err(Fault::Deadline)
        ));
        drop(revoker);
        assert!(pending.try_recv().is_ok(), "unreaped child lost");
        assert!(pending.try_recv().is_err(), "child handed off twice");
        drop(stderr);
    }

    #[test]
    fn deadline_when_child_stays_live_after_clean_eof() {
        let (request, expected) = wires();
        let (mut revoker, pending, _input, mut stdout, stderr) = mock_parts(
            FakeChild {
                status: None,
                ready_after: None,
            },
            Duration::from_millis(100),
        );
        stdout.write_all(&expected).expect("queue ack");
        drop(stdout);
        drop(stderr);
        assert!(matches!(
            revoker.exchange(&request, &expected),
            Err(Fault::Deadline)
        ));
        drop(revoker);
        assert!(pending.try_recv().is_ok(), "unreaped child lost");
        assert!(pending.try_recv().is_err(), "child handed off twice");
    }

    #[test]
    fn exit_observed_only_after_the_deadline_is_not_accepted() {
        let (request, expected) = wires();
        let child = FakeChild {
            status: Some(0),
            ready_after: Some(Instant::now() + Duration::from_secs(1)),
        };
        let (mut revoker, pending, _input, mut stdout, stderr) =
            mock_parts(child, Duration::from_millis(500));
        stdout.write_all(&expected).expect("queue ack");
        drop(stdout);
        drop(stderr);
        assert!(matches!(
            revoker.exchange(&request, &expected),
            Err(Fault::Deadline)
        ));
        drop(revoker);
        assert!(
            pending.try_recv().is_err(),
            "already-reaped child was handed off"
        );
    }

    #[test]
    fn rejects_stderr_bytes_and_nonzero_exit() {
        let (request, expected) = wires();
        let mut diagnostic = mock(Some(0), Duration::from_secs(1));
        diagnostic.stdout.write_all(&expected).expect("queue ack");
        diagnostic.stderr.write_all(b"x").expect("queue diagnostic");
        drop(diagnostic.stdout);
        drop(diagnostic.stderr);
        assert!(matches!(
            diagnostic.revoker.exchange(&request, &expected),
            Err(Fault::Stderr)
        ));

        let mut failed = mock(Some(1), Duration::from_secs(1));
        failed.stdout.write_all(&expected).expect("queue ack");
        drop(failed.stdout);
        drop(failed.stderr);
        assert!(matches!(
            failed.revoker.exchange(&request, &expected),
            Err(Fault::Worker)
        ));
    }

    #[test]
    fn deadline_without_any_output_is_unconfirmed() {
        let (request, expected) = wires();
        let mut mock = mock(Some(0), Duration::from_millis(20));
        assert!(matches!(
            mock.revoker.exchange(&request, &expected),
            Err(Fault::Deadline)
        ));
    }
}
