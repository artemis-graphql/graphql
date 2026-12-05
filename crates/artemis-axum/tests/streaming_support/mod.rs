//! Shared fixtures for the streaming transports (WebSocket and SSE): a
//! server whose subscription sources report when they are pulled and
//! dropped, a feed the test pushes events into, and an in-memory WebSocket
//! with a bounded server-to-client buffer (for backpressure).

#![allow(dead_code, unreachable_pub)]

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use artemis_server::stream::Stream;
use artemis_server::{Error, Server};
use tokio::sync::mpsc;

/// What the subscription sources report.
#[derive(Default)]
pub struct Probe {
    /// Sources currently alive (created by a subscribe resolver, not yet
    /// dropped).
    pub live: AtomicUsize,
    /// Events pulled from the `forever` and `feed` sources.
    pub pulled: AtomicUsize,
    /// Feed subscriptions' senders.
    feeds: Mutex<Vec<mpsc::UnboundedSender<i64>>>,
}

impl Probe {
    pub fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }

    pub fn pulled(&self) -> usize {
        self.pulled.load(Ordering::SeqCst)
    }

    /// Send `n` to every open `feed` subscription; the number reached.
    pub fn publish(&self, n: i64) -> usize {
        let mut feeds = self.feeds.lock().unwrap();
        feeds.retain(|tx| tx.send(n).is_ok());
        feeds.len()
    }

    /// The number of `feed` subscriptions whose source is alive.
    pub fn feeds(&self) -> usize {
        let mut feeds = self.feeds.lock().unwrap();
        feeds.retain(|tx| !tx.is_closed());
        feeds.len()
    }
}

/// A source that counts itself alive while it exists.
pub struct Tracked<S> {
    inner: S,
    probe: Arc<Probe>,
    count_pulls: bool,
}

impl<S> Tracked<S> {
    pub fn new(inner: S, probe: &Arc<Probe>, count_pulls: bool) -> Self {
        probe.live.fetch_add(1, Ordering::SeqCst);
        Self {
            inner,
            probe: Arc::clone(probe),
            count_pulls,
        }
    }
}

impl<S> Drop for Tracked<S> {
    fn drop(&mut self) {
        self.probe.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl<S: Stream + Unpin> Stream for Tracked<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        let item = Pin::new(&mut self.inner).poll_next(cx);
        if self.count_pulls && matches!(item, Poll::Ready(Some(_))) {
            self.probe.pulled.fetch_add(1, Ordering::SeqCst);
        }
        item
    }
}

/// A stream over an unbounded receiver.
pub struct Receiver(pub mpsc::UnboundedReceiver<i64>);

impl Stream for Receiver {
    type Item = i64;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<i64>> {
        self.0.poll_recv(cx)
    }
}

/// Endless `0, 1, 2, …`, each ready at once.
pub struct Forever(pub i64);

impl Stream for Forever {
    type Item = i64;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<i64>> {
        self.0 += 1;
        Poll::Ready(Some(self.0 - 1))
    }
}

/// A source that panics when polled.
pub struct Panics;

impl Stream for Panics {
    type Item = i64;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<i64>> {
        panic!("source panicked")
    }
}

/// Who the request is from (attached by connection / context hooks).
pub struct User(pub String);

pub const SDL: &str = r"
type Query { hello: String! me: String }
type Mutation { incr(by: Int!): Int! }
type Subscription {
  count(to: Int!): Int!
  forever: Int!
  feed: Int!
  refused: Int!
  boom: Int!
  me: String
  late(error: Boolean!): Int
}
";

/// The streaming test server and its probe.
pub fn server() -> (Server, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let server = Server::builder()
        .sdl(SDL)
        .query("hello", |_| Ok("world"))
        .query("me", |ctx| Ok(ctx.data::<User>().map(|u| u.0.clone())))
        .mutation("incr", |ctx| Ok(ctx.arg::<i64>("by")? + 1))
        .subscription("count", {
            let probe = Arc::clone(&probe);
            move |ctx| {
                let to: i64 = ctx.arg("to")?;
                Ok(Tracked::new(
                    artemis_server::stream::iter(0..to),
                    &probe,
                    false,
                ))
            }
        })
        .subscription("forever", {
            let probe = Arc::clone(&probe);
            move |_| Ok(Tracked::new(Forever(0), &probe, true))
        })
        .subscription("feed", {
            let probe = Arc::clone(&probe);
            move |_| {
                let (tx, rx) = mpsc::unbounded_channel();
                probe.feeds.lock().unwrap().push(tx);
                Ok(Tracked::new(Receiver(rx), &probe, true))
            }
        })
        .subscription("refused", |_| {
            Err::<Forever, _>(Error::new("not allowed").with_code("FORBIDDEN"))
        })
        .subscription("boom", {
            let probe = Arc::clone(&probe);
            move |_| Ok(Tracked::new(Panics, &probe, false))
        })
        .subscription("me", |ctx| {
            let user = ctx.data::<User>().map(|u| u.0.clone());
            Ok(artemis_server::stream::iter([user]))
        })
        .subscription("late", |ctx| {
            let error: bool = ctx.arg("error")?;
            let items: Vec<Result<i64, Error>> = if error {
                vec![Ok(1), Err(Error::new("source failed"))]
            } else {
                vec![Ok(1)]
            };
            Ok(artemis_server::stream::iter(items))
        })
        .build()
        .expect("valid server");
    (server, probe)
}

#[cfg(feature = "ws")]
mod socket;
#[cfg(feature = "ws")]
#[allow(unused_imports)]
pub use socket::*;
