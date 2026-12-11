//! Shared fixtures for `artemis-test`'s transport benchmarks (`transports`,
//! `transports_allocs`, `tail_latency`; require feature `ws`).

#![allow(dead_code, unreachable_pub)]

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use artemis_axum::ws::GraphQLWs;
use artemis_server::{Server, Value, stream};
use artemis_test::decode::response_from_json;
use artemis_test::http::HttpTester;
use artemis_test::ws::WsClient;
use axum::body::Body;
use axum::extract::ws::Message;
use bytes::Bytes;
use futures_core::Stream;
use futures_sink::Sink;
use http::header::{self, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::BodyExt;
use tower::Service;

/// A stream yielding `body` in fixed slices of `chunk_size` bytes so frames
/// split mid-line, mid-JSON and mid-delimiter.
pub struct ChunkedBytes {
    body: Bytes,
    offset: usize,
    chunk_size: usize,
}

impl ChunkedBytes {
    pub fn new(body: Bytes, chunk_size: usize) -> Self {
        Self {
            body,
            offset: 0,
            chunk_size: chunk_size.max(1),
        }
    }
}

impl Stream for ChunkedBytes {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.offset >= self.body.len() {
            return Poll::Ready(None);
        }
        let end = (self.offset + self.chunk_size).min(self.body.len());
        let slice = self.body.slice(self.offset..end);
        self.offset = end;
        Poll::Ready(Some(Ok(slice)))
    }
}

/// Minimal `tower::Service` that replies with `200 OK`, `content_type`, and
/// `body` chunked into `chunk_size`-byte frames — zero axum routing overhead.
#[derive(Clone)]
pub struct ChunkedService {
    content_type: HeaderValue,
    body: Bytes,
    chunk_size: usize,
}

impl ChunkedService {
    pub fn new(content_type: &str, body: Bytes, chunk_size: usize) -> Self {
        Self {
            content_type: HeaderValue::from_str(content_type).expect("valid header"),
            body,
            chunk_size,
        }
    }
}

impl Service<Request<Body>> for ChunkedService {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, Infallible>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: Request<Body>) -> Self::Future {
        let content_type = self.content_type.clone();
        let body = Body::from_stream(ChunkedBytes::new(self.body.clone(), self.chunk_size));
        Box::pin(async move {
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .body(body)
                .expect("valid response"))
        })
    }
}

/// Build an ASCII GraphQL-over-SSE body with `events` `next` events (and a
/// keep-alive comment every 10 events) terminated by `complete`.
pub fn sse_body(events: usize) -> Bytes {
    let mut out = String::with_capacity(events * 56 + 64);
    out.push_str(":\n\n");
    for i in 0..events {
        if i > 0 && i % 10 == 0 {
            out.push_str(":\n\n");
        }
        let _ = writeln!(
            out,
            "event: next\ndata: {{\"data\":{{\"count\":{i},\"sku\":\"sku-{i}\"}}}}\n"
        );
    }
    out.push_str("event: complete\ndata:\n\n");
    Bytes::from(out)
}

/// Build a `multipart/mixed; boundary="-"` body with 1 initial payload and
/// `items` incremental streamed payloads (`parts = items + 1`).
pub fn multipart_body(items: usize) -> (&'static str, Bytes) {
    let mut out = String::with_capacity(items * 128 + 256);
    out.push_str("\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n");
    out.push_str(
        r#"{"data":{"products":[{"sku":"init-0","stock":0}]},"pending":[{"id":"0","path":["products"]}],"hasNext":true}"#,
    );
    for i in 0..items {
        let is_last = i + 1 == items;
        out.push_str("\r\n---\r\nContent-Type: application/json; charset=utf-8\r\n\r\n");
        if is_last {
            let _ = write!(
                out,
                r#"{{"incremental":[{{"id":"0","items":[{{"sku":"sku-{i}","stock":{i}}}]}}],"completed":[{{"id":"0"}}],"hasNext":false}}"#
            );
        } else {
            let _ = write!(
                out,
                r#"{{"incremental":[{{"id":"0","items":[{{"sku":"sku-{i}","stock":{i}}}]}}],"hasNext":true}}"#
            );
        }
    }
    out.push_str("\r\n-----\r\n");
    ("multipart/mixed; boundary=\"-\"", Bytes::from(out))
}

/// Direct baseline for SSE: pull frames from the chunked service, concatenate
/// into a single buffer, scan `\n\n` once, and decode `next` JSON payloads.
pub async fn direct_sse_drain(service: &ChunkedService) -> usize {
    let mut svc = service.clone();
    std::future::poll_fn(|cx| svc.poll_ready(cx))
        .await
        .expect("ready");
    let resp = svc.call(Request::new(Body::empty())).await.expect("call");
    let raw = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    let text = std::str::from_utf8(&raw).expect("utf8");
    let mut count = 0usize;
    for block in text.split("\n\n") {
        if let Some(rest) = block.strip_prefix("event: next\ndata: ") {
            let _ = response_from_json(rest).expect("valid json");
            count += 1;
        }
    }
    count
}

/// Helper: read every `next` response from `SseStream` over a chunked service.
pub async fn helper_sse_stream(http: &HttpTester<ChunkedService>) -> usize {
    let mut stream = http.post("subscription { count }").sse().await;
    let mut count = 0usize;
    while stream.next_response().await.is_some() {
        count += 1;
    }
    count
}

/// Direct baseline for multipart: call the chunked service and collect bytes.
pub async fn direct_multipart_collect(service: &ChunkedService) -> usize {
    let mut svc = service.clone();
    std::future::poll_fn(|cx| svc.poll_ready(cx))
        .await
        .expect("ready");
    let resp = svc.call(Request::new(Body::empty())).await.expect("call");
    let raw = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    raw.len()
}

/// `GraphQLWs` server for WebSocket benchmarks: a `count(to: Int!)` subscription.
pub fn ws_server() -> GraphQLWs {
    let server = Server::builder()
        .sdl("type Query { ok: Boolean } type Subscription { count(to: Int!): Int! }")
        .query("ok", |_| Ok(true))
        .subscription("count", |ctx| {
            let to: i64 = ctx.arg("to")?;
            Ok(stream::iter(0..to))
        })
        .build()
        .expect("valid ws server");
    GraphQLWs::new(server).max_operations(128)
}

// ---------------------------------------------------------------------------
// Bare in-memory WebSocket client (direct baseline without protocol checker or
// stash, mirroring what a test could write by hand).

#[derive(Default)]
struct BareShared {
    to_server: VecDeque<Message>,
    to_client: VecDeque<Message>,
    client_gone: bool,
    server_gone: bool,
    server_reader: Option<Waker>,
    client_reader: Option<Waker>,
}

type BareSocket = Arc<Mutex<BareShared>>;

struct BareServerEnd(BareSocket);

#[derive(Debug)]
struct BareGone;

impl Stream for BareServerEnd {
    type Item = Result<Message, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut s = self.0.lock().expect("lock");
        if let Some(m) = s.to_server.pop_front() {
            return Poll::Ready(Some(Ok(m)));
        }
        if s.client_gone {
            return Poll::Ready(None);
        }
        s.server_reader = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Sink<Message> for BareServerEnd {
    type Error = BareGone;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), BareGone>> {
        if self.0.lock().expect("lock").client_gone {
            Poll::Ready(Err(BareGone))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), BareGone> {
        let mut s = self.0.lock().expect("lock");
        if s.client_gone {
            return Err(BareGone);
        }
        s.to_client.push_back(item);
        if let Some(w) = s.client_reader.take() {
            w.wake();
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), BareGone>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), BareGone>> {
        Poll::Ready(Ok(()))
    }
}

impl Drop for BareServerEnd {
    fn drop(&mut self) {
        let mut s = self.0.lock().expect("lock");
        s.server_gone = true;
        if let Some(w) = s.client_reader.take() {
            w.wake();
        }
    }
}

pub struct BareWsClient {
    socket: BareSocket,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl BareWsClient {
    pub async fn connect(ws: &GraphQLWs) -> Self {
        let socket: BareSocket = Arc::default();
        let server_end = BareServerEnd(Arc::clone(&socket));
        let ws = ws.clone();
        let (parts, ()) = http::Request::new(()).into_parts();
        let task = tokio::spawn(async move { ws.serve(parts, server_end).await });
        let mut client = Self {
            socket,
            task: Some(task),
        };
        client.send_text(r#"{"type":"connection_init"}"#);
        let ack = client.recv_text().await.expect("ack");
        assert!(ack.contains("connection_ack"));
        client
    }

    pub fn send_text(&self, text: &str) {
        let mut s = self.socket.lock().expect("lock");
        s.to_server.push_back(Message::Text(text.into()));
        if let Some(w) = s.server_reader.take() {
            w.wake();
        }
    }

    pub async fn recv_text(&mut self) -> Option<String> {
        std::future::poll_fn(|cx| {
            let mut s = self.socket.lock().expect("lock");
            if let Some(m) = s.to_client.pop_front() {
                if let Message::Text(t) = m {
                    return Poll::Ready(Some(t.as_str().to_owned()));
                }
                return Poll::Ready(Some(String::new()));
            }
            if s.server_gone {
                return Poll::Ready(None);
            }
            s.client_reader = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    pub async fn close(mut self) {
        {
            let mut s = self.socket.lock().expect("lock");
            s.client_gone = true;
            if let Some(w) = s.server_reader.take() {
                w.wake();
            }
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// Direct baseline: single WS operation receiving `n` messages.
pub async fn bare_ws_single(ws: &GraphQLWs, n: usize) -> usize {
    let mut client = BareWsClient::connect(ws).await;
    client.send_text(&format!(
        r#"{{"id":"1","type":"subscribe","payload":{{"query":"subscription {{ count(to: {n}) }}"}}}}"#
    ));
    let mut count = 0usize;
    while let Some(text) = client.recv_text().await {
        let Ok(Value::Object(mut obj)) = Value::from_json(&text) else {
            panic!("bad json");
        };
        match obj.get("type").and_then(Value::as_str) {
            Some("next") => {
                let payload = obj.shift_remove("payload").unwrap_or(Value::Null);
                let _ = artemis_test::decode::response_from_value(payload).expect("resp");
                count += 1;
            }
            Some("complete") => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    client.close().await;
    count
}

/// Helper: `WsClient` single operation receiving `n` messages.
pub async fn helper_ws_single(ws: &GraphQLWs, n: usize) -> usize {
    let mut client = WsClient::connect(ws);
    assert_eq!(client.init(None).await, r#"{"type":"connection_ack"}"#);
    client.subscribe("1", &format!("subscription {{ count(to: {n}) }}"));
    let events = client.collect_for("1").await.expect("operation");
    let len = events.len();
    client.close().await;
    len
}

/// Direct baseline: `ops` concurrent WS operations x `per_op` messages each,
/// collected into per-id buckets as frames arrive.
pub async fn bare_ws_many_ops(ws: &GraphQLWs, ops: usize, per_op: usize) -> usize {
    let mut client = BareWsClient::connect(ws).await;
    for i in 0..ops {
        client.send_text(&format!(
            r#"{{"id":"op-{i}","type":"subscribe","payload":{{"query":"subscription {{ count(to: {per_op}) }}"}}}}"#
        ));
    }
    let mut buckets: HashMap<String, Vec<artemis_server::Response>> = HashMap::with_capacity(ops);
    let mut completed = 0usize;
    while completed < ops {
        let text = client.recv_text().await.expect("frame");
        let Ok(Value::Object(mut obj)) = Value::from_json(&text) else {
            panic!("bad json");
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .expect("id")
            .to_owned();
        match obj.get("type").and_then(Value::as_str) {
            Some("next") => {
                let payload = obj.shift_remove("payload").unwrap_or(Value::Null);
                let r = artemis_test::decode::response_from_value(payload).expect("resp");
                buckets.entry(id).or_default().push(r);
            }
            Some("complete") => completed += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    let total: usize = buckets.values().map(Vec::len).sum();
    client.close().await;
    total
}

/// Helper: `WsClient` with `ops` concurrent operations x `per_op` messages,
/// drained in reverse id order (worst-case stash interleaving).
pub async fn helper_ws_many_ops(ws: &GraphQLWs, ops: usize, per_op: usize) -> usize {
    let mut client = WsClient::connect(ws);
    assert_eq!(client.init(None).await, r#"{"type":"connection_ack"}"#);
    let query = format!("subscription {{ count(to: {per_op}) }}");
    for i in 0..ops {
        client.subscribe(&format!("op-{i}"), &query);
    }
    let mut total = 0usize;
    // Drain in reverse order so earlier operations' frames accumulate in the
    // client's stash while later operations are awaited.
    for i in (0..ops).rev() {
        let events = client.collect_for(&format!("op-{i}")).await.expect("op");
        total += events.len();
    }
    client.close().await;
    total
}
