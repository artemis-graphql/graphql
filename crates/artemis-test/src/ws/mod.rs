//! A `graphql-transport-ws` client for [`GraphQLWs`] over an in-memory
//! socket (feature `ws`).
//!
//! [`WsClient::connect`] runs [`GraphQLWs::serve`] — the same entry point an
//! axum upgrade handler calls — on a tokio task over an in-memory socket,
//! so a test speaks the protocol without a listener or an HTTP upgrade.
//! The socket keeps separate read and write wakers, as `serve` requires.
//! There are no timeouts: wrap a [`WsClient::recv`] that may never complete
//! in `tokio::time::timeout`.
//!
//! ```
//! use artemis_axum::ws::GraphQLWs;
//! use artemis_server::{Server, stream};
//! use artemis_test::ws::WsClient;
//!
//! let server = Server::builder()
//!     .sdl("type Query { ok: Boolean } type Subscription { count(to: Int!): Int! }")
//!     .query("ok", |_| Ok(true))
//!     .subscription("count", |ctx| Ok(stream::iter(1..=ctx.arg::<i64>("to")?)))
//!     .build()
//!     .unwrap();
//!
//! let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
//! rt.block_on(async {
//!     let mut client = WsClient::connect(&GraphQLWs::new(server));
//!     assert_eq!(client.init(None).await, r#"{"type":"connection_ack"}"#);
//!     client.subscribe("1", "subscription { count(to: 2) }");
//!     let events = client.operation("1").await.unwrap();
//!     assert_eq!(events.len(), 2);
//!     events[1].assert_data(r#"{"count":2}"#);
//! });
//! ```

use std::collections::VecDeque;
use std::convert::Infallible;
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use artemis_axum::ws::GraphQLWs;
use artemis_core::Value;
use axum::extract::ws::{CloseFrame, Message};
use futures_core::Stream;
use futures_sink::Sink;

use crate::decode::{error_from_value, response_from_value};
use crate::response::TestResponse;

#[derive(Default)]
struct Shared {
    to_server: VecDeque<Message>,
    to_client: VecDeque<Message>,
    client_gone: bool,
    server_gone: bool,
    server_reader: Option<Waker>,
    client_reader: Option<Waker>,
}

type Socket = Arc<Mutex<Shared>>;

fn lock(s: &Socket) -> std::sync::MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The server's end: a stream of what the client sent and a sink into
/// what it reads, with separate wakers.
struct ServerEnd(Socket);

/// The client is gone.
#[derive(Debug)]
struct Gone;

impl Stream for ServerEnd {
    type Item = Result<Message, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut s = lock(&self.0);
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

impl Sink<Message> for ServerEnd {
    type Error = Gone;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Gone>> {
        if lock(&self.0).client_gone {
            Poll::Ready(Err(Gone))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Gone> {
        let mut s = lock(&self.0);
        if s.client_gone {
            return Err(Gone);
        }
        s.to_client.push_back(item);
        if let Some(w) = s.client_reader.take() {
            w.wake();
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Gone>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Gone>> {
        Poll::Ready(Ok(()))
    }
}

impl Drop for ServerEnd {
    fn drop(&mut self) {
        let mut s = lock(&self.0);
        s.server_gone = true;
        if let Some(w) = s.client_reader.take() {
            w.wake();
        }
    }
}

/// A message the server sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    /// A text message (every `graphql-transport-ws` message).
    Text(String),
    /// A close frame: code and reason.
    Close(Option<(u16, String)>),
    /// Anything else (binary, WebSocket-level ping or pong), debug-printed.
    Other(String),
}

impl fmt::Display for WsMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(t) => f.write_str(t),
            Self::Close(Some((code, reason))) => write!(f, "close {code} {reason}"),
            Self::Close(None) => f.write_str("close"),
            Self::Other(o) => f.write_str(o),
        }
    }
}

/// What ended an operation in [`WsClient::operation`] other than
/// `complete`.
#[derive(Debug, Clone, PartialEq)]
pub enum OperationError {
    /// The server sent `error` with these GraphQL errors (a request
    /// error: nothing was executed).
    Error(Box<TestResponse>),
    /// The connection ended first (the last message, if any).
    Closed(Option<WsMessage>),
}

/// A `graphql-transport-ws` client connected to a [`GraphQLWs`] over an
/// in-memory socket. Dropping it hangs up.
pub struct WsClient {
    socket: Socket,
    /// Messages received for other operations while waiting for one, in
    /// arrival order.
    stash: VecDeque<WsMessage>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl fmt::Debug for WsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsClient")
            .field("stashed", &self.stash.len())
            .finish_non_exhaustive()
    }
}

impl Drop for WsClient {
    fn drop(&mut self) {
        self.hang_up();
    }
}

impl WsClient {
    /// Connect to `ws` (spawns [`GraphQLWs::serve`] on the current tokio
    /// runtime), as if upgraded from a request without headers.
    ///
    /// # Panics
    ///
    /// Outside a tokio runtime.
    pub fn connect(ws: &GraphQLWs) -> Self {
        Self::connect_with(ws, http::Request::new(()))
    }

    /// Connect as if upgraded from `request` (its headers reach the init
    /// and context hooks).
    ///
    /// # Panics
    ///
    /// Outside a tokio runtime.
    pub fn connect_with(ws: &GraphQLWs, request: http::Request<()>) -> Self {
        let socket: Socket = Arc::default();
        let (parts, ()) = request.into_parts();
        let server_end = ServerEnd(Arc::clone(&socket));
        let ws = ws.clone();
        let task = tokio::spawn(async move { ws.serve(parts, server_end).await });
        Self {
            socket,
            stash: VecDeque::new(),
            task: Some(task),
        }
    }

    /// Send a text message.
    pub fn send(&self, text: &str) {
        self.send_message(Message::Text(text.into()));
    }

    /// Send any WebSocket message.
    pub fn send_message(&self, message: Message) {
        let mut s = lock(&self.socket);
        if s.client_gone {
            return;
        }
        s.to_server.push_back(message);
        if let Some(w) = s.server_reader.take() {
            w.wake();
        }
    }

    /// Stop sending: the server sees the socket's stream end.
    pub fn hang_up(&mut self) {
        let mut s = lock(&self.socket);
        s.client_gone = true;
        if let Some(w) = s.server_reader.take() {
            w.wake();
        }
    }

    /// The next message, or `None` once the server's end is gone and every
    /// message was read.
    pub async fn recv(&mut self) -> Option<WsMessage> {
        if let Some(m) = self.stash.pop_front() {
            return Some(m);
        }
        std::future::poll_fn(|cx| {
            let mut s = lock(&self.socket);
            if let Some(m) = s.to_client.pop_front() {
                return Poll::Ready(Some(convert(m)));
            }
            if s.server_gone {
                return Poll::Ready(None);
            }
            s.client_reader = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// The next message if one was sent already (no waiting).
    pub fn try_recv(&mut self) -> Option<WsMessage> {
        self.stash
            .pop_front()
            .or_else(|| lock(&self.socket).to_client.pop_front().map(convert))
    }

    /// The next text message, as a string (a close frame as
    /// `close <code> <reason>`), skipping WebSocket pings and pongs.
    ///
    /// # Panics
    ///
    /// If the connection ended.
    pub async fn recv_text(&mut self) -> String {
        loop {
            match self.recv().await {
                Some(WsMessage::Other(_)) => {}
                Some(m) => return m.to_string(),
                None => panic!("the connection ended"),
            }
        }
    }

    /// Send `connection_init` (with `payload`, a JSON object) and return
    /// the server's answer (`{"type":"connection_ack"}`, or a close).
    pub async fn init(&mut self, payload: Option<&str>) -> String {
        match payload {
            Some(p) => self.send(&format!(r#"{{"type":"connection_init","payload":{p}}}"#)),
            None => self.send(r#"{"type":"connection_init"}"#),
        }
        self.recv_text().await
    }

    /// Send `subscribe` for `query` with operation id `id`.
    pub fn subscribe(&self, id: &str, query: &str) {
        self.subscribe_with(id, query, None);
    }

    /// Send `subscribe` with variables (a JSON object).
    pub fn subscribe_with(&self, id: &str, query: &str, variables: Option<Value>) {
        let mut payload = vec![("query", Value::from(query))];
        if let Some(v) = variables {
            payload.push(("variables", v));
        }
        let message = Value::object([
            ("id", Value::from(id)),
            ("type", Value::from("subscribe")),
            ("payload", Value::object(payload)),
        ]);
        self.send(&message.to_json_string());
    }

    /// Send `complete` for operation `id` (cancel it).
    pub fn complete(&self, id: &str) {
        self.send(&format!(r#"{{"id":"{id}","type":"complete"}}"#));
    }

    /// The `next` payloads of operation `id` until its `complete`. Messages
    /// for other operations are kept for later [`recv`](Self::recv)s.
    pub async fn operation(&mut self, id: &str) -> Result<Vec<TestResponse>, OperationError> {
        let mut out = Vec::new();
        loop {
            match self.next_for(id).await? {
                Some(r) => out.push(r),
                None => return Ok(out),
            }
        }
    }

    /// The next `next` payload of operation `id`, or `None` at its
    /// `complete`. Messages for other operations are kept for later
    /// [`recv`](Self::recv)s.
    ///
    /// # Panics
    ///
    /// On a message for `id` that is not a well-formed `next`, `error` or
    /// `complete`.
    pub async fn next_for(&mut self, id: &str) -> Result<Option<TestResponse>, OperationError> {
        let mut skipped = Vec::new();
        let result = loop {
            let message = std::future::poll_fn(|cx| {
                let mut s = lock(&self.socket);
                if let Some(m) = s.to_client.pop_front() {
                    return Poll::Ready(Some(convert(m)));
                }
                if s.server_gone {
                    return Poll::Ready(None);
                }
                s.client_reader = Some(cx.waker().clone());
                Poll::Pending
            });
            let message = match self.stash_position(id) {
                Some(i) => self.stash.remove(i),
                None => message.await,
            };
            let Some(message) = message else {
                break Err(OperationError::Closed(None));
            };
            let WsMessage::Text(text) = &message else {
                if matches!(message, WsMessage::Close(_)) {
                    break Err(OperationError::Closed(Some(message)));
                }
                continue;
            };
            let Ok(Value::Object(mut obj)) = Value::from_json(text) else {
                panic!("not a JSON message: {text}");
            };
            if obj.get("id").and_then(Value::as_str) != Some(id) {
                skipped.push(message);
                continue;
            }
            let kind = obj.get("type").and_then(Value::as_str).map(str::to_owned);
            match kind.as_deref() {
                Some("next") => {
                    let payload = obj.shift_remove("payload").unwrap_or(Value::Null);
                    match response_from_value(payload) {
                        Ok(r) => break Ok(Some(TestResponse::new(r))),
                        Err(e) => panic!("`next` payload is not a GraphQL response ({e}): {text}"),
                    }
                }
                Some("complete") => break Ok(None),
                Some("error") => {
                    let errors = match obj.shift_remove("payload") {
                        Some(Value::List(errors)) => errors
                            .into_iter()
                            .map(error_from_value)
                            .collect::<Result<Vec<_>, _>>()
                            .unwrap_or_else(|e| panic!("invalid `error` payload ({e}): {text}")),
                        _ => panic!("invalid `error` payload: {text}"),
                    };
                    break Err(OperationError::Error(Box::new(TestResponse::new(
                        artemis_server::Response::from_errors(errors),
                    ))));
                }
                _ => panic!("unexpected message for operation {id:?}: {text}"),
            }
        };
        // Keep what belonged to other operations, in arrival order.
        self.stash.extend(skipped);
        result
    }

    fn stash_position(&self, id: &str) -> Option<usize> {
        self.stash.iter().position(|m| match m {
            WsMessage::Text(t) => Value::from_json(t).is_ok_and(|v| {
                v.as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(Value::as_str)
                    == Some(id)
            }),
            _ => false,
        })
    }

    /// Hang up and wait until the server's connection task has ended.
    ///
    /// # Panics
    ///
    /// If the connection task panicked.
    pub async fn close(mut self) {
        self.hang_up();
        if let Some(task) = self.task.take() {
            task.await.expect("the connection task");
        }
    }
}

fn convert(m: Message) -> WsMessage {
    match m {
        Message::Text(t) => WsMessage::Text(t.as_str().to_owned()),
        Message::Close(frame) => WsMessage::Close(
            frame.map(|CloseFrame { code, reason }| (code, reason.as_str().to_owned())),
        ),
        other => WsMessage::Other(format!("{other:?}")),
    }
}
