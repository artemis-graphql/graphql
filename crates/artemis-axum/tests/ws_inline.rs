//! Regression tests from the independent pass over the inline-polled
//! WebSocket connection (PR #38: operations polled by the connection task
//! itself, no task per operation). Each test pins a scenario of
//! `spec/WsOpTable.tla` / `spec/asis/WsOpTableAsIs.cfg` or
//! `spec/ShutdownWait.tla` against the real connection, over the in-memory
//! socket with tokio's clock paused.

#![cfg(feature = "ws")]

mod streaming_support;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use artemis_axum::ws::GraphQLWs;
use artemis_server::Server;
use artemis_server::stream::Stream;
use streaming_support::{ClientSocket, Received, socket_pair};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Counts the sources alive and lets the test publish to `feed`.
#[derive(Default)]
struct Probe {
    live: AtomicUsize,
    feeds: std::sync::Mutex<Vec<mpsc::UnboundedSender<i64>>>,
}

impl Probe {
    fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }

    fn publish(&self, n: i64) -> usize {
        let mut feeds = self.feeds.lock().unwrap();
        feeds.retain(|tx| tx.send(n).is_ok());
        feeds.len()
    }
}

/// A source whose `Drop` panics. Pending forever. (A source that panics in
/// `poll_next` *and* in `Drop` aborts the process whatever the transport:
/// `artemis-core`'s `SourceEventMapper` drops the source during the first
/// unwind, and a panic while unwinding is a non-unwinding panic.)
struct PanicsOnDrop {
    probe: Arc<Probe>,
}

impl PanicsOnDrop {
    fn new(probe: &Arc<Probe>) -> Self {
        probe.live.fetch_add(1, Ordering::SeqCst);
        Self {
            probe: Arc::clone(probe),
        }
    }
}

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        self.probe.live.fetch_sub(1, Ordering::SeqCst);
        panic!("source panicked while dropped");
    }
}

impl Stream for PanicsOnDrop {
    type Item = i64;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<i64>> {
        Poll::Pending
    }
}

struct Feed(mpsc::UnboundedReceiver<i64>);

impl Stream for Feed {
    type Item = i64;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<i64>> {
        self.0.poll_recv(cx)
    }
}

fn server() -> (Server, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let server = Server::builder()
        .sdl("type Query { hello: String! } type Subscription { feed: Int! dropBoom: Int! }")
        .query("hello", |_| Ok("world"))
        .subscription("feed", {
            let probe = Arc::clone(&probe);
            move |_| {
                let (tx, rx) = mpsc::unbounded_channel();
                probe.feeds.lock().unwrap().push(tx);
                Ok(Feed(rx))
            }
        })
        .subscription("dropBoom", {
            let probe = Arc::clone(&probe);
            move |_| Ok(PanicsOnDrop::new(&probe))
        })
        .build()
        .expect("valid server");
    (server, probe)
}

struct Conn {
    client: ClientSocket,
    task: JoinHandle<()>,
}

fn connect(ws: &GraphQLWs) -> Conn {
    let (server_socket, client) = socket_pair(1024);
    let ws = ws.clone();
    let parts = http::Request::get("/").body(()).unwrap().into_parts().0;
    let task = tokio::spawn(async move { ws.serve(parts, server_socket).await });
    Conn { client, task }
}

impl Conn {
    async fn recv(&self) -> String {
        match tokio::time::timeout(Duration::from_secs(60), self.client.recv()).await {
            Ok(Some(message)) => Received::of(message).text(),
            Ok(None) => panic!("the server is gone"),
            Err(elapsed) => panic!("no message within a minute: {elapsed}"),
        }
    }

    async fn expect(&self, expected: &str) {
        assert_eq!(self.recv().await, expected);
    }

    fn send(&self, text: &str) {
        self.client.send_text(text);
    }

    async fn init(&self) {
        self.send(r#"{"type":"connection_init"}"#);
        self.expect(r#"{"type":"connection_ack"}"#).await;
    }

    fn subscribe(&self, id: &str, query: &str) {
        self.send(&format!(
            r#"{{"id":"{id}","type":"subscribe","payload":{{"query":"{query}"}}}}"#
        ));
    }

    async fn sync(&self) {
        self.send(r#"{"type":"ping","payload":{"sync":true}}"#);
        self.expect(r#"{"type":"pong","payload":{"sync":true}}"#)
            .await;
    }
}

async fn settle_to(probe: &Probe, live: usize) {
    for _ in 0..1000 {
        if probe.live() == live {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{} sources alive, expected {live}", probe.live());
}

/// `WsOpTableAsIs` `PanicIsolated` (P-1): a source whose `Drop` panics, dropped
/// on the client's `complete`. With a task per operation (PR #36) the drop
/// ran inside that task's cancellation, where tokio catches it; polled
/// inline (PR #38) it unwound through the connection task, which died
/// without a close frame and took every other operation with it.
#[tokio::test(start_paused = true)]
async fn a_source_panicking_in_drop_on_complete_leaves_the_connection_serving() {
    let (server, probe) = server();
    let ws = GraphQLWs::new(server);
    let conn = connect(&ws);
    conn.init().await;
    conn.subscribe("f", "subscription { feed }");
    conn.subscribe("d", "subscription { dropBoom }");
    conn.sync().await;
    settle_to(&probe, 1).await;
    conn.send(r#"{"id":"d","type":"complete"}"#);
    settle_to(&probe, 0).await;
    conn.sync().await;
    assert_eq!(probe.publish(7), 1);
    conn.expect(r#"{"id":"f","type":"next","payload":{"data":{"feed":7}}}"#)
        .await;
    assert!(!conn.task.is_finished());
}

/// P-1 on the closing path: every operation is dropped when the connection
/// closes (here: an invalid message, `4400`); a panicking `Drop` must not
/// swallow the close frame.
#[tokio::test(start_paused = true)]
async fn a_source_panicking_in_drop_on_close_still_gets_the_close_frame() {
    let (server, probe) = server();
    let ws = GraphQLWs::new(server);
    let conn = connect(&ws);
    conn.init().await;
    conn.subscribe("d", "subscription { dropBoom }");
    conn.subscribe("e", "subscription { feed }");
    conn.sync().await;
    conn.send("{}");
    match tokio::time::timeout(Duration::from_secs(60), conn.client.recv()).await {
        Ok(Some(message)) => assert!(
            matches!(Received::of(message), Received::Close(4400, _)),
            "expected a 4400 close frame"
        ),
        Ok(None) => panic!("the server is gone without a close frame"),
        Err(elapsed) => panic!("no close frame within a minute: {elapsed}"),
    }
    settle_to(&probe, 0).await;
}
