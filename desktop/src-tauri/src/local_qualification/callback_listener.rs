#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
//! One-shot, deadline-bounded loopback callback listener for the local
//! qualification slice.
//!
//! This module owns exactly one kernel TCP listener on `127.0.0.1:0` and one
//! [`qualification_attempt::Attempt`] for that listener's real ephemeral port.
//! [`CallbackListener::bind`] creates the socket, binds, listens and derives the
//! attempt; [`CallbackListener::authorization_url`] exposes the URL for a later
//! explicit browser launcher; and [`CallbackListener::wait`] blocks one
//! dedicated worker thread until it either validates one callback request or
//! hits a deadline/cancellation.
//!
//! # Deliberate limits
//!
//! * The socket is `AF_INET`,
//!   `SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK`, bound to the exact literal
//!   `127.0.0.1:0`. The accepted connection is created the same way.
//!   `SO_REUSEADDR` and `SO_REUSEPORT` are never set.
//! * Exactly one connection is accepted, and only if its peer address is the
//!   exact literal `127.0.0.1`; exactly one request header block is read. Bytes received after the first `CRLF CRLF` are never interpreted and
//!   no later connection is ever accepted: the attempt is single-use at the
//!   type level because [`CallbackListener::wait`] takes `self`.
//! * TCP cannot prove the absence of bytes that are still in flight and have
//!   not been received yet. Bytes coalesced into the same `recv` as the header
//!   terminator stay in the returned buffer and are rejected by
//!   [`Attempt::consume`] as [`AttemptError::BodyNotAllowed`]; this listener
//!   never trims them. A nonblocking `MSG_PEEK` detects only a split tail that
//!   the kernel has already queued after the received prefix, not a byte the
//!   peer transmits after the server stops reading; that byte is discarded by
//!   the kernel together with the connection. A browser page cannot be made to
//!   prove otherwise on a plain TCP socket.
//! * There are no cookies, no proxy support, no redirects, no response echoes
//!   and no token exchange. A later step owns the token POST.
//! * Any process that can reach the loopback port can consume the single
//!   attempt. The reviewed `state` check prevents accepting a forged callback,
//!   but a local process can still deny service by connecting first. The port
//!   exists only for the lifetime of this listener.
//! * The success response is written only after
//!   [`Attempt::consume`] has accepted the request. A [`CodeExchange`] is
//!   returned only after that response was fully written *and* the final
//!   cancellation/deadline gate passed. The fixed 200 page only reports that a
//!   callback arrived; it does not authorize anything by itself.
//!
//! # Timing
//!
//! The total attempt budget starts at [`CallbackListener::bind`]
//! ([`TOTAL_ATTEMPT_BUDGET`], 90 s). Header reads and response writes each have
//! their own [`TRANSFER_BUDGET`] (3 s), additionally clamped by the total
//! deadline. Every descriptor is nonblocking, so `accept4`, `recv` and `send`
//! return `EAGAIN` rather than sleeping past a deadline. `poll` readiness is
//! only advisory: each wake-up is followed by a nonblocking syscall, and the
//! deadline and cancellation flag are rechecked on every poll slice and again
//! after the fixed response, before a verified exchange is returned.
//! Cancellation is observed on every `poll` slice
//! ([`CANCEL_POLL_SLICE`] = 25 ms) and is never a busy wait.
//!
//! # Unsafe surface
//!
//! The only `unsafe` code wraps the narrow `libc` socket calls. Every descriptor
//! is owned by a [`std::os::fd::OwnedFd`], so it is closed on every path. The
//! small `libc` structs are plain-old-data literals with no uninitialized
//! memory.

use std::fmt;
use std::io::ErrorKind;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use qualification_attempt::{
    Attempt, AttemptError, AuthorizationUrl, CodeExchange, MAX_HEADER_BLOCK_BYTES,
};
use zeroize::Zeroizing;

/// Hard upper bound for one attempt, measured from [`CallbackListener::bind`].
pub const TOTAL_ATTEMPT_BUDGET: Duration = Duration::from_secs(90);
/// Budget for one request header read or one response write.
pub const TRANSFER_BUDGET: Duration = Duration::from_secs(3);
/// Granularity at which cancellation and the deadlines are re-checked.
pub const CANCEL_POLL_SLICE: Duration = Duration::from_millis(25);

/// Kernel listen backlog. Small on purpose: only one connection is serviced.
const LISTEN_BACKLOG: libc::c_int = 8;
/// Bytes requested per `recv` call.
const READ_CHUNK: usize = 1_024;
/// Upper bound on `EINTR` retries for the optional nonblocking peek.
///
/// A signal storm must not spin this helper indefinitely; once the bound or
/// the deadline is reached the listener fails closed instead of silently
/// reporting that no extra bytes are queued.
const MAX_PEEK_INTERRUPTS: u32 = 8;
/// `127.0.0.1` in the byte order expected by `sockaddr_in::sin_addr`.
const LOOPBACK_ADDRESS: u32 = u32::from_ne_bytes([127, 0, 0, 1]);

const SUCCESS_BODY: &str = "<!doctype html><meta charset=\"utf-8\">\
<title>Kelp qualification</title>\
<p>Authorization callback received. You can close this window.</p>";
const REJECT_BODY: &str = "<!doctype html><meta charset=\"utf-8\">\
<title>Kelp qualification</title>\
<p>Request rejected. You can close this window.</p>";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free listener failure. No variant carries request bytes,
/// query values, header values, codes, states or tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CallbackError {
    /// Constructing the reviewed attempt failed.
    Attempt(AttemptError),
    /// A `socket`, `poll`, `recv`/`send` or similar syscall failed.
    Socket,
    /// `bind` failed.
    Bind,
    /// `listen` failed.
    Listen,
    /// `getsockname` failed or did not report the expected loopback endpoint.
    GetSockName,
    /// The total attempt deadline expired.
    DeadlineExceeded,
    /// The caller set the cancellation flag.
    Cancelled,
    /// The request header was not completed within the transfer budget.
    TransferTimeout,
    /// The success response was not written within the transfer budget.
    ResponseTimeout,
    /// `accept4` produced a peer other than the exact `127.0.0.1` address.
    PeerNotLoopback,
    /// The reviewed attempt parser rejected the received bytes.
    Rejected(AttemptError),
    /// Writing the success response failed for a non-timeout reason.
    ResponseWrite,
}

impl CallbackError {
    /// Stable, non-secret code suitable for logs or transport.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Attempt(_) => "attempt",
            Self::Socket => "socket",
            Self::Bind => "bind",
            Self::Listen => "listen",
            Self::GetSockName => "getsockname",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::Cancelled => "cancelled",
            Self::TransferTimeout => "transfer_timeout",
            Self::ResponseTimeout => "response_timeout",
            Self::PeerNotLoopback => "peer_not_loopback",
            Self::Rejected(_) => "rejected",
            Self::ResponseWrite => "response_write",
        }
    }
}

impl fmt::Display for CallbackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Attempt(error) => write!(formatter, "attempt:{}", error.code()),
            Self::Rejected(error) => write!(formatter, "rejected:{}", error.code()),
            other => formatter.write_str(other.code()),
        }
    }
}

impl fmt::Debug for CallbackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "CallbackError({self})")
    }
}

impl std::error::Error for CallbackError {}

// ---------------------------------------------------------------------------
// Listener
// ---------------------------------------------------------------------------

/// Per-instance timing knobs. Production uses [`DEFAULT_TIMINGS`].
#[derive(Clone, Copy)]
struct Timings {
    total: Duration,
    transfer: Duration,
}

const DEFAULT_TIMINGS: Timings = Timings {
    total: TOTAL_ATTEMPT_BUDGET,
    transfer: TRANSFER_BUDGET,
};

/// One deadline-bounded loopback callback listener.
///
/// The type owns the socket and the reviewed attempt, and deliberately
/// implements neither `Debug` nor `Clone`. [`CallbackListener::wait`] takes
/// `self`, so one listener can service at most one attempt.
pub struct CallbackListener {
    socket: OwnedFd,
    attempt: Attempt,
    port: u16,
    deadline: Instant,
    timings: Timings,
}

impl CallbackListener {
    /// Bind `127.0.0.1:0`, listen, read back the real ephemeral port and build
    /// the single reviewed attempt for it.
    ///
    /// The total deadline is measured from entry to this function. The socket
    /// is created with `SOCK_NONBLOCK` and `SOCK_CLOEXEC`; no socket option is
    /// set, so in particular `SO_REUSEADDR` and `SO_REUSEPORT` are left at
    /// their kernel defaults.
    pub fn bind() -> Result<Self, CallbackError> {
        Self::bind_with(DEFAULT_TIMINGS)
    }

    fn bind_with(timings: Timings) -> Result<Self, CallbackError> {
        let deadline = Instant::now() + timings.total;

        // SAFETY: `socket` is a plain syscall with integral arguments. The
        // returned descriptor is immediately owned by `OwnedFd`.
        let raw = unsafe {
            libc::socket(
                libc::AF_INET,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        if raw < 0 {
            return Err(CallbackError::Socket);
        }
        // SAFETY: `raw` is a newly created, uniquely owned descriptor and it is
        // not used again as a bare integer after this point.
        let socket = unsafe { OwnedFd::from_raw_fd(raw) };

        let requested = loopback_sockaddr(0);
        // SAFETY: `socket` is open and `requested` is a live, initialized
        // `sockaddr_in` whose length is passed exactly.
        let bound = unsafe {
            libc::bind(
                socket.as_raw_fd(),
                std::ptr::from_ref(&requested).cast(),
                size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if bound != 0 {
            return Err(CallbackError::Bind);
        }

        // SAFETY: `socket` is a bound stream socket and the backlog is a valid
        // `c_int`.
        if unsafe { libc::listen(socket.as_raw_fd(), LISTEN_BACKLOG) } != 0 {
            return Err(CallbackError::Listen);
        }

        let mut actual = zero_sockaddr();
        let mut actual_length = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // SAFETY: `actual` and `actual_length` are live and correctly sized for
        // the writable `sockaddr` buffer.
        let named = unsafe {
            libc::getsockname(
                socket.as_raw_fd(),
                std::ptr::from_mut(&mut actual).cast(),
                &mut actual_length,
            )
        };
        if named != 0 || !is_exact_loopback(&actual, actual_length) {
            return Err(CallbackError::GetSockName);
        }
        let port = u16::from_be(actual.sin_port);
        if port == 0 {
            return Err(CallbackError::GetSockName);
        }

        let attempt = Attempt::begin(port).map_err(CallbackError::Attempt)?;
        Ok(Self {
            socket,
            attempt,
            port,
            deadline,
            timings,
        })
    }

    /// The real ephemeral port assigned by the kernel to this listener.
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Build the authorization URL for a later explicit browser launcher.
    ///
    /// The URL borrows no listener state and is not printable. Call it before
    /// [`CallbackListener::wait`], which consumes the listener.
    pub fn authorization_url(&self) -> AuthorizationUrl {
        self.attempt.authorization_url()
    }

    /// Block the calling (dedicated worker) thread for at most one attempt.
    ///
    /// Accepts exactly one IPv4-loopback connection, reads at most
    /// [`MAX_HEADER_BLOCK_BYTES`] bytes up to the first `CRLF CRLF`, hands the
    /// exact bytes to [`Attempt::consume`], and answers with a fixed 200 or 400
    /// HTML document. A [`CodeExchange`] is returned only if the request was
    /// accepted, the 200 response was written completely, and the final
    /// cancellation/total-deadline gate still passes. On every failure path the
    /// attempt is dropped and wiped and no exchange is returned.
    ///
    /// `cancellation` is polled at least every [`CANCEL_POLL_SLICE`] while
    /// waiting for the connection and while reading the header. It is not
    /// consulted while writing the response, so an accepted callback still
    /// receives its fixed answer. Because `poll` readiness is advisory, the
    /// total deadline and cancellation are checked again immediately before a
    /// verified exchange is returned; a late signal drops the exchange instead
    /// of granting it. The fixed 200 page reports only that the callback
    /// arrived and is not authorization.
    ///
    /// The received header bytes and the per-read scratch buffer are owned by
    /// [`Zeroizing`] values and wiped when they drop, including on transfer
    /// timeouts, deadline/cancellation errors, malformed or oversized requests,
    /// socket failures and the success path. That guarantee covers only memory
    /// this process owns: kernel socket buffers, the peer's copy and
    /// parser-local temporaries are outside it. A future token request happens
    /// outside this listener and must apply its own cancellation/deadline policy
    /// after this exchange is returned.
    pub fn wait(self, cancellation: &AtomicBool) -> Result<CodeExchange, CallbackError> {
        let Self {
            socket,
            attempt,
            port: _,
            deadline,
            timings,
        } = self;

        let connection = accept_loopback(socket.as_raw_fd(), deadline, cancellation)?;

        let raw = match read_request(
            connection.as_raw_fd(),
            deadline,
            timings.transfer,
            cancellation,
        ) {
            Ok(raw) => raw,
            Err(error @ CallbackError::Rejected(_)) => {
                let response = html_response("400 Bad Request", REJECT_BODY);
                let _ = write_response(
                    connection.as_raw_fd(),
                    response.as_bytes(),
                    deadline,
                    timings.transfer,
                );
                return Err(error);
            }
            Err(error) => return Err(error),
        };

        // A descriptor can be reported ready just before the deadline or
        // cancellation and still complete the read after it. Refuse to consume
        // the attempt once the attempt is no longer live.
        ensure_live(deadline, cancellation)?;

        let outcome = attempt.consume(&raw);
        // Wipe and release the received bytes before any response I/O; this is
        // also what covers the early returns above through `Zeroizing`'s drop.
        drop(raw);
        let exchange = match outcome {
            Ok(exchange) => exchange,
            Err(error) => {
                let response = html_response("400 Bad Request", REJECT_BODY);
                let _ = write_response(
                    connection.as_raw_fd(),
                    response.as_bytes(),
                    deadline,
                    timings.transfer,
                );
                return Err(CallbackError::Rejected(error));
            }
        };

        let response = html_response("200 OK", SUCCESS_BODY);
        write_response(
            connection.as_raw_fd(),
            response.as_bytes(),
            deadline,
            timings.transfer,
        )?;

        // Final authority gate. Writing the fixed response is allowed after a
        // callback was validated, but returning the exchange is not.
        ensure_live(deadline, cancellation)?;
        Ok(exchange)
    }
}

// ---------------------------------------------------------------------------
// Socket plumbing
// ---------------------------------------------------------------------------

fn loopback_sockaddr(port: u16) -> libc::sockaddr_in {
    libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: LOOPBACK_ADDRESS,
        },
        sin_zero: [0; 8],
    }
}

/// Nonmatching initializer for a kernel-written `sockaddr_in`.
///
/// `AF_UNSPEC` (0), port 0 and address 0 can never pass
/// [`is_exact_loopback`], so a syscall that reports success without writing the
/// output cannot be mistaken for a real loopback endpoint.
fn zero_sockaddr() -> libc::sockaddr_in {
    libc::sockaddr_in {
        sin_family: libc::AF_UNSPEC as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    }
}

/// Accept only the exact IPv4 loopback shape the kernel reports back.
///
/// `getsockname` and `accept4` on this `AF_INET` socket report exactly one
/// `sockaddr_in`; a different length means the output is truncated, larger than
/// expected, or otherwise not the shape this listener bound.
fn is_exact_loopback(addr: &libc::sockaddr_in, length: libc::socklen_t) -> bool {
    length == size_of::<libc::sockaddr_in>() as libc::socklen_t
        && addr.sin_family == libc::AF_INET as libc::sa_family_t
        && addr.sin_addr.s_addr == LOOPBACK_ADDRESS
}

fn accept_loopback(
    listener: RawFd,
    deadline: Instant,
    cancellation: &AtomicBool,
) -> Result<OwnedFd, CallbackError> {
    loop {
        wait_ready(
            listener,
            libc::POLLIN,
            deadline,
            deadline,
            CallbackError::DeadlineExceeded,
            Some(cancellation),
        )?;

        let mut peer = zero_sockaddr();
        let mut peer_length = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // SAFETY: `listener` is the open, listening descriptor and `peer` /
        // `peer_length` are live and correctly sized writable buffers.
        let raw = unsafe {
            libc::accept4(
                listener,
                std::ptr::from_mut(&mut peer).cast(),
                &mut peer_length,
                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            )
        };
        if raw < 0 {
            let error = std::io::Error::last_os_error();
            match error.kind() {
                ErrorKind::Interrupted | ErrorKind::WouldBlock => continue,
                _ => return Err(CallbackError::Socket),
            }
        }
        // SAFETY: `raw` is a fresh descriptor returned by `accept4` and has been
        // owned exclusively by this function since that call.
        let connection = unsafe { OwnedFd::from_raw_fd(raw) };

        if !is_exact_loopback(&peer, peer_length) {
            return Err(CallbackError::PeerNotLoopback);
        }
        return Ok(connection);
    }
}

/// Read at most [`MAX_HEADER_BLOCK_BYTES`] up to and including `CRLF CRLF`.
///
/// Returns the exact bytes received, without trimming. Bytes coalesced into the
/// same `recv` as the terminator therefore remain after the blank line and are
/// rejected by [`Attempt::consume`] as [`AttemptError::BodyNotAllowed`]. Only a
/// split tail that the kernel has already queued after the received prefix is
/// detected by [`has_buffered_bytes`].
///
/// The returned buffer and the per-read scratch buffer are [`Zeroizing`], so
/// every early return (transfer timeout, deadline, cancellation, oversized
/// header, socket error) and the success path wipe the owned bytes on drop.
fn request_buffer() -> Zeroizing<Vec<u8>> {
    // Reserve the entire reviewed header bound up front. Appending a maximum
    // request must not reallocate: a reallocation would leave a freed copy of
    // the received bytes outside `Zeroizing`'s reach.
    Zeroizing::new(Vec::with_capacity(MAX_HEADER_BLOCK_BYTES))
}

fn read_request(
    connection: RawFd,
    total_deadline: Instant,
    transfer: Duration,
    cancellation: &AtomicBool,
) -> Result<Zeroizing<Vec<u8>>, CallbackError> {
    let read_deadline = Instant::now() + transfer;
    let mut buffer = request_buffer();
    let mut scratch = Zeroizing::new([0_u8; READ_CHUNK]);

    loop {
        wait_ready(
            connection,
            libc::POLLIN,
            total_deadline,
            read_deadline,
            CallbackError::TransferTimeout,
            Some(cancellation),
        )?;

        // SAFETY: `connection` is an open accepted socket and `scratch` is a
        // live writable buffer of exactly the length passed.
        let received =
            unsafe { libc::recv(connection, scratch.as_mut_ptr().cast(), scratch.len(), 0) };
        if received == 0 {
            // Peer closed. Let the reviewed parser reject the (possibly empty)
            // block instead of inventing a second request grammar here.
            return Ok(buffer);
        }
        if received < 0 {
            let error = std::io::Error::last_os_error();
            match error.kind() {
                ErrorKind::Interrupted | ErrorKind::WouldBlock => continue,
                _ => return Err(CallbackError::Socket),
            }
        }
        let received = usize::try_from(received).map_err(|_| CallbackError::Socket)?;

        if buffer.len().saturating_add(received) > MAX_HEADER_BLOCK_BYTES {
            return Err(CallbackError::Rejected(AttemptError::HeadersTooLarge));
        }
        buffer.extend_from_slice(&scratch[..received]);

        if has_terminator(&buffer) {
            if has_buffered_bytes(connection, total_deadline, read_deadline)? {
                return Err(CallbackError::Rejected(AttemptError::BodyNotAllowed));
            }
            return Ok(buffer);
        }
    }
}

fn has_terminator(buffer: &[u8]) -> bool {
    buffer.windows(4).any(|window| window == b"\r\n\r\n")
}

/// Peek without consuming: are any bytes already queued after the header?
///
/// `MSG_DONTWAIT` makes the peek immediate. Even so, a signal storm could
/// interrupt it repeatedly, so `EINTR` retries are bounded by
/// [`MAX_PEEK_INTERRUPTS`] in addition to the total/transfer limits; reaching
/// either bound fails closed. `WouldBlock` means nothing is queued at this
/// instant, not that no byte can arrive later.
fn has_buffered_bytes(
    connection: RawFd,
    total_deadline: Instant,
    read_deadline: Instant,
) -> Result<bool, CallbackError> {
    let limit = total_deadline.min(read_deadline);
    let mut probe = Zeroizing::new([0_u8; 1]);
    let mut interrupts = 0_u32;
    loop {
        // `MSG_PEEK | MSG_DONTWAIT` neither consumes a byte nor blocks.
        // SAFETY: `connection` is an open accepted socket and `probe` is a live
        // writable one-byte buffer.
        let peeked = unsafe {
            libc::recv(
                connection,
                probe.as_mut_ptr().cast(),
                probe.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if peeked > 0 {
            return Ok(true);
        }
        if peeked == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            ErrorKind::Interrupted => {
                interrupts = interrupts.saturating_add(1);
                if interrupts > MAX_PEEK_INTERRUPTS || Instant::now() >= limit {
                    return Err(if limit == read_deadline {
                        CallbackError::TransferTimeout
                    } else {
                        CallbackError::DeadlineExceeded
                    });
                }
                continue;
            }
            ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(CallbackError::Socket),
        }
    }
}

fn write_response(
    connection: RawFd,
    response: &[u8],
    total_deadline: Instant,
    transfer: Duration,
) -> Result<(), CallbackError> {
    let write_deadline = Instant::now() + transfer;
    let mut written = 0;

    while written < response.len() {
        wait_ready(
            connection,
            libc::POLLOUT,
            total_deadline,
            write_deadline,
            CallbackError::ResponseTimeout,
            None,
        )?;

        // SAFETY: `connection` is an open accepted socket; `response[written..]`
        // is a live immutable buffer of exactly the length passed.
        let sent = unsafe {
            libc::send(
                connection,
                response[written..].as_ptr().cast(),
                response.len() - written,
                libc::MSG_NOSIGNAL,
            )
        };
        if sent < 0 {
            let error = std::io::Error::last_os_error();
            match error.kind() {
                ErrorKind::Interrupted | ErrorKind::WouldBlock => continue,
                _ => return Err(CallbackError::Socket),
            }
        }
        let sent = usize::try_from(sent).map_err(|_| CallbackError::ResponseWrite)?;
        if sent == 0 {
            return Err(CallbackError::ResponseWrite);
        }
        written += sent;
    }
    Ok(())
}

/// Final liveness authority after a readiness notification.
///
/// `poll` readiness only meant the descriptor was ready at some instant; the
/// transfer, validation and fixed response can finish after the total deadline
/// or after the caller set cancellation. A verified exchange is handed over
/// only when this gate still passes.
fn ensure_live(deadline: Instant, cancellation: &AtomicBool) -> Result<(), CallbackError> {
    if cancellation.load(Ordering::Relaxed) {
        return Err(CallbackError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(CallbackError::DeadlineExceeded);
    }
    Ok(())
}

fn wait_ready(
    descriptor: RawFd,
    events: libc::c_short,
    total_deadline: Instant,
    transfer_deadline: Instant,
    transfer_error: CallbackError,
    cancellation: Option<&AtomicBool>,
) -> Result<(), CallbackError> {
    let limit = total_deadline.min(transfer_deadline);

    loop {
        if cancellation.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(CallbackError::Cancelled);
        }
        let now = Instant::now();
        if now >= limit {
            return Err(if limit == transfer_deadline {
                transfer_error
            } else {
                CallbackError::DeadlineExceeded
            });
        }
        let remaining = limit - now;
        let slice = remaining.min(CANCEL_POLL_SLICE);
        let timeout_millis = u32::try_from(slice.as_millis())
            .unwrap_or(u32::MAX)
            .clamp(1, i32::MAX as u32) as libc::c_int;

        let mut poll_fd = libc::pollfd {
            fd: descriptor,
            events,
            revents: 0,
        };
        // SAFETY: `poll_fd` is one live initialized `pollfd` and the count is 1.
        let ready = unsafe { libc::poll(&mut poll_fd, 1, timeout_millis) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(CallbackError::Socket);
        }
        if ready == 0 {
            continue;
        }
        if poll_fd.revents & events != 0 {
            return Ok(());
        }
        if poll_fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(CallbackError::Socket);
        }
    }
}

fn html_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {length}\r\n\
         Cache-Control: no-store\r\n\
         Pragma: no-cache\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        length = body.len()
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::{ErrorKind, Read, Write};
    use std::mem::size_of;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
    use std::os::fd::{AsRawFd, RawFd};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use qualification_attempt::AUTHORIZATION_ENDPOINT;

    use super::{CallbackError, CallbackListener, Timings, TRANSFER_BUDGET};

    /// Set by the documented bubblewrap harness. Merely setting it is not
    /// enough: the filesystem and interface checks must also pass.
    const NETNS_ENV: &str = "KELP_QUALIFICATION_NETNS";
    const REQUIRE_ENV: &str = "KELP_QUALIFICATION_REQUIRE_NETNS";

    /// Skip socket tests outside the sandbox, but refuse to skip when the
    /// harness demanded a fresh network namespace.
    fn socket_test_gate() -> bool {
        let isolated = std::env::var_os(NETNS_ENV).as_deref() == Some(OsStr::new("1"))
            && !Path::new("/home").exists()
            && !Path::new("/run").exists()
            && only_loopback_interface();
        if !isolated && std::env::var_os(REQUIRE_ENV).as_deref() == Some(OsStr::new("1")) {
            panic!(
                "refusing socket test: {REQUIRE_ENV}=1 but the process is not in the fresh \
                 loopback-only network namespace (need {NETNS_ENV}=1, absent /home and /run, \
                 only `lo`)"
            );
        }
        isolated
    }

    fn only_loopback_interface() -> bool {
        let Ok(dev) = std::fs::read_to_string("/proc/net/dev") else {
            return false;
        };
        let interfaces: Vec<&str> = dev
            .lines()
            .skip(2)
            .filter_map(|line| line.split(':').next())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect();
        interfaces == ["lo"]
    }

    macro_rules! require_socket_tests {
        () => {
            if !socket_test_gate() {
                eprintln!(
                    "skipping loopback socket test: run the documented bubblewrap harness for \
                     an isolated network namespace"
                );
                return;
            }
        };
    }

    fn test_listener(total: Duration, transfer: Duration) -> CallbackListener {
        CallbackListener::bind_with(Timings { total, transfer }).expect("bind loopback listener")
    }

    fn loopback(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    fn connect(port: u16, timeout: Duration) -> TcpStream {
        let stream = TcpStream::connect_timeout(&loopback(port), timeout)
            .expect("connect to loopback listener");
        stream
            .set_read_timeout(Some(timeout))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(timeout))
            .expect("set write timeout");
        stream
    }

    /// One client round trip that records whether the server closed cleanly.
    fn client_roundtrip(port: u16, request: &[u8], timeout: Duration) -> (String, bool) {
        let mut stream = connect(port, timeout);
        stream.write_all(request).expect("write raw request");
        let mut response = Vec::new();
        let mut scratch = [0_u8; 1_024];
        let closed_cleanly = loop {
            match stream.read(&mut scratch) {
                Ok(0) => break true,
                Ok(count) => response.extend_from_slice(&scratch[..count]),
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock
                        || error.kind() == ErrorKind::TimedOut =>
                {
                    break false
                }
                Err(error) => panic!("client read failed: {error}"),
            }
        };
        (
            String::from_utf8(response).expect("ASCII response"),
            closed_cleanly,
        )
    }

    fn client_partial(port: u16, prefix: &[u8], timeout: Duration) {
        let mut stream = connect(port, timeout);
        stream.write_all(prefix).expect("write partial request");
        let mut scratch = [0_u8; 16];
        let _ = stream.read(&mut scratch);
    }

    fn query_parameter<'a>(url: &'a str, name: &str) -> &'a str {
        let needle = format!("&{name}=");
        let start = url
            .find(&needle)
            .unwrap_or_else(|| panic!("missing query parameter {name}"))
            + needle.len();
        let rest = &url[start..];
        let end = rest.find('&').unwrap_or(rest.len());
        &rest[..end]
    }

    fn percent_encode(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    encoded.push(char::from(byte));
                }
                _ => encoded.push_str(&format!("%{byte:02X}")),
            }
        }
        encoded
    }

    fn socket_option(descriptor: RawFd, option: libc::c_int) -> libc::c_int {
        let mut value: libc::c_int = -1;
        let mut length = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `descriptor` is an open socket and both `value` and `length`
        // are live buffers of the size the kernel expects for `c_int`.
        let result = unsafe {
            libc::getsockopt(
                descriptor,
                libc::SOL_SOCKET,
                option,
                std::ptr::from_mut(&mut value).cast(),
                &mut length,
            )
        };
        assert_eq!(result, 0, "getsockopt({option}) failed");
        assert_eq!(length as usize, size_of::<libc::c_int>());
        value
    }

    /// Read descriptor status (`F_GETFL`) or descriptor flags (`F_GETFD`).
    fn fcntl_flags(descriptor: RawFd, command: libc::c_int) -> libc::c_int {
        // SAFETY: `descriptor` is an open socket in these tests and both
        // `F_GETFL` and `F_GETFD` take no pointer arguments.
        let flags = unsafe { libc::fcntl(descriptor, command) };
        assert_ne!(flags, -1, "fcntl({command}) failed");
        flags
    }

    #[test]
    fn bind_uses_ephemeral_loopback_without_reuse_or_cloexec_clear() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");

        assert_ne!(listener.port(), 0);
        assert_eq!(
            socket_option(listener.socket.as_raw_fd(), libc::SO_REUSEADDR),
            0
        );
        assert_eq!(
            socket_option(listener.socket.as_raw_fd(), libc::SO_REUSEPORT),
            0
        );

        // SAFETY: `listener.socket` is an open descriptor and `F_GETFD` takes no
        // pointer arguments.
        let descriptor_flags = unsafe { libc::fcntl(listener.socket.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(descriptor_flags, -1, "fcntl(F_GETFD) failed");
        assert_ne!(
            descriptor_flags & libc::FD_CLOEXEC,
            0,
            "listener descriptor must be close-on-exec"
        );

        let mut actual = super::zero_sockaddr();
        let mut length = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // SAFETY: `listener.socket` is open and `actual` / `length` are live
        // writable buffers of the documented size.
        let named = unsafe {
            libc::getsockname(
                listener.socket.as_raw_fd(),
                std::ptr::from_mut(&mut actual).cast(),
                &mut length,
            )
        };
        assert_eq!(named, 0, "getsockname failed");
        assert!(
            super::is_exact_loopback(&actual, length),
            "getsockname must report the exact IPv4 loopback shape"
        );
        assert_eq!(
            u16::from_be(actual.sin_port),
            listener.port(),
            "reported port must be the real bound port"
        );
    }

    #[test]
    fn listener_and_accepted_sockets_are_nonblocking_and_close_on_exec() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");
        let listener_fd = listener.socket.as_raw_fd();

        let listener_status = fcntl_flags(listener_fd, libc::F_GETFL);
        assert_ne!(
            listener_status & libc::O_NONBLOCK,
            0,
            "listener descriptor must be created with O_NONBLOCK"
        );
        let listener_descriptor = fcntl_flags(listener_fd, libc::F_GETFD);
        assert_ne!(
            listener_descriptor & libc::FD_CLOEXEC,
            0,
            "listener descriptor must be close-on-exec"
        );

        let port = listener.port();
        let cancellation = AtomicBool::new(false);
        let (accepted_status, accepted_descriptor) = thread::scope(|scope| {
            let client = scope.spawn(|| {
                let stream = connect(port, Duration::from_secs(5));
                thread::sleep(Duration::from_millis(50));
                drop(stream);
            });
            let accepted = super::accept_loopback(
                listener_fd,
                Instant::now() + Duration::from_secs(5),
                &cancellation,
            )
            .expect("accept one loopback client");
            let status = fcntl_flags(accepted.as_raw_fd(), libc::F_GETFL);
            let descriptor = fcntl_flags(accepted.as_raw_fd(), libc::F_GETFD);
            client.join().expect("client thread");
            (status, descriptor)
        });

        assert_ne!(
            accepted_status & libc::O_NONBLOCK,
            0,
            "accepted descriptor must be created with O_NONBLOCK"
        );
        assert_ne!(
            accepted_descriptor & libc::FD_CLOEXEC,
            0,
            "accepted descriptor must be close-on-exec"
        );
    }

    #[test]
    fn late_cancellation_or_total_deadline_withholds_a_verified_exchange() {
        require_socket_tests!();
        let live = Instant::now() + Duration::from_secs(1);

        let cancelled = AtomicBool::new(true);
        assert_eq!(
            super::ensure_live(live, &cancelled),
            Err(CallbackError::Cancelled),
            "cancellation must override a live deadline"
        );

        let active = AtomicBool::new(false);
        assert_eq!(super::ensure_live(live, &active), Ok(()));

        let expired = Instant::now() - Duration::from_millis(1);
        assert_eq!(
            super::ensure_live(expired, &active),
            Err(CallbackError::DeadlineExceeded)
        );
    }

    #[test]
    fn sockaddr_sentinel_cannot_match_and_loopback_shape_is_exact() {
        let sentinel = super::zero_sockaddr();
        assert_eq!(
            sentinel.sin_family,
            libc::AF_UNSPEC as libc::sa_family_t,
            "sentinel must not look like a filled IPv4 address"
        );
        assert_eq!(sentinel.sin_port, 0);
        assert_eq!(sentinel.sin_addr.s_addr, 0);
        assert_eq!(sentinel.sin_zero, [0; 8]);

        let exact = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let loopback = super::loopback_sockaddr(4_321);
        assert!(super::is_exact_loopback(&loopback, exact));
        assert!(
            !super::is_exact_loopback(&sentinel, exact),
            "a kernel that did not write the output must not match"
        );
        assert!(!super::is_exact_loopback(&loopback, exact - 1));
        assert!(!super::is_exact_loopback(&loopback, exact + 1));

        let mut other_address = loopback;
        other_address.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 2]);
        assert!(!super::is_exact_loopback(&other_address, exact));

        let mut wrong_family = loopback;
        wrong_family.sin_family = libc::AF_INET6 as libc::sa_family_t;
        assert!(!super::is_exact_loopback(&wrong_family, exact));
    }

    #[test]
    fn receive_buffer_is_zeroizing_and_preallocated_to_the_header_bound() {
        fn assert_zeroizing_vec(_: &zeroize::Zeroizing<Vec<u8>>) {}

        let mut buffer = super::request_buffer();
        assert_zeroizing_vec(&buffer);
        let capacity = buffer.capacity();
        assert!(
            capacity >= qualification_attempt::MAX_HEADER_BLOCK_BYTES,
            "the whole header bound must be reserved up front: {capacity}"
        );
        buffer.resize(qualification_attempt::MAX_HEADER_BLOCK_BYTES, 0xAA);
        assert_eq!(
            buffer.capacity(),
            capacity,
            "filling to the header bound must not reallocate and leave a copy"
        );
    }

    #[test]
    fn authorization_url_pins_exact_redirect_and_s256_without_verifier() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");
        let port = listener.port();
        let url = listener.authorization_url();
        let url = url.as_str();

        assert!(url.starts_with(AUTHORIZATION_ENDPOINT));
        assert!(url.contains("client_id=kelp-linux-qualification"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("&code_challenge_method=S256"));
        assert!(url.contains("&state="));
        assert!(url.contains("&nonce="));
        assert!(url.contains("&code_challenge="));
        assert!(url.contains(&format!(
            "redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Foauth%2Fcallback"
        )));
        assert!(!query_parameter(url, "state").is_empty());
        assert!(!query_parameter(url, "nonce").is_empty());
    }

    #[test]
    fn valid_loopback_callback_returns_exchange_and_written_200() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");
        let port = listener.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/oauth/callback");
        let state = {
            let url = listener.authorization_url();
            query_parameter(url.as_str(), "state").to_owned()
        };
        let issuer = percent_encode(qualification_attempt::ISSUER);
        let request = format!(
            "GET /oauth/callback?code=test-code-123&state={state}&iss={issuer} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             User-Agent: raw-loopback-test\r\n\
             \r\n"
        );

        let (exchange, response, closed_cleanly) = thread::scope(|scope| {
            let client =
                scope.spawn(|| client_roundtrip(port, request.as_bytes(), Duration::from_secs(5)));
            let cancellation = AtomicBool::new(false);
            let exchange = listener.wait(&cancellation).expect("valid callback");
            let (response, closed_cleanly) = client.join().expect("client thread");
            (exchange, response, closed_cleanly)
        });

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("Cache-Control: no-store"));
        assert!(response.contains("X-Content-Type-Options: nosniff"));
        assert!(
            !response.contains("test-code-123"),
            "response echoed the code"
        );
        assert!(!response.contains(&state), "response echoed the state");
        assert!(!response.contains("Location:"), "response redirected");
        assert!(closed_cleanly, "server did not close the connection");

        assert_eq!(exchange.code(), "test-code-123");
        assert_eq!(exchange.redirect_uri(), redirect_uri);
        assert!(!exchange.verifier().is_empty());
        assert!(!exchange.nonce().is_empty());

        assert!(
            TcpStream::connect_timeout(&loopback(port), Duration::from_millis(250)).is_err(),
            "listener stayed open after the single attempt"
        );
    }

    #[test]
    fn wrong_state_gets_400_without_exchange_and_clean_close() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");
        let port = listener.port();
        let issuer = percent_encode(qualification_attempt::ISSUER);
        let request = format!(
            "GET /oauth/callback?code=test-code-123&state=not-the-state&iss={issuer} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             \r\n"
        );

        let (error, response, closed_cleanly) = thread::scope(|scope| {
            let client =
                scope.spawn(|| client_roundtrip(port, request.as_bytes(), Duration::from_secs(5)));
            let cancellation = AtomicBool::new(false);
            let error = listener
                .wait(&cancellation)
                .err()
                .expect("wrong state must not produce an exchange");
            let (response, closed_cleanly) = client.join().expect("client thread");
            (error, response, closed_cleanly)
        });

        assert_eq!(
            error,
            CallbackError::Rejected(qualification_attempt::AttemptError::StateMismatch)
        );
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{response}"
        );
        assert!(response.contains("Cache-Control: no-store"));
        assert!(!response.contains("not-the-state"));
        assert!(!response.contains("test-code-123"));
        assert!(closed_cleanly, "server did not close the connection");
    }

    #[test]
    fn wrong_issuer_gets_400_without_exchange() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");
        let port = listener.port();
        let state = {
            let url = listener.authorization_url();
            query_parameter(url.as_str(), "state").to_owned()
        };
        let request = format!(
            "GET /oauth/callback?code=test-code-123&state={state}&iss=https%3A%2F%2Fevil.test HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             \r\n"
        );

        let error = thread::scope(|scope| {
            let client =
                scope.spawn(|| client_roundtrip(port, request.as_bytes(), Duration::from_secs(5)));
            let cancellation = AtomicBool::new(false);
            let error = listener
                .wait(&cancellation)
                .err()
                .expect("wrong issuer must not produce an exchange");
            client.join().expect("client thread");
            error
        });

        assert_eq!(
            error,
            CallbackError::Rejected(qualification_attempt::AttemptError::IssuerMismatch)
        );
    }

    #[test]
    fn body_bytes_after_terminator_are_rejected_not_serviced() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");
        let port = listener.port();
        let state = {
            let url = listener.authorization_url();
            query_parameter(url.as_str(), "state").to_owned()
        };
        let issuer = percent_encode(qualification_attempt::ISSUER);
        let mut request = format!(
            "GET /oauth/callback?code=test-code-123&state={state}&iss={issuer} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             \r\n"
        )
        .into_bytes();
        request.extend_from_slice(b"this-body-is-not-part-of-the-request");

        let (error, response, _closed_cleanly) = thread::scope(|scope| {
            let client = scope.spawn(|| client_roundtrip(port, &request, Duration::from_secs(5)));
            let cancellation = AtomicBool::new(false);
            let error = listener
                .wait(&cancellation)
                .err()
                .expect("trailing bytes must not produce an exchange");
            let (response, closed_cleanly) = client.join().expect("client thread");
            (error, response, closed_cleanly)
        });

        assert_eq!(
            error,
            CallbackError::Rejected(qualification_attempt::AttemptError::BodyNotAllowed)
        );
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{response}"
        );
        assert!(!response.contains("this-body-is-not-part-of-the-request"));
    }

    #[test]
    fn oversized_header_block_is_rejected_at_the_transport_bound() {
        require_socket_tests!();
        let listener = test_listener(Duration::from_secs(10), TRANSFER_BUDGET);
        let port = listener.port();

        let error = thread::scope(|scope| {
            let client = scope.spawn(|| {
                let mut stream = connect(port, Duration::from_secs(5));
                let payload = vec![b'a'; qualification_attempt::MAX_HEADER_BLOCK_BYTES + 512];
                let _ = stream.write_all(&payload);
                let mut scratch = [0_u8; 256];
                let _ = stream.read(&mut scratch);
            });
            let cancellation = AtomicBool::new(false);
            let error = listener
                .wait(&cancellation)
                .err()
                .expect("oversized block must not produce an exchange");
            client.join().expect("client thread");
            error
        });

        assert_eq!(
            error,
            CallbackError::Rejected(qualification_attempt::AttemptError::HeadersTooLarge)
        );
    }

    #[test]
    fn total_deadline_expires_without_any_connection() {
        require_socket_tests!();
        let listener = test_listener(Duration::from_millis(150), Duration::from_secs(3));
        let cancellation = AtomicBool::new(false);

        let started = Instant::now();
        let error = listener
            .wait(&cancellation)
            .err()
            .expect("missing connection must time out");
        let elapsed = started.elapsed();

        assert_eq!(error, CallbackError::DeadlineExceeded);
        assert!(elapsed >= Duration::from_millis(140), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn total_deadline_expires_during_partial_first_connection() {
        require_socket_tests!();
        let listener = test_listener(Duration::from_millis(250), Duration::from_secs(30));
        let port = listener.port();
        let cancellation = AtomicBool::new(false);

        let (error, elapsed) = thread::scope(|scope| {
            let client = scope.spawn(|| {
                client_partial(port, b"GET /oauth/callback?co", Duration::from_secs(5));
            });
            let started = Instant::now();
            let error = listener
                .wait(&cancellation)
                .err()
                .expect("partial request must hit the total deadline");
            let elapsed = started.elapsed();
            client.join().expect("client thread");
            (error, elapsed)
        });

        assert_eq!(error, CallbackError::DeadlineExceeded);
        assert!(elapsed >= Duration::from_millis(240), "{elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "total deadline must win over the longer transfer budget: {elapsed:?}"
        );
    }

    #[test]
    fn transfer_budget_expires_for_a_stalled_partial_header() {
        require_socket_tests!();
        let listener = test_listener(Duration::from_secs(30), Duration::from_millis(200));
        let port = listener.port();
        let cancellation = AtomicBool::new(false);

        let (error, elapsed) = thread::scope(|scope| {
            let client = scope.spawn(|| {
                client_partial(port, b"GET /oauth/callback?co", Duration::from_secs(5));
            });
            let started = Instant::now();
            let error = listener
                .wait(&cancellation)
                .err()
                .expect("stalled header must hit the transfer budget");
            let elapsed = started.elapsed();
            client.join().expect("client thread");
            (error, elapsed)
        });

        assert_eq!(error, CallbackError::TransferTimeout);
        assert!(elapsed >= Duration::from_millis(180), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn cancellation_stops_the_blocking_wait_promptly() {
        require_socket_tests!();
        let listener = test_listener(Duration::from_secs(60), Duration::from_secs(3));
        let cancellation = AtomicBool::new(false);

        let (error, elapsed) = thread::scope(|scope| {
            let worker = scope.spawn(|| listener.wait(&cancellation));
            thread::sleep(Duration::from_millis(40));
            let started = Instant::now();
            cancellation.store(true, Ordering::SeqCst);
            let error = worker
                .join()
                .expect("worker thread")
                .err()
                .expect("cancellation must not produce an exchange");
            (error, started.elapsed())
        });

        assert_eq!(error, CallbackError::Cancelled);
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[test]
    fn one_listener_services_one_attempt_only() {
        require_socket_tests!();
        let listener = CallbackListener::bind().expect("bind");
        let port = listener.port();
        let cancellation = AtomicBool::new(false);

        // First connection uses up the one attempt with an invalid request.
        let (error, response) = thread::scope(|scope| {
            let client = scope.spawn(|| {
                client_roundtrip(
                    port,
                    b"GET /not-the-callback?code=x HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                    Duration::from_secs(5),
                )
            });
            let error = listener
                .wait(&cancellation)
                .err()
                .expect("unexpected path must not produce an exchange");
            let (response, _) = client.join().expect("client thread");
            (error, response)
        });
        assert_eq!(
            error,
            CallbackError::Rejected(qualification_attempt::AttemptError::UnexpectedPath)
        );
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{response}"
        );

        assert!(
            TcpStream::connect_timeout(&loopback(port), Duration::from_millis(250)).is_err(),
            "a second connection must not be serviced"
        );
    }
}
