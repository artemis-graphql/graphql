//! The graceful-shutdown signal of the streaming transports.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};

use tokio::sync::Notify;
use tokio::sync::futures::OwnedNotified;

/// A graceful-shutdown signal for streams and connections that outlive a
/// request: when [triggered](Shutdown::trigger), every WebSocket connection
/// of the `ws::GraphQLWs` services it was given to (feature `ws`) cancels
/// its operations and closes with `1001 Going Away` (new connections close
/// at once), every `multipart/mixed` incremental response of the
/// [`crate::GraphQL`] services it was given to ends with its close
/// delimiter (one opened afterwards closes at once), and every event stream
/// (feature `sse`) ends with a `complete` event (a stream opened afterwards
/// ends at once). Cloning shares the signal.
///
/// `axum::serve`'s graceful shutdown waits for in-flight HTTP responses,
/// which a subscription's event stream never finishes by itself, and does
/// not track upgraded WebSocket connections at all; trigger this from the
/// same signal:
///
/// ```no_run
/// use artemis_axum::{GraphQL, Shutdown};
/// # async fn ctrl_c() {}
/// # async fn run(server: artemis_server::Server, listener: tokio::net::TcpListener) {
/// let shutdown = Shutdown::new();
/// let app = axum::Router::new()
///     .route_service("/graphql", GraphQL::new(server).shutdown(shutdown.clone()));
/// axum::serve(listener, app)
///     .with_graceful_shutdown(async move {
///         ctrl_c().await; // e.g. `tokio::signal::ctrl_c()`
///         shutdown.trigger();
///     })
///     .await
///     .unwrap();
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Shutdown {
    inner: Arc<ShutdownInner>,
}

#[derive(Debug)]
struct ShutdownInner {
    triggered: AtomicBool,
    notify: Arc<Notify>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl Shutdown {
    /// A signal not yet triggered.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ShutdownInner {
                triggered: AtomicBool::new(false),
                notify: Arc::new(Notify::new()),
            }),
        }
    }

    /// Close every connection and end every event stream (see above).
    pub fn trigger(&self) {
        self.inner.triggered.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    /// Whether [`trigger`](Self::trigger) was called.
    pub fn is_triggered(&self) -> bool {
        self.inner.triggered.load(Ordering::Acquire)
    }

    /// A future that resolves once triggered (at once if it already was).
    ///
    /// After the first poll registers with `Notify`, subsequent polls on the
    /// same task check only a read-mostly `AtomicBool` (no locks or shared
    /// atomic writes on the per-frame hot path).
    pub(crate) fn wait(&self) -> ShutdownWait {
        ShutdownWait {
            inner: Arc::clone(&self.inner),
            notified: None,
            last_waker: None,
        }
    }
}

/// Concrete `Unpin` future returned by [`Shutdown::wait`].
pub(crate) struct ShutdownWait {
    inner: Arc<ShutdownInner>,
    notified: Option<Pin<Box<OwnedNotified>>>,
    last_waker: Option<Waker>,
}

impl Future for ShutdownWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        // Fast path: single atomic load on a read-mostly cache line.
        if this.inner.triggered.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        // Already registered on this task's waker: nothing to re-register.
        if this.notified.is_some()
            && this
                .last_waker
                .as_ref()
                .is_some_and(|w| w.will_wake(cx.waker()))
        {
            return Poll::Pending;
        }
        let notify = &this.inner.notify;
        let notified = this
            .notified
            .get_or_insert_with(|| Box::pin(Arc::clone(notify).notified_owned()));
        if notified.as_mut().poll(cx).is_ready() {
            if this.inner.triggered.load(Ordering::SeqCst) {
                return Poll::Ready(());
            }
            // Spurious wake before trigger: re-arm and register.
            *notified = Box::pin(Arc::clone(notify).notified_owned());
            let _ = notified.as_mut().poll(cx);
        }
        // Double-check after registering so a concurrent `trigger()` cannot
        // be missed between the fast-path load and `notified.poll(cx)`.
        if this.inner.triggered.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        this.last_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}
