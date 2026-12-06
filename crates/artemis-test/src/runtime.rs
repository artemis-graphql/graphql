//! A dependency-free executor for synchronous tests.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

/// Wakes the thread blocked in [`block_on`].
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Run `future` to completion on the current thread, parking the thread
/// while it is pending.
///
/// `artemis-core`, `artemis-dataloader` and `artemis-server` need no async
/// runtime, so a plain `#[test]` can execute requests with this: resolvers,
/// dataloader batches, subscription and incremental streams all make
/// progress by being polled. There are no timers and no I/O reactor: a
/// future that waits on `tokio::time` or a tokio socket never completes
/// here (use `#[tokio::test]` and `.await` for those, such as the
/// `artemis-axum` transports).
///
/// Do not call it from inside an async runtime's worker thread (it blocks
/// that thread); `.await` the future there instead.
///
/// ```
/// use artemis_server::{Request, Server};
///
/// let server = Server::builder()
///     .sdl("type Query { answer: Int! }")
///     .query("answer", |_| Ok(42))
///     .build()
///     .unwrap();
/// let response = artemis_test::block_on(server.execute(Request::new("{ answer }")));
/// assert_eq!(response.to_json_string(), r#"{"data":{"answer":42}}"#);
/// ```
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        // A wake-up that raced the poll leaves the unpark token set, so
        // this returns at once; spurious wake-ups just poll again.
        thread::park();
    }
}

/// Poll `future` once with a waker that does nothing: `Some` if it is
/// already complete. For asserting that something is ready *now* (or not
/// yet) without waiting.
///
/// ```
/// assert_eq!(artemis_test::poll_once(std::future::ready(1)), Some(1));
/// assert_eq!(artemis_test::poll_once(std::future::pending::<()>()), None);
/// ```
pub fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    let future = pin!(future);
    match future.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}
