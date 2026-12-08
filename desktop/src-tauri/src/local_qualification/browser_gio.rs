#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![forbid(unsafe_code)]
//! Linux native default-browser hand-off for the qualified sign-in attempt.
//!
//! This module is deliberately **not** declared by the product module shim
//! (`local_qualification/mod.rs`); nothing links it. It is the separately
//! reviewed implementation of the async [`BrowserOpener`] seam in
//! `native_signin`: one system-browser launch through the cached GIO
//! [`gio::AppInfo::launch_default_for_uri_async`] entry point, and nothing
//! else. It adds no IPC command, no view, no persisted state and no product
//! caller.
//!
//! # One owning URL move
//!
//! [`GioBrowserOpener`] receives the non-`Clone`, non-`Debug`
//! [`AuthorizationUrl`] by value. It moves the value into the one-shot idle
//! source that performs the hand-off, and passes only [`AuthorizationUrl::as_str`]
//! to GIO at the dispatch point. The typed value is consumed exactly once and
//! dropped on the context thread after the GIO call has copied the URI into its
//! own operation; no Rust copy, log, persistence, retry or alternate URL
//! exists. GIO's necessary transfer of that URI to the OS handler is not a
//! credential IPC channel of this module.
//!
//! # Borrowed application context, no owned loop or thread
//!
//! [`GioBrowserOpener::new`] takes the already-running application GTK
//! [`glib::MainContext`] supplied by the future owner. This module never
//! creates a production context, `MainLoop`, Rust thread, `JoinHandle`,
//! Tokio task, `spawn_blocking` job or GLib `invoke`: a caller may poll the
//! returned future from any async executor, and that executor never drives GTK.
//!
//! Exactly one named one-shot idle [`glib::Source`] is attached to that explicit
//! context. The idle callback observes, in this order, the local stop flag, the
//! caller's one-way attempt cancellation level, the shared GIO cancellation
//! state, the absolute deadline and whether the Tokio result receiver is still
//! live. Any of those refuses the dispatch: the pending source returns at once,
//! the URL is dropped on the owning context thread and the platform handler is
//! never reached. Exactly one dispatch is possible because the source is
//! one-shot and its closure slot is consumed on first entry.
//!
//! Inside that callback the dispatch runs under a scoped thread default for the
//! same explicit context, so GIO's `ref_thread_default()` resolves to the
//! application context and its asynchronous completion is delivered back to the
//! context the application already iterates. The callback never polls GTK from
//! an executor thread and never calls `MainContext::invoke`, whose closure may
//! run on the invoking caller.
//!
//! # Cancellation, ownership and process semantics
//!
//! An armed [`HandoffGuard`] owns the attached source. If the outer future is
//! dropped, or the caller's cancellation level or the absolute deadline wins
//! the race, the guard sets the local stop flag, explicitly destroys the
//! pending source with [`glib::Source::destroy`] (not merely unref, loop quit or
//! context release), and cancels the shared [`gio::Cancellable`]. Destroying
//! the source drops its closure and therefore the single pending URL; the
//! source closure never captures the guard, so no reference cycle retains the
//! URL. On a known completion the guard is disarmed before it is dropped. This
//! module starts no child process and leaves no browser Rust work behind.
//!
//! Once the URL has actually reached the OS handler, this module makes no claim
//! to retract the user's browser navigation or any process the desktop started:
//! that hand-off is irreversible, and there is no child for this module to kill
//! or reap. A GIO error is collapsed to the fixed [`OpenFailure`] class without
//! formatting its OS error. No caller-supplied browser, extra argument,
//! environment-selected endpoint, portal API or shell command exists.
//!
//! # Limits
//!
//! This is not a portal/XdgDesktopPortal integration and does not select a
//! browser. It does not verify that a handler exists before the launch; an
//! absent handler is a fixed asynchronous [`OpenFailure`]. The private GUI
//! integration still owns the explicit user gesture, the real app runtime, the
//! application main context and the production call site.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gio::glib;
use gio::prelude::*;
use qualification_attempt::AuthorizationUrl;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::local_qualification::bridge_upstream::BridgeCancellation;
use crate::local_qualification::native_signin::{BrowserOpener, OpenFailure};

/// Private name attached to the one-shot idle source for diagnostics only.
const IDLE_SOURCE_NAME: &str = "kelp-browser-handoff";

/// The one fixed result carried over the Tokio oneshot.
type HandoffResult = Result<(), OpenFailure>;

/// Fixed completion callback handed to an injectable dispatcher.
type Completion = Box<dyn FnOnce(HandoffResult) + Send + 'static>;

// ---------------------------------------------------------------------------
// Injectable dispatch seam
// ---------------------------------------------------------------------------

/// The single GIO dispatch point, kept behind a private trait so the hand-off
/// scheduling can be exercised without a desktop, a browser or a real URI
/// launch.
trait UriDispatch {
    /// Start the platform launch for `uri`, reporting only the fixed
    /// [`OpenFailure`] class on completion.
    fn dispatch(&mut self, uri: &str, cancellable: &gio::Cancellable, complete: Completion);
}

/// The production dispatch: the cached GIO default-URI launch.
struct SystemBrowserDispatch;

impl UriDispatch for SystemBrowserDispatch {
    fn dispatch(&mut self, uri: &str, cancellable: &gio::Cancellable, complete: Completion) {
        gio::AppInfo::launch_default_for_uri_async(
            uri,
            None::<&gio::AppLaunchContext>,
            Some(cancellable),
            // The GIO error value is deliberately discarded without
            // formatting, so no OS error text can reach a caller.
            move |result| complete(result.map_err(|_| OpenFailure)),
        );
    }
}

/// The production async [`BrowserOpener`] implementation.
///
/// One value performs at most one hand-off. It holds only the application
/// context supplied by its owner; the URL lives only in the call future and
/// the one-shot idle source.
pub(crate) struct GioBrowserOpener {
    context: glib::MainContext,
}

impl GioBrowserOpener {
    /// Wrap the exact already-running application GTK main context.
    ///
    /// The caller must keep iterating this context for the hand-off and for
    /// GIO's asynchronous completion. This constructor creates no context,
    /// main loop or thread.
    pub(crate) fn new(context: glib::MainContext) -> Self {
        Self { context }
    }
}

impl BrowserOpener for GioBrowserOpener {
    async fn open_authorization_url(
        &mut self,
        url: AuthorizationUrl,
        deadline: Instant,
        cancel: Arc<BridgeCancellation>,
    ) -> Result<(), OpenFailure> {
        open_with_dispatch(
            self.context.clone(),
            url,
            deadline,
            cancel,
            SystemBrowserDispatch,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// One consumed pending value
// ---------------------------------------------------------------------------

/// One typed URI value consumed exactly once by the idle source.
///
/// Production uses the non-`Clone`, non-`Debug` [`AuthorizationUrl`]. The
/// private tests use a non-`Clone` drop-observing sentinel to prove that
/// destroying the source releases the pending value synchronously.
trait PendingUrl {
    /// The URI string passed to GIO at the dispatch point.
    fn uri(&self) -> &str;
}

impl PendingUrl for AuthorizationUrl {
    fn uri(&self) -> &str {
        self.as_str()
    }
}

// ---------------------------------------------------------------------------
// Owned stop guard
// ---------------------------------------------------------------------------

/// The armed owner of one pending hand-off.
///
/// While armed it owns the attached one-shot source, the shared GIO
/// cancellable and the local stop flag. Dropping an armed guard (outer future
/// drop, cancellation or deadline) sets the flag, destroys the source so its
/// closure releases the pending URL, and cancels GIO. A known completion
/// disarms the guard so a finished operation is not signalled again.
struct HandoffGuard {
    source: Option<glib::Source>,
    cancellable: gio::Cancellable,
    stopped: Arc<AtomicBool>,
    armed: bool,
}

impl HandoffGuard {
    fn arm(source: glib::Source, cancellable: gio::Cancellable, stopped: Arc<AtomicBool>) -> Self {
        Self {
            source: Some(source),
            cancellable,
            stopped,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.source.take();
    }
}

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        // Set the flag before destroying the source so a callback already
        // running on the context observes the stop before it dispatches.
        self.stopped.store(true, Ordering::Release);
        if let Some(source) = self.source.take() {
            // Explicit destruction, not just dropping the handle: this removes
            // the pending source from the context and releases its closure and
            // the one pending URL.
            source.destroy();
        }
        // Also wakes an already dispatched GIO operation.
        self.cancellable.cancel();
    }
}

/// The exact pre-dispatch gate, evaluated on the owning context thread:
/// local stop first, then the caller's cancellation level, the shared GIO
/// cancellation state, the strictly future absolute deadline and the live
/// result receiver.
fn handoff_allowed(
    stopped: &AtomicBool,
    cancel: &BridgeCancellation,
    cancellable: &gio::Cancellable,
    deadline: Instant,
    receiver_closed: bool,
) -> bool {
    !stopped.load(Ordering::Acquire)
        && !cancel.is_cancelled()
        && !cancellable.is_cancelled()
        && Instant::now() < deadline
        && !receiver_closed
}

/// The named one-shot idle source attached to the explicit application context.
fn handoff_source<U, D>(
    context: glib::MainContext,
    cancellable: gio::Cancellable,
    stopped: Arc<AtomicBool>,
    cancel: Arc<BridgeCancellation>,
    deadline: Instant,
    pending: Option<(U, oneshot::Sender<HandoffResult>, D)>,
) -> glib::Source
where
    U: PendingUrl + Send + 'static,
    D: UriDispatch + Send + 'static,
{
    let mut slot = pending;
    glib::idle_source_new(
        Some(IDLE_SOURCE_NAME),
        glib::Priority::DEFAULT_IDLE,
        move || {
            let Some((url, tx, mut dispatch)) = slot.take() else {
                return glib::ControlFlow::Break;
            };

            if !handoff_allowed(&stopped, &cancel, &cancellable, deadline, tx.is_closed()) {
                // Canceled, expired or abandoned before the actual GIO call:
                // drop the pending value on the owning context thread and never
                // reach the platform handler.
                drop(url);
                drop(tx);
                return glib::ControlFlow::Break;
            }

            // Make the explicit application context this thread's default for
            // the duration of the GIO call, so GIO's asynchronous completion is
            // queued back on this same context. `with_thread_default` is
            // recursive while this callback already owns the context during
            // iteration.
            let _ = context.with_thread_default(|| {
                dispatch.dispatch(
                    url.uri(),
                    &cancellable,
                    Box::new(move |result| {
                        let _ = tx.send(result.map_err(|_| OpenFailure));
                    }),
                );
            });

            // GIO copied the URI into its own operation; the typed value is
            // consumed exactly once and wiped here.
            drop(url);
            glib::ControlFlow::Break
        },
    )
}

/// Attach one idle source to the explicit application context and await its one
/// fixed completion over a Tokio oneshot.
async fn open_with_dispatch<U, D>(
    context: glib::MainContext,
    url: U,
    deadline: Instant,
    cancel: Arc<BridgeCancellation>,
    dispatch: D,
) -> Result<(), OpenFailure>
where
    U: PendingUrl + Send + 'static,
    D: UriDispatch + Send + 'static,
{
    let cancellable = gio::Cancellable::new();
    let stopped = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = oneshot::channel();

    let source = handoff_source(
        context.clone(),
        cancellable.clone(),
        Arc::clone(&stopped),
        Arc::clone(&cancel),
        deadline,
        Some((url, tx, dispatch)),
    );
    let _ = source.attach(Some(&context));
    let mut guard = HandoffGuard::arm(source, cancellable, stopped);

    let outcome = tokio::select! {
        biased;
        () = cancel.wait() => Err(OpenFailure),
        () = tokio::time::sleep_until(deadline) => Err(OpenFailure),
        received = &mut rx => {
            // The idle source has either completed the dispatch or refused it;
            // either way this hand-off is known to be finished.
            guard.disarm();
            match received {
                Ok(Ok(())) => Ok(()),
                _ => Err(OpenFailure),
            }
        }
    };

    // An armed guard (cancellation or deadline) destroys the pending source and
    // cancels GIO here, synchronously, before the future returns.
    outcome
}

// ---------------------------------------------------------------------------
// Tests: inert scheduling on an explicit private fixture context
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use std::time::Duration;

    use qualification_attempt::Attempt;

    fn live() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    /// One inert URL for the explicit context tests. `Attempt::begin` mints
    /// random protocol values locally and performs no I/O.
    fn test_url() -> AuthorizationUrl {
        Attempt::begin(45678)
            .expect("inert attempt for the private scheduling test")
            .authorization_url()
    }

    /// A non-`Clone` sentinel whose release proves that destroying the pending
    /// source released the owned value immediately.
    struct PendingSentinel {
        released: Arc<AtomicBool>,
    }

    impl PendingUrl for PendingSentinel {
        fn uri(&self) -> &str {
            "https://kelp.invalid/oauth"
        }
    }

    impl Drop for PendingSentinel {
        fn drop(&mut self) {
            self.released.store(true, Ordering::SeqCst);
        }
    }

    /// Purely inert dispatcher: records the call and completes synchronously.
    struct RecordingDispatch {
        calls: Arc<AtomicUsize>,
        result: Result<(), OpenFailure>,
    }

    impl UriDispatch for RecordingDispatch {
        fn dispatch(&mut self, _uri: &str, _cancellable: &gio::Cancellable, complete: Completion) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            complete(self.result);
        }
    }

    /// Dispatcher that retains the cancellable and completion instead of
    /// calling back, so cancellation can be observed after a dispatch.
    struct StalledDispatch {
        calls: Arc<AtomicUsize>,
        cancellable: Arc<Mutex<Option<gio::Cancellable>>>,
        completion: Arc<Mutex<Option<Completion>>>,
    }

    impl UriDispatch for StalledDispatch {
        fn dispatch(&mut self, _uri: &str, cancellable: &gio::Cancellable, complete: Completion) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.cancellable.lock().expect("cancellable slot") = Some(cancellable.clone());
            *self.completion.lock().expect("completion slot") = Some(complete);
        }
    }

    /// Iterate the fixture context until it has no immediately ready events.
    fn drain(context: &glib::MainContext) {
        for _ in 0..8 {
            if !context.iteration(false) {
                break;
            }
        }
    }

    #[test]
    fn handoff_gate_observes_each_stop() {
        let cancel = BridgeCancellation::new();
        let cancellable = gio::Cancellable::new();
        let stopped = AtomicBool::new(false);
        assert!(handoff_allowed(
            &stopped,
            &cancel,
            &cancellable,
            live(),
            false
        ));

        stopped.store(true, Ordering::Release);
        assert!(!handoff_allowed(
            &stopped,
            &cancel,
            &cancellable,
            live(),
            false
        ));

        let stopped = AtomicBool::new(false);
        let cancelled = BridgeCancellation::new();
        cancelled.request_cancel();
        assert!(!handoff_allowed(
            &stopped,
            &cancelled,
            &cancellable,
            live(),
            false
        ));

        let cancel = BridgeCancellation::new();
        let cancelled_gio = gio::Cancellable::new();
        cancelled_gio.cancel();
        assert!(!handoff_allowed(
            &stopped,
            &cancel,
            &cancelled_gio,
            live(),
            false
        ));

        assert!(!handoff_allowed(
            &stopped,
            &cancel,
            &cancellable,
            Instant::now(),
            false
        ));
        assert!(!handoff_allowed(
            &stopped,
            &cancel,
            &cancellable,
            live(),
            true
        ));
    }

    #[tokio::test]
    async fn dropping_the_future_before_the_context_iterates_releases_the_pending_value() {
        let context = glib::MainContext::new();
        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let mut future = Box::pin(open_with_dispatch(
            context.clone(),
            PendingSentinel {
                released: Arc::clone(&released),
            },
            live(),
            cancel,
            RecordingDispatch {
                calls: Arc::clone(&calls),
                result: Ok(()),
            },
        ));

        // First poll attaches the source, then parks on the oneshot. The
        // fixture context has deliberately not been iterated.
        tokio::select! {
            biased;
            _ = &mut future => panic!("hand-off completed without iterating the context"),
            () = tokio::task::yield_now() => {}
        }
        assert!(
            !released.load(Ordering::SeqCst),
            "the attached source must still own the pending value"
        );

        drop(future);

        assert!(
            released.load(Ordering::SeqCst),
            "the armed guard must destroy the pending source and release the value"
        );
        drain(&context);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a destroyed source must not dispatch"
        );
    }

    #[tokio::test]
    async fn cancellation_before_iteration_destroys_the_source_without_dispatch() {
        let context = glib::MainContext::new();
        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let mut future = Box::pin(open_with_dispatch(
            context.clone(),
            PendingSentinel {
                released: Arc::clone(&released),
            },
            live(),
            Arc::clone(&cancel),
            RecordingDispatch {
                calls: Arc::clone(&calls),
                result: Ok(()),
            },
        ));

        tokio::select! {
            biased;
            _ = &mut future => panic!("hand-off completed without iterating the context"),
            () = tokio::task::yield_now() => {}
        }
        cancel.request_cancel();

        let outcome = future.await;
        assert!(matches!(outcome, Err(OpenFailure)));
        assert!(
            released.load(Ordering::SeqCst),
            "cancellation must destroy the pending source"
        );

        drain(&context);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no dispatch after cancellation"
        );
    }

    #[tokio::test]
    async fn the_deadline_abandons_before_dispatch_with_a_stalled_context() {
        let context = glib::MainContext::new();
        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));

        let outcome = open_with_dispatch(
            context.clone(),
            PendingSentinel {
                released: Arc::clone(&released),
            },
            Instant::now(),
            cancel,
            RecordingDispatch {
                calls: Arc::clone(&calls),
                result: Ok(()),
            },
        )
        .await;

        assert!(matches!(outcome, Err(OpenFailure)));
        assert!(
            released.load(Ordering::SeqCst),
            "the deadline branch must destroy the pending source"
        );
        drain(&context);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no dispatch at the deadline"
        );
    }

    #[tokio::test]
    async fn one_iteration_publishes_one_successful_completion() {
        let context = glib::MainContext::new();
        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut future = Box::pin(open_with_dispatch(
            context.clone(),
            test_url(),
            live(),
            cancel,
            RecordingDispatch {
                calls: Arc::clone(&calls),
                result: Ok(()),
            },
        ));

        tokio::select! {
            biased;
            _ = &mut future => panic!("completed before the fixture context ran"),
            () = async { drain(&context) } => {}
        }

        let outcome = future.await;
        assert!(outcome.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one dispatch");
    }

    #[tokio::test]
    async fn one_iteration_maps_one_async_failure_to_the_fixed_class() {
        let context = glib::MainContext::new();
        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut future = Box::pin(open_with_dispatch(
            context.clone(),
            test_url(),
            live(),
            cancel,
            RecordingDispatch {
                calls: Arc::clone(&calls),
                result: Err(OpenFailure),
            },
        ));

        tokio::select! {
            biased;
            _ = &mut future => panic!("completed before the fixture context ran"),
            () = async { drain(&context) } => {}
        }

        let outcome = future.await;
        assert!(matches!(outcome, Err(OpenFailure)));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one dispatch");
    }

    #[tokio::test]
    async fn cancellation_after_dispatch_signals_gio_once_without_a_browser() {
        let context = glib::MainContext::new();
        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let cancellable = Arc::new(Mutex::new(None));
        let completion = Arc::new(Mutex::new(None));
        let mut future = Box::pin(open_with_dispatch(
            context.clone(),
            test_url(),
            live(),
            Arc::clone(&cancel),
            StalledDispatch {
                calls: Arc::clone(&calls),
                cancellable: Arc::clone(&cancellable),
                completion: Arc::clone(&completion),
            },
        ));

        tokio::select! {
            biased;
            _ = &mut future => panic!("completed before the stalled dispatch"),
            () = async { drain(&context) } => {}
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one dispatch");

        let observed = cancellable
            .lock()
            .expect("cancellable slot")
            .clone()
            .expect("dispatch stored the cancellable");
        assert!(!observed.is_cancelled());

        cancel.request_cancel();
        let outcome = future.await;
        assert!(matches!(outcome, Err(OpenFailure)));
        assert!(
            observed.is_cancelled(),
            "the drop guard must signal the shared GIO cancellable"
        );

        // The fake completion is deliberately never called; dropping it models
        // GIO retaining no caller-visible result. No browser or process exists.
        drop(completion);
    }

    #[tokio::test]
    async fn a_closed_receiver_is_never_dispatched() {
        let context = glib::MainContext::new();
        let cancel = Arc::new(BridgeCancellation::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, rx): (
            oneshot::Sender<HandoffResult>,
            oneshot::Receiver<HandoffResult>,
        ) = oneshot::channel();
        drop(rx);

        let released = Arc::new(AtomicBool::new(false));
        let cancellable = gio::Cancellable::new();
        let stopped = Arc::new(AtomicBool::new(false));
        let source = handoff_source(
            context.clone(),
            cancellable.clone(),
            Arc::clone(&stopped),
            Arc::clone(&cancel),
            live(),
            Some((
                PendingSentinel {
                    released: Arc::clone(&released),
                },
                tx,
                RecordingDispatch {
                    calls: Arc::clone(&calls),
                    result: Ok(()),
                },
            )),
        );
        let _ = source.attach(Some(&context));
        drain(&context);

        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "closed receiver must refuse"
        );
        assert!(
            released.load(Ordering::SeqCst),
            "the refused source must release its pending value"
        );
        source.destroy();
    }
}
