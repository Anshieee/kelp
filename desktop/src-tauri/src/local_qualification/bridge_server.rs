#![forbid(unsafe_code)]
//! One owned loopback listener for the local preview bridge and the one
//! consuming inline serve loop that arms it.
//!
//! This module is a private, bounded slice. It is not declared by the product
//! module shim and nothing links it; the sealed scratch build stages it only so
//! its tests compile beside the frozen connection handler, relay, support
//! primitives, and typed session. It owns exactly one Tokio [`TcpListener`] on
//! the literal IPv4 loopback address and ephemeral port, one fresh per-launch
//! [`ProviderSecret`], and the one derived supervisor-visible endpoint string.
//! It starts no browser, reads no configuration, environment variable, or
//! credential, and reaches no upstream service of its own.
//!
//! # Bound, not armed
//!
//! [`PreparedBridge::bind`] creates and binds the listener, reads back the real
//! local address, refuses anything that is not exactly `127.0.0.1` with a
//! nonzero port, mints one fresh zeroizing secret, and derives
//! `http://127.0.0.1:<port>/v1` from the port the kernel actually assigned.
//! Binding polls no `accept`, requires no [`GatewaySession`], opens no upstream
//! turn, and touches no supervisor handshake.
//!
//! A listener that has completed a TCP handshake because the kernel accepted it
//! into the backlog is **not** an authorization. Readiness, the supervisor
//! handshake, and the fresh active attempt are checked separately by the
//! caller; only after those checks may the caller hand the session and the
//! launch cancellation to the one consuming [`PreparedBridge::run`] loop.
//!
//! # One consuming serve loop
//!
//! [`PreparedBridge::run`] takes `self`, the exact non-cloneable typed
//! [`GatewaySession`], and the launch [`BridgeCancellation`]. It runs one
//! inline loop that observes cancellation before every `accept` with a biased
//! `select!`, accepts one fresh connection at a time, re-observes cancellation
//! after `accept` and before any service, services that one accepted turn
//! inline, and then drops the turn future and socket before polling `accept`
//! again. It repeats until launch cancellation or the first fatal `accept`
//! failure. It spawns no task per request, never re-dispatches an accepted
//! connection or its upstream request, and
//! accepts again only after the current future, body, and socket are dropped.
//!
//! Each iteration is one ordinary turn on a fresh loopback connection. A second
//! connection is not a retry of the first: a failed or disconnected turn closes
//! only its own accepted connection, while the listener and the one launch
//! credential stay live for the next fresh connection. A fatal `accept` failure
//! is the exception: one attempt, one fixed error, no busy retry, and the loop
//! returns immediately after closing the listener.
//!
//! # Quiescence
//!
//! On every returned stop, including the fatal `accept` failure, the run step
//! drops the listener (including any queued backlog it owns), the accepted
//! connection future and every body it owns, and the launch credential before
//! it returns an opaque [`QuiescentBridge`]. That value privately holds both
//! the exact session and the fixed stop reason. It always retains the session
//! so a later consuming [`QuiescentBridge::revoke`] can delegate one
//! self-revocation even when the stop was fatal; [`QuiescentBridge::stop_result`]
//! copies the reason without consuming the session or claiming any
//! acknowledgement. No revocation is issued from a destructor, no revocation
//! is retried, and the quiescent value exposes no bearer, no raw session getter,
//! and no acknowledgement it did not observe.
//!
//! "Quiescent" here is a Rust ownership statement only: the returned value
//! exists after the run future completed and its listener, accepted turn, and
//! allocations were dropped. It is not proof that a peer observed a `FIN`,
//! that no byte remains in a kernel buffer, or that any real upstream is idle.
//! Those proofs belong to the eventual owning runtime and quit sequence and
//! remain pending.
//!
//! Dropping or aborting the `run` future before it returns is **not** a
//! collected stop: the exact session is dropped with the future, no
//! [`QuiescentBridge`] is produced, no revocation is attempted, and nothing is
//! retried. An owning runtime must not normally abort the run future before it
//! has collected quiescence and decided whether to issue the one consuming
//! revocation.
//!
//! # Supervisor handoff
//!
//! The two narrow borrows [`PreparedBridge::endpoint`] and
//! [`PreparedBridge::provider_secret_hex`] are the only values a supervisor
//! wiring reads: the first is the exact nonsecret `KELP_PROVIDER_BASE_URL`
//! allowlist value, the second is the secret placed in the supervisor's fd-0
//! config frame (never on a command line, in the child environment, or in a
//! diagnostic). This module never touches that descriptor, displays either
//! value, or implements `Debug` for the prepared or quiescent types.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

use crate::local_qualification::bridge_connection::serve_connection;
use crate::local_qualification::bridge_upstream::BridgeCancellation;
use crate::local_qualification::gateway_wire::RevocationOperation;
use crate::local_qualification::profile::{GatewayClientError, GatewaySession};
use crate::local_qualification::support::{
    mint_provider_secret, mint_revocation_operation, ProviderSecret,
};

/// Exact nonsecret supervisor-visible origin prefix.
const ENDPOINT_PREFIX: &str = "http://127.0.0.1:";
/// Exact supervisor-visible route prefix. The bridge handler accepts only
/// `POST /v1/chat/completions`, so this is the widest advertised path.
const ENDPOINT_PATH: &str = "/v1";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Fixed, payload-free server failure. No variant carries a peer address, port
/// chosen by a caller, request byte, or credential.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeServerError {
    /// `bind`, `local_addr`, or the exact-loopback/shape check failed.
    Bind,
    /// The per-launch provider secret could not be minted.
    Entropy,
    /// An `accept` call failed fatally. The loop returns after that one
    /// attempt, the listener is closed, and no retry is attempted.
    Accept,
}

impl BridgeServerError {
    /// Stable, non-secret code suitable for logs or transport.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Bind => "bridge_bind",
            Self::Entropy => "bridge_entropy",
            Self::Accept => "bridge_accept",
        }
    }
}

impl fmt::Display for BridgeServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for BridgeServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BridgeServerError({self})")
    }
}

impl std::error::Error for BridgeServerError {}

// ---------------------------------------------------------------------------
// Quiescent result
// ---------------------------------------------------------------------------

/// The outcome of one consuming self-revocation attempt.
///
/// `Unconfirmed` covers every path that did not observe the exact gateway
/// acknowledgement, including a request that was never submitted because the
/// deadline elapsed or the control cancellation was set, and every post-submit
/// ambiguity. It never implies revocation and is never retried.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RevocationOutcome {
    /// The gateway returned the exact acknowledgement.
    Acknowledged,
    /// The gateway definitively refused the revocation.
    Refused,
    /// No acknowledgement was observed. This is not a success claim.
    Unconfirmed,
}

impl RevocationOutcome {
    /// Stable, non-secret code suitable for logs or transport.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Acknowledged => "revocation_acknowledged",
            Self::Refused => "revocation_refused",
            Self::Unconfirmed => "revocation_unconfirmed",
        }
    }
}

impl fmt::Display for RevocationOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl fmt::Debug for RevocationOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "RevocationOutcome({self})")
    }
}

/// One opaque, stopped bridge that still privately owns its exact session and
/// the fixed reason it stopped.
///
/// Constructed only by [`PreparedBridge::run`], after the listener, the accepted
/// turn, and the launch credential were dropped. The session is retained on
/// every returned stop, including a fatal `accept` failure, so the caller can
/// still attempt exactly one consuming self-revocation. It is not `Clone` and
/// has no `Debug`, no bearer accessor, and no raw session getter.
#[must_use = "the stopped bridge still owns the exact session; read stop_result() and optionally revoke once"]
pub(crate) struct QuiescentBridge {
    session: GatewaySession,
    stop_result: Result<(), BridgeServerError>,
}

impl QuiescentBridge {
    /// Copy the fixed reason this bridge stopped.
    ///
    /// `Ok(())` is launch cancellation (including the post-accept cancellation
    /// recheck); `Err(...)` is the one fatal serve-loop error. A turn-local
    /// failure never appears here. Reading the value neither consumes the
    /// session nor acknowledges any remote state.
    pub(crate) fn stop_result(&self) -> Result<(), BridgeServerError> {
        self.stop_result
    }

    /// Consume the quiescent value and attempt exactly one self-revocation.
    ///
    /// A fresh control cancellation and absolute deadline are supplied by the
    /// caller; they are not the launch cancellation or the per-turn deadline.
    /// One typed operation identifier is minted and parsed immediately before
    /// the single delegated [`GatewaySession::revoke`] call, which itself owns
    /// the session and drops its zeroizing bearer on every outcome.
    ///
    /// This is compile-only evidence in the offline slice: no test constructs a
    /// [`GatewaySession`], and nothing here is exercised at runtime. It is
    /// deliberately not called from `Drop`.
    pub(crate) async fn revoke(
        self,
        deadline: Instant,
        control: &BridgeCancellation,
    ) -> RevocationOutcome {
        let Self { session, .. } = self;
        let Ok(operation_id) = mint_revocation_operation() else {
            return RevocationOutcome::Unconfirmed;
        };
        let Ok(operation) = RevocationOperation::parse(operation_id.as_str()) else {
            return RevocationOutcome::Unconfirmed;
        };
        match session.revoke(operation, deadline, control.flag()).await {
            Ok(_acknowledgement) => RevocationOutcome::Acknowledged,
            Err(GatewayClientError::Refused(_)) => RevocationOutcome::Refused,
            Err(_) => RevocationOutcome::Unconfirmed,
        }
    }
}

/// Pair the exact owned value with the observed stop result without inspecting
/// either.
///
/// This is private and generic only so the offline pure test can prove that the
/// fatal `accept` outcome hands the sole owned session back instead of dropping
/// it. [`PreparedBridge::run`] uses this exact handoff; the test value needs no
/// bearer, terminal, or network because no [`GatewaySession`] is constructed.
fn retain_stop<T>(
    value: T,
    stop_result: Result<(), BridgeServerError>,
) -> (T, Result<(), BridgeServerError>) {
    (value, stop_result)
}

// ---------------------------------------------------------------------------
// Prepared bridge
// ---------------------------------------------------------------------------

/// One bound loopback listener, one fresh owned credential, and the exact
/// derived supervisor endpoint.
///
/// Deliberately implements neither `Debug` nor `Clone`: it owns a credential
/// and the only listener for this launch. Binding does not poll `accept`.
pub(crate) struct PreparedBridge {
    listener: TcpListener,
    secret: ProviderSecret,
    bound: SocketAddrV4,
    endpoint: String,
}

impl PreparedBridge {
    /// Bind the literal `127.0.0.1:0` under the current owning Tokio runtime.
    ///
    /// Reads the real assigned address back and refuses anything other than
    /// exactly `127.0.0.1` with a nonzero port. Mints exactly one fresh
    /// zeroizing [`ProviderSecret`] for this launch and derives the exact
    /// `http://127.0.0.1:<port>/v1` endpoint from the assigned port. No
    /// `accept` is polled, no session is required, and no upstream or
    /// supervisor work happens here.
    pub(crate) async fn bind() -> Result<Self, BridgeServerError> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| BridgeServerError::Bind)?;
        let SocketAddr::V4(bound) = listener.local_addr().map_err(|_| BridgeServerError::Bind)?
        else {
            return Err(BridgeServerError::Bind);
        };
        if *bound.ip() != Ipv4Addr::LOCALHOST || bound.port() == 0 {
            return Err(BridgeServerError::Bind);
        }
        let secret = mint_provider_secret().map_err(|_| BridgeServerError::Entropy)?;
        let endpoint = format!("{ENDPOINT_PREFIX}{}{ENDPOINT_PATH}", bound.port());
        Ok(Self {
            listener,
            secret,
            bound,
            endpoint,
        })
    }

    /// The exact nonzero ephemeral port the kernel assigned.
    pub(crate) const fn port(&self) -> u16 {
        self.bound.port()
    }

    /// The exact nonsecret supervisor allowlist endpoint.
    ///
    /// This is the only endpoint value a supervisor wiring may copy into
    /// `KELP_PROVIDER_BASE_URL`; it is derived from the assigned port and never
    /// from caller input.
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The one narrow borrow of the per-launch provider secret.
    ///
    /// The value is exactly 64 lowercase hex characters and exists only to be
    /// placed into the supervisor's fd-0 config frame. It must never be logged,
    /// displayed, persisted, or placed on a command line or in the child
    /// environment.
    pub(crate) fn provider_secret_hex(&self) -> &str {
        self.secret.expose_hex()
    }

    /// Consume the prepared listener and run the inline serve loop.
    ///
    /// Cancellation is observed before every `accept` with `select!` bias; one
    /// fresh connection is accepted at a time; cancellation is re-observed
    /// after `accept` and before service; the one accepted turn is serviced
    /// inline and is also raced against cancellation. After a completed turn
    /// the turn future and socket are dropped before the next `accept`, so
    /// turns are strictly serial and each uses a new connection. No per-request
    /// task is spawned; a failed turn is never re-dispatched, and only a fatal
    /// `accept` error stops the loop (after that single attempt).
    ///
    /// On every returned stop, including the fatal `accept` failure, this drops
    /// the listener and its queued backlog, the accepted turn and every body it
    /// owns, and the launch credential before returning the opaque
    /// [`QuiescentBridge`]. The exact session is always handed back together
    /// with the fixed stop reason, so the caller can still attempt exactly one
    /// consuming [`QuiescentBridge::revoke`] after a fatal stop. Dropping or
    /// aborting this future before it returns defeats that handoff: the session
    /// is dropped with the future, no revocation is attempted, and nothing is
    /// retried.
    pub(crate) async fn run(
        self,
        session: GatewaySession,
        cancel: &BridgeCancellation,
    ) -> QuiescentBridge {
        let stop_result = {
            let mut service = LiveService { session: &session };
            self.drive(cancel, &mut service).await
        };
        // The service borrow is confined to the block above, so the exact
        // session can move into the result even when the loop stopped fatally.
        let (session, stop_result) = retain_stop(session, stop_result);
        QuiescentBridge {
            session,
            stop_result,
        }
    }

    /// The module-private engine shared by [`PreparedBridge::run`] and the
    /// synthetic tests.
    ///
    /// Listener and credential are dropped on every return path, including the
    /// fatal `accept` error, before the result reaches the caller.
    async fn drive<S: ConnectionService>(
        self,
        cancel: &BridgeCancellation,
        service: &mut S,
    ) -> Result<(), BridgeServerError> {
        let Self {
            listener,
            secret,
            bound,
            endpoint,
        } = self;
        let outcome = serve_until_stopped(&listener, bound, &secret, cancel, service).await;
        // Explicit, ordered teardown before any result is observable.
        drop(endpoint);
        drop(secret);
        drop(listener);
        outcome
    }
}

// ---------------------------------------------------------------------------
// Serve engine
// ---------------------------------------------------------------------------

/// The one accepted connection service for one launch.
trait ConnectionService {
    /// Service exactly one already-accepted stream inline.
    ///
    /// Called once per accepted connection. The turn's failure is absorbed:
    /// one bad turn closes that connection, the loop then accepts the next
    /// fresh connection, and nothing on the failed connection is retried. The
    /// future is dropped if cancellation wins.
    async fn serve(
        &mut self,
        stream: TcpStream,
        bound: SocketAddrV4,
        secret: &ProviderSecret,
        cancel: &BridgeCancellation,
    );
}

/// The reviewed connection handler as the launch service.
struct LiveService<'a> {
    session: &'a GatewaySession,
}

impl ConnectionService for LiveService<'_> {
    async fn serve(
        &mut self,
        stream: TcpStream,
        bound: SocketAddrV4,
        secret: &ProviderSecret,
        cancel: &BridgeCancellation,
    ) {
        // The fixed, content-free handler error is turn-local by design.
        let _ = serve_connection(stream, bound, secret, self.session, cancel).await;
    }
}

/// One `accept` source. The production implementation is [`TcpListener`]; the
/// trait exists so the accept failure and post-accept cancellation paths can be
/// exercised deterministically without a real listener.
trait Accept {
    async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)>;
}

impl Accept for TcpListener {
    async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        TcpListener::accept(self).await
    }
}

/// Accept and service fresh connections serially until cancellation.
///
/// * Cancellation is observed before every `accept`, both as a level check and
///   through a biased `select!` that gives it priority over a ready `accept`.
/// * Exactly one `accept` is polled at a time. A failure returns
///   [`BridgeServerError::Accept`] after that attempt and is not retried.
/// * Cancellation is re-observed after `accept` and before any service, so a
///   level that arrived while `accept` completed drops the fresh stream
///   unserved.
/// * The one service future is biased-raced against cancellation, so a later
///   cancel (or dropping the caller's future entirely) drops the accepted turn.
/// * After the future completes or is dropped, the turn future, every body it
///   owns, and the accepted socket are dropped before the next `accept` is
///   polled. The same connection and upstream request are never re-dispatched;
///   the next connection is a new one.
async fn serve_until_stopped<A: Accept, S: ConnectionService>(
    acceptor: &A,
    bound: SocketAddrV4,
    secret: &ProviderSecret,
    cancel: &BridgeCancellation,
    service: &mut S,
) -> Result<(), BridgeServerError> {
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }

        let accepted = tokio::select! {
            biased;
            () = cancel.wait() => return Ok(()),
            accepted = acceptor.accept() => accepted,
        };

        let stream = match accepted {
            Ok((stream, _peer)) => stream,
            Err(_) => return Err(BridgeServerError::Accept),
        };

        if cancel.is_cancelled() {
            drop(stream);
            return Ok(());
        }

        // One inline turn. The future owns the accepted socket; dropping it at
        // the end of this block drops the socket before the next `accept`.
        {
            let turn = service.serve(stream, bound, secret, cancel);
            tokio::pin!(turn);
            tokio::select! {
                biased;
                () = cancel.wait() => {}
                () = &mut turn => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Notify;

    use super::*;

    /// Set by the documented bubblewrap harness. Merely setting it is not
    /// enough: the filesystem and interface checks must also pass.
    const NETNS_ENV: &str = "KELP_QUALIFICATION_NETNS";
    const REQUIRE_ENV: &str = "KELP_QUALIFICATION_REQUIRE_NETNS";

    /// The exact test gate used by the reviewed loopback listener: a fresh
    /// network namespace with only `lo`, no `/home`, and no `/run`.
    fn loopback_test_gate() -> bool {
        let isolated = std::env::var_os(NETNS_ENV).as_deref() == Some(OsStr::new("1"))
            && !Path::new("/home").exists()
            && !Path::new("/run").exists()
            && only_loopback_interface();
        if !isolated && std::env::var_os(REQUIRE_ENV).as_deref() == Some(OsStr::new("1")) {
            panic!(
                "refusing loopback socket test: {REQUIRE_ENV}=1 but the process is not in the \
                 fresh loopback-only network namespace (need {NETNS_ENV}=1, absent /home and \
                 /run, only `lo`)"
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

    macro_rules! require_loopback {
        () => {
            if !loopback_test_gate() {
                eprintln!(
                    "skipping loopback socket test: run the documented bubblewrap harness with \
                     {NETNS_ENV}=1 for an isolated network namespace"
                );
                return;
            }
        };
    }

    fn loopback(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    async fn connect(port: u16) -> TcpStream {
        tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(loopback(port)))
            .await
            .expect("connect call timed out")
            .expect("connect to loopback listener")
    }

    /// Assert the peer observed an orderly close or a reset, without claiming
    /// which one.
    async fn assert_closed(stream: &mut TcpStream) {
        let mut scratch = [0u8; 1];
        match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut scratch)).await {
            Ok(Ok(0)) => {}
            Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionReset => {}
            other => panic!("expected the accepted turn to be closed, got {other:?}"),
        }
    }

    async fn assert_no_bytes(stream: &mut TcpStream) {
        let mut scratch = [0u8; 1];
        match tokio::time::timeout(Duration::from_millis(150), stream.read(&mut scratch)).await {
            Err(_) => {}
            Ok(Ok(0)) => panic!("connection closed before it should have been serviced"),
            Ok(other) => panic!("unexpected bytes before service: {other:?}"),
        }
    }

    async fn assert_refused(port: u16) {
        match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(loopback(port))).await
        {
            Ok(Ok(_)) => panic!("listener still accepted a connection after stop"),
            Ok(Err(_)) => {}
            Err(_) => panic!("connect after stop did not resolve"),
        }
    }

    fn hex_is_canonical_lowercase(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// A service that records calls and drops the turn immediately.
    #[derive(Default)]
    struct CountingService {
        calls: usize,
    }

    impl ConnectionService for CountingService {
        async fn serve(
            &mut self,
            stream: TcpStream,
            _bound: SocketAddrV4,
            _secret: &ProviderSecret,
            _cancel: &BridgeCancellation,
        ) {
            self.calls += 1;
            drop(stream);
        }
    }

    /// A service that reads four bytes, answers, and then holds the turn until
    /// cancellation.
    #[derive(Default)]
    struct HoldService {
        calls: usize,
        peer_port: Option<u16>,
    }

    impl ConnectionService for HoldService {
        async fn serve(
            &mut self,
            mut stream: TcpStream,
            _bound: SocketAddrV4,
            _secret: &ProviderSecret,
            cancel: &BridgeCancellation,
        ) {
            self.calls += 1;
            self.peer_port = stream.peer_addr().ok().map(|address| address.port());
            let mut request = [0u8; 4];
            stream.read_exact(&mut request).await.expect("read request");
            assert_eq!(&request, b"PING");
            stream.write_all(b"PONG").await.expect("write response");
            cancel.wait().await;
        }
    }

    /// A service whose future is dropped only when cancellation (or the caller
    /// dropping its own future) tears the turn down.
    struct PendingService {
        calls: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        entered: Arc<Notify>,
    }

    struct DropSpy(Arc<AtomicBool>);

    impl Drop for DropSpy {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl ConnectionService for PendingService {
        async fn serve(
            &mut self,
            mut stream: TcpStream,
            _bound: SocketAddrV4,
            _secret: &ProviderSecret,
            _cancel: &BridgeCancellation,
        ) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _spy = DropSpy(self.dropped.clone());
            let mut scratch = [0u8; 1];
            let _ = stream.read(&mut scratch).await;
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
    }

    /// A service that always fails the one accepted turn after one byte.
    #[derive(Default)]
    struct FailingService {
        calls: usize,
    }

    impl ConnectionService for FailingService {
        async fn serve(
            &mut self,
            mut stream: TcpStream,
            _bound: SocketAddrV4,
            _secret: &ProviderSecret,
            _cancel: &BridgeCancellation,
        ) {
            self.calls += 1;
            let mut scratch = [0u8; 1];
            let _ = stream.read(&mut scratch).await;
        }
    }

    /// A serial echo service: answers exactly one `PING` on each freshly
    /// accepted connection with `PONG`, then drops that connection so the
    /// inline loop can accept the next one. It records the peer port and the
    /// identity (address only, never bytes) of the credential it was handed.
    #[derive(Default)]
    struct SequentialService {
        calls: usize,
        peer_ports: Vec<u16>,
        secret_addresses: Vec<usize>,
    }

    impl ConnectionService for SequentialService {
        async fn serve(
            &mut self,
            mut stream: TcpStream,
            _bound: SocketAddrV4,
            secret: &ProviderSecret,
            _cancel: &BridgeCancellation,
        ) {
            self.calls += 1;
            self.peer_ports
                .push(stream.peer_addr().expect("peer address").port());
            self.secret_addresses
                .push(secret as *const ProviderSecret as usize);
            let mut request = [0u8; 4];
            stream.read_exact(&mut request).await.expect("read request");
            assert_eq!(&request, b"PING");
            stream.write_all(b"PONG").await.expect("write response");
        }
    }

    /// A service that fails its first accepted turn (no response, stream
    /// closed) and then serves later fresh connections normally. It records
    /// the same peer/credential observations as [`SequentialService`].
    #[derive(Default)]
    struct FailOnceService {
        calls: usize,
        peer_ports: Vec<u16>,
        secret_addresses: Vec<usize>,
    }

    impl ConnectionService for FailOnceService {
        async fn serve(
            &mut self,
            mut stream: TcpStream,
            _bound: SocketAddrV4,
            secret: &ProviderSecret,
            _cancel: &BridgeCancellation,
        ) {
            self.calls += 1;
            self.peer_ports
                .push(stream.peer_addr().expect("peer address").port());
            self.secret_addresses
                .push(secret as *const ProviderSecret as usize);
            if self.calls == 1 {
                // Turn-local failure: consume whatever the peer sent, answer
                // nothing, and drop only this accepted stream. Nothing is
                // retried on it.
                let mut scratch = [0u8; 1];
                let _ = stream.read(&mut scratch).await;
                return;
            }
            let mut request = [0u8; 4];
            stream.read_exact(&mut request).await.expect("read request");
            assert_eq!(&request, b"PING");
            stream.write_all(b"PONG").await.expect("write response");
        }
    }

    /// An `accept` source that fails immediately and records attempts.
    #[derive(Default)]
    struct FailingAccept {
        attempts: AtomicUsize,
    }

    impl Accept for FailingAccept {
        async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::from(io::ErrorKind::Other))
        }
    }

    /// An `accept` source that cancels once, inside the accept call, and then
    /// returns a real already-established stream. This deterministically lands
    /// in the post-accept/pre-service recheck rather than the pre-accept bias.
    struct CancelOnAccept {
        cancel: Arc<BridgeCancellation>,
        stream: Mutex<Option<TcpStream>>,
        peer: SocketAddr,
        attempts: AtomicUsize,
    }

    impl Accept for CancelOnAccept {
        async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.cancel.request_cancel();
            let stream = self
                .stream
                .lock()
                .expect("stream slot")
                .take()
                .expect("one pre-established stream");
            Ok((stream, self.peer))
        }
    }

    // -- exact bind, endpoint, and per-launch credential -------------------

    #[tokio::test]
    async fn bind_is_exact_loopback_nonzero_and_derives_the_launch_endpoint() {
        require_loopback!();

        let first = PreparedBridge::bind().await.expect("bind first listener");
        let second = PreparedBridge::bind().await.expect("bind second listener");

        assert_ne!(first.port(), 0);
        assert_ne!(second.port(), 0);
        assert_ne!(first.port(), second.port());
        assert_eq!(
            first.endpoint(),
            format!("http://127.0.0.1:{}/v1", first.port())
        );
        assert_eq!(
            second.endpoint(),
            format!("http://127.0.0.1:{}/v1", second.port())
        );
        assert_ne!(first.endpoint(), second.endpoint());

        assert!(hex_is_canonical_lowercase(first.provider_secret_hex()));
        assert!(hex_is_canonical_lowercase(second.provider_secret_hex()));
        assert!(
            first.provider_secret_hex() != second.provider_secret_hex(),
            "each launch must mint a distinct provider secret"
        );

        // The bound port really is the local listener: the TCP handshake
        // completes before any `accept` is polled.
        let mut client = connect(first.port()).await;
        assert_no_bytes(&mut client).await;

        drop(first);
        assert_closed(&mut client).await;

        let second_port = second.port();
        drop(second);
        assert_refused(second_port).await;
    }

    #[tokio::test]
    async fn queued_backlog_is_not_an_authorization() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();
        let mut client = connect(port).await;

        // The kernel completed the handshake into the backlog, but no `accept`
        // has been polled and the connection is not serviceable.
        assert_no_bytes(&mut client).await;

        drop(bridge);
        assert_closed(&mut client).await;
        assert_refused(port).await;
    }

    // -- cancellation before / during accept --------------------------------

    #[tokio::test]
    async fn cancel_before_drive_accepts_nothing_and_closes_the_listener() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();
        let mut client = connect(port).await;

        let cancel = BridgeCancellation::new();
        cancel.request_cancel();
        let mut service = CountingService::default();

        let outcome = bridge.drive(&cancel, &mut service).await;
        assert_eq!(outcome, Ok(()));
        assert_eq!(service.calls, 0);

        assert_closed(&mut client).await;
        assert_refused(port).await;
    }

    #[tokio::test]
    async fn cancel_during_pending_accept_drops_the_accept_and_listener() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();
        let cancel = Arc::new(BridgeCancellation::new());
        let worker_cancel = Arc::clone(&cancel);

        let worker = tokio::spawn(async move {
            let mut service = CountingService::default();
            let outcome = bridge.drive(worker_cancel.as_ref(), &mut service).await;
            (outcome, service.calls)
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.request_cancel();

        let (outcome, calls) = worker.await.expect("join accept worker");
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls, 0);
        assert_refused(port).await;
    }

    #[tokio::test]
    async fn post_accept_cancel_drops_the_turn_before_service() {
        require_loopback!();

        let helper = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind helper listener");
        let port = helper.local_addr().expect("helper address").port();
        let client_task = tokio::spawn(async move { connect(port).await });
        let (stream, peer) = helper.accept().await.expect("accept helper stream");
        let mut client = client_task.await.expect("join client");

        let cancel = Arc::new(BridgeCancellation::new());
        let acceptor = CancelOnAccept {
            cancel: Arc::clone(&cancel),
            stream: Mutex::new(Some(stream)),
            peer,
            attempts: AtomicUsize::new(0),
        };
        let secret = mint_provider_secret().expect("mint secret");
        let bound = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let mut service = CountingService::default();

        let outcome =
            serve_until_stopped(&acceptor, bound, &secret, cancel.as_ref(), &mut service).await;
        assert_eq!(outcome, Ok(()));
        assert_eq!(acceptor.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(service.calls, 0);
        assert!(cancel.is_cancelled());

        assert_closed(&mut client).await;
    }

    // -- one attempt, one turn, no retry ------------------------------------

    #[tokio::test]
    async fn fatal_accept_failure_fails_closed_after_exactly_one_attempt() {
        let cancel = BridgeCancellation::new();
        let acceptor = FailingAccept::default();
        let secret = mint_provider_secret().expect("mint secret");
        let bound = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        let mut service = CountingService::default();

        let outcome = serve_until_stopped(&acceptor, bound, &secret, &cancel, &mut service).await;
        assert_eq!(outcome, Err(BridgeServerError::Accept));
        assert_eq!(acceptor.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(service.calls, 0);
    }

    /// The fatal stop must hand the exact owned session back to the caller.
    ///
    /// The offline slice cannot construct a [`GatewaySession`], so this
    /// exercises the same private, generic handoff that [`PreparedBridge::run`]
    /// uses. Under the old `outcome?` shape the fatal arm returned only the
    /// fixed error and dropped the sole owned value.
    #[test]
    fn fatal_stop_retains_the_sole_session_for_one_shot_revocation() {
        let owned = String::from("sole-session");
        let (retained, stop_result) = retain_stop(owned, Err(BridgeServerError::Accept));
        assert_eq!(stop_result, Err(BridgeServerError::Accept));
        assert_eq!(retained, "sole-session");

        let (retained, stop_result) = retain_stop(String::from("sole-session"), Ok(()));
        assert_eq!(stop_result, Ok(()));
        assert_eq!(retained, "sole-session");
    }

    /// Compile-time shape assertion: [`PreparedBridge::run`] must return the
    /// opaque stop owner directly, never `Result<QuiescentBridge, _>`. The old
    /// `outcome?` signature fails this function without ever constructing a
    /// session or a fake bearer.
    #[allow(dead_code)]
    async fn run_must_return_stop_ownership(
        bridge: PreparedBridge,
        session: GatewaySession,
        cancel: &BridgeCancellation,
    ) -> QuiescentBridge {
        bridge.run(session, cancel).await
    }

    #[tokio::test]
    async fn a_failed_turn_closes_only_that_connection() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();

        let cancel = Arc::new(BridgeCancellation::new());
        let worker_cancel = Arc::clone(&cancel);
        let worker = tokio::spawn(async move {
            let mut service = FailingService::default();
            let outcome = bridge.drive(worker_cancel.as_ref(), &mut service).await;
            (outcome, service.calls)
        });

        let mut client = connect(port).await;
        client.write_all(b"X").await.expect("write one byte");
        assert_closed(&mut client).await;

        // The failed turn does not retire the listener: the loop is waiting
        // for another fresh connection until launch cancellation.
        cancel.request_cancel();
        let (outcome, calls) = worker.await.expect("join serve worker");
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls, 1);
        assert_refused(port).await;
    }

    // -- synthetic bytes, disconnect, and concurrency -----------------------

    #[tokio::test]
    async fn synthetic_bytes_are_served_and_disconnect_ends_the_turn() {
        require_loopback!();

        struct EchoService {
            calls: usize,
            saw_disconnect: bool,
        }

        impl ConnectionService for EchoService {
            async fn serve(
                &mut self,
                mut stream: TcpStream,
                _bound: SocketAddrV4,
                _secret: &ProviderSecret,
                _cancel: &BridgeCancellation,
            ) {
                self.calls += 1;
                let mut request = [0u8; 4];
                stream.read_exact(&mut request).await.expect("read request");
                assert_eq!(&request, b"PING");
                stream.write_all(b"PONG").await.expect("write response");
                let mut tail = [0u8; 1];
                self.saw_disconnect = stream.read(&mut tail).await.expect("read tail") == 0;
            }
        }

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();

        let cancel = Arc::new(BridgeCancellation::new());
        let worker_cancel = Arc::clone(&cancel);
        let worker = tokio::spawn(async move {
            let mut service = EchoService {
                calls: 0,
                saw_disconnect: false,
            };
            let outcome = bridge.drive(worker_cancel.as_ref(), &mut service).await;
            (outcome, service.calls, service.saw_disconnect)
        });

        let mut client = connect(port).await;
        client.write_all(b"PING").await.expect("write request");
        client.shutdown().await.expect("half-close write side");

        let mut response = [0u8; 4];
        client
            .read_exact(&mut response)
            .await
            .expect("read response");
        assert_eq!(&response, b"PONG");
        assert_closed(&mut client).await;

        // The disconnect ended only this turn; the loop keeps the listener
        // live until the launch cancellation stops it.
        cancel.request_cancel();
        let (outcome, calls, saw_disconnect) = worker.await.expect("join serve worker");
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls, 1);
        assert!(saw_disconnect);
        assert_refused(port).await;
    }

    #[tokio::test]
    async fn one_active_turn_leaves_the_second_connection_unserviced() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();

        let mut first = connect(port).await;
        let first_port = first.local_addr().expect("first local address").port();
        let mut second = connect(port).await;
        first.write_all(b"PING").await.expect("write first request");
        second
            .write_all(b"PING")
            .await
            .expect("write second request");

        let cancel = Arc::new(BridgeCancellation::new());
        let worker_cancel = Arc::clone(&cancel);
        let worker = tokio::spawn(async move {
            let mut service = HoldService::default();
            let outcome = bridge.drive(worker_cancel.as_ref(), &mut service).await;
            (outcome, service.calls, service.peer_port)
        });

        let mut response = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), first.read_exact(&mut response))
            .await
            .expect("first turn response timeout")
            .expect("read first response");
        assert_eq!(&response, b"PONG");

        // The second connection completed its handshake but there is no second
        // accept while the first turn is live.
        assert_no_bytes(&mut second).await;

        cancel.request_cancel();
        let (outcome, calls, peer_port) = worker.await.expect("join serve worker");
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls, 1);
        assert_eq!(peer_port, Some(first_port));

        assert_closed(&mut first).await;
        assert_closed(&mut second).await;
        assert_refused(port).await;
    }

    // -- serial fresh connections on one listener and credential ------------

    #[tokio::test]
    async fn two_fresh_connections_are_served_serially_on_the_same_listener() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();
        let cancel = Arc::new(BridgeCancellation::new());
        let worker_cancel = Arc::clone(&cancel);
        let worker = tokio::spawn(async move {
            let mut service = SequentialService::default();
            let outcome = bridge.drive(worker_cancel.as_ref(), &mut service).await;
            (
                outcome,
                service.calls,
                service.peer_ports,
                service.secret_addresses,
            )
        });

        let mut first = connect(port).await;
        let first_port = first.local_addr().expect("first local address").port();
        first.write_all(b"PING").await.expect("write first request");
        let mut response = [0u8; 4];
        first
            .read_exact(&mut response)
            .await
            .expect("read first response");
        assert_eq!(&response, b"PONG");
        // The first accepted connection is fully closed, and only then does
        // the test open the second fresh socket.
        assert_closed(&mut first).await;

        let mut second = connect(port).await;
        let second_port = second.local_addr().expect("second local address").port();
        assert_ne!(first_port, second_port);
        second
            .write_all(b"PING")
            .await
            .expect("write second request");
        second
            .read_exact(&mut response)
            .await
            .expect("read second response");
        assert_eq!(&response, b"PONG");
        assert_closed(&mut second).await;

        cancel.request_cancel();
        let (outcome, calls, peer_ports, secret_addresses) =
            worker.await.expect("join sequential worker");
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls, 2);
        assert_eq!(peer_ports, vec![first_port, second_port]);
        assert_eq!(
            secret_addresses.first(),
            secret_addresses.get(1),
            "both turns must be served under the one launch credential"
        );
        assert_refused(port).await;
    }

    #[tokio::test]
    async fn failed_first_turn_keeps_listener_and_credential_for_a_second_turn() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();
        let secret = bridge.provider_secret_hex().to_owned();
        assert!(hex_is_canonical_lowercase(&secret));

        let cancel = Arc::new(BridgeCancellation::new());
        let worker_cancel = Arc::clone(&cancel);
        let worker = tokio::spawn(async move {
            let mut service = FailOnceService::default();
            let outcome = bridge.drive(worker_cancel.as_ref(), &mut service).await;
            (
                outcome,
                service.calls,
                service.peer_ports,
                service.secret_addresses,
            )
        });

        // First fresh connection: a failed turn closes only this stream and
        // produces no response bytes.
        let mut failed = connect(port).await;
        failed
            .write_all(b"X")
            .await
            .expect("write failed-turn request");
        assert_closed(&mut failed).await;

        // Second fresh connection, same listener and same credential: a normal
        // turn still succeeds after the earlier failure.
        let mut good = connect(port).await;
        good.write_all(b"PING").await.expect("write second request");
        let mut response = [0u8; 4];
        good.read_exact(&mut response)
            .await
            .expect("read second response");
        assert_eq!(&response, b"PONG");
        assert_closed(&mut good).await;

        cancel.request_cancel();
        let (outcome, calls, peer_ports, secret_addresses) =
            worker.await.expect("join fail-once worker");
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls, 2);
        assert_eq!(peer_ports.len(), 2);
        assert_ne!(peer_ports[0], peer_ports[1]);
        assert_eq!(
            secret_addresses.first(),
            secret_addresses.get(1),
            "the failed and successful turns must share the one launch credential"
        );
        assert_refused(port).await;
    }

    // -- dropping the future ------------------------------------------------

    #[tokio::test]
    async fn dropping_the_drive_future_closes_listener_and_accepted_turn() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();
        let mut client = connect(port).await;
        client.write_all(b"X").await.expect("write one byte");

        let call = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(Notify::new());
        let worker_entered = Arc::clone(&entered);
        let service = PendingService {
            calls: Arc::clone(&call),
            dropped: Arc::clone(&dropped),
            entered,
        };
        let cancel = Arc::new(BridgeCancellation::new());
        let worker_cancel = Arc::clone(&cancel);

        let worker = tokio::spawn(async move {
            let mut service = service;
            bridge.drive(worker_cancel.as_ref(), &mut service).await
        });

        // Wait until the accepted turn is actually pending, then abort the
        // whole run future exactly as an owning runtime quit would.
        tokio::time::timeout(Duration::from_secs(2), worker_entered.notified())
            .await
            .expect("the accepted turn never started");
        worker.abort();
        let outcome = worker.await;
        assert!(outcome.is_err(), "aborted worker should not complete");
        assert_eq!(call.load(Ordering::SeqCst), 1);
        assert!(
            dropped.load(Ordering::SeqCst),
            "the accepted turn future must be dropped with the run future"
        );

        assert_closed(&mut client).await;
        assert_refused(port).await;
    }

    #[tokio::test]
    async fn cancellation_drops_a_pending_turn_body() {
        require_loopback!();

        let bridge = PreparedBridge::bind().await.expect("bind listener");
        let port = bridge.port();
        let mut client = connect(port).await;
        client.write_all(b"X").await.expect("write one byte");

        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(Notify::new());
        let worker_entered = Arc::clone(&entered);
        let mut service = PendingService {
            calls: Arc::clone(&calls),
            dropped: Arc::clone(&dropped),
            entered,
        };

        let worker_cancel = Arc::clone(&cancel);
        let worker =
            tokio::spawn(async move { bridge.drive(worker_cancel.as_ref(), &mut service).await });

        tokio::time::timeout(Duration::from_secs(2), worker_entered.notified())
            .await
            .expect("the accepted turn never started");
        cancel.request_cancel();
        let outcome = worker.await.expect("join serve worker");

        assert_eq!(outcome, Ok(()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(dropped.load(Ordering::SeqCst));
        assert_closed(&mut client).await;
        assert_refused(port).await;
    }

    // -- fixed error surface ------------------------------------------------

    #[test]
    fn server_and_revocation_codes_are_fixed_and_payload_free() {
        assert_eq!(BridgeServerError::Bind.code(), "bridge_bind");
        assert_eq!(BridgeServerError::Entropy.code(), "bridge_entropy");
        assert_eq!(BridgeServerError::Accept.code(), "bridge_accept");
        assert_eq!(
            format!("{:?}", BridgeServerError::Accept),
            "BridgeServerError(bridge_accept)"
        );
        assert_eq!(
            RevocationOutcome::Acknowledged.code(),
            "revocation_acknowledged"
        );
        assert_eq!(RevocationOutcome::Refused.code(), "revocation_refused");
        assert_eq!(
            RevocationOutcome::Unconfirmed.code(),
            "revocation_unconfirmed"
        );
        assert_eq!(
            format!("{:?}", RevocationOutcome::Unconfirmed),
            "RevocationOutcome(revocation_unconfirmed)"
        );
    }
}
