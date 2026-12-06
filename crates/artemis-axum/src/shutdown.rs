//! The graceful-shutdown signal of the streaming transports.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// A graceful-shutdown signal for streams and connections that outlive a
/// request: when [triggered](Shutdown::trigger), every WebSocket connection
/// of the `ws::GraphQLWs` services it was given to (feature `ws`) cancels
/// its operations and closes with `1001 Going Away` (new connections close
/// at once), and every event stream of the [`crate::GraphQL`] services it
/// was given to (feature `sse`) ends with a `complete` event (a stream
/// opened afterwards ends at once). Cloning shares the signal.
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
    sender: Arc<tokio::sync::watch::Sender<bool>>,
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
            sender: Arc::new(tokio::sync::watch::channel(false).0),
        }
    }

    /// Close every connection and end every event stream (see above).
    pub fn trigger(&self) {
        self.sender.send_replace(true);
    }

    /// Whether [`trigger`](Self::trigger) was called.
    pub fn is_triggered(&self) -> bool {
        *self.sender.borrow()
    }

    /// Resolves once triggered (at once if it already was).
    pub(crate) fn wait(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let mut receiver = self.sender.subscribe();
        Box::pin(async move {
            let _ = receiver.wait_for(|triggered| *triggered).await;
        })
    }
}
