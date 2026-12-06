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

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use artemis_axum::ws::GraphQLWs;
use artemis_core::Value;
use artemis_core::json::{self, TopLevel};
use axum::extract::ws::{CloseFrame, Message};
use futures_core::Stream;
use futures_sink::Sink;

use crate::decode::{error_from_value, response_from_value};
use crate::response::TestResponse;

mod check;
#[cfg(test)]
mod equivalence;

#[derive(Default)]
struct Shared {
    to_server: VecDeque<Message>,
    to_client: VecDeque<Message>,
    client_gone: bool,
    server_gone: bool,
    server_reader: Option<Waker>,
    client_reader: Option<Waker>,
    /// The protocol checker (spec/WsClient.tla): sees every read and write
    /// in the order the server did them.
    checker: check::Checker,
    /// Messages pushed to the client so far.
    sent: usize,
    /// The first violation: the index of the message it was found at, and
    /// the description with the transcript.
    violation: Option<(usize, String)>,
    /// Operation ids the client sent `subscribe` for.
    subscribed: std::collections::HashSet<String>,
}

impl Shared {
    fn push_to_client(&mut self, message: Message) {
        self.to_client.push_back(message);
        self.sent += 1;
        if let Some(w) = self.client_reader.take() {
            w.wake();
        }
    }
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
            let answering = s.checker.answers_peer_close();
            s.checker.read(&m);
            // axum's WebSocket (tungstenite) answers a close frame by
            // itself when it reads one and has not sent its own: echo it.
            if let Message::Close(frame) = &m
                && !answering
                && s.checker.answers_peer_close()
            {
                s.push_to_client(Message::Close(frame.clone().map(answer)));
            }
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
        if let Err(e) = s.checker.write(&item)
            && s.violation.is_none()
        {
            let at = s.sent;
            let message = format!(
                "graphql-transport-ws violation by the server: {e}\n{}",
                s.checker.transcript()
            );
            s.violation = Some((at, message));
        }
        s.push_to_client(item);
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

enum ParsedOpMsg {
    Next(Value),
    Complete,
    Error(Value),
    Other,
}

fn parse_op_message(text: &str) -> Option<(Option<String>, ParsedOpMsg)> {
    #[derive(Clone, Copy)]
    enum Kind {
        Next,
        Complete,
        Error,
        Other,
    }
    let mut id: Option<String> = None;
    let mut kind = Kind::Other;
    let mut payload = Value::Null;
    let top = json::parse_object_members(text.as_bytes(), |key, value| match key {
        "id" => {
            id = match value {
                Value::String(s) => Some(s),
                _ => None,
            };
        }
        "type" => {
            kind = match value {
                Value::String(ref s) if s == "next" => Kind::Next,
                Value::String(ref s) if s == "complete" => Kind::Complete,
                Value::String(ref s) if s == "error" => Kind::Error,
                _ => Kind::Other,
            };
        }
        "payload" => payload = value,
        _ => {}
    })
    .ok()?;
    if !matches!(top, TopLevel::Object) {
        return None;
    }
    let parsed = match kind {
        Kind::Next => ParsedOpMsg::Next(payload),
        Kind::Complete => ParsedOpMsg::Complete,
        Kind::Error => ParsedOpMsg::Error(payload),
        Kind::Other => ParsedOpMsg::Other,
    };
    Some((id, parsed))
}

struct Stashed {
    message: WsMessage,
    /// Already-parsed operation message (so `next_for` never parses a
    /// stashed message twice).
    parsed: Option<ParsedOpMsg>,
}

/// A `graphql-transport-ws` client connected to a [`GraphQLWs`] over an
/// in-memory socket. Dropping it hangs up.
pub struct WsClient {
    socket: Socket,
    /// Messages received for other operations while waiting for one, in
    /// arrival order. Slots claimed out of order by `next_for` become `None`
    /// tombstones and are trimmed from the front.
    stash: VecDeque<Option<Stashed>>,
    /// Sequence number of `stash[0]`.
    stash_head: usize,
    /// Live (`Some`) entries currently in `stash`.
    stashed_count: usize,
    /// Per-operation-id queue of sequence numbers into `stash`.
    stash_by_id: HashMap<String, VecDeque<usize>>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// Messages taken off the socket so far.
    received: usize,
}

impl fmt::Debug for WsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsClient")
            .field("stashed", &self.stashed_count)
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
            stash_head: 0,
            stashed_count: 0,
            stash_by_id: HashMap::new(),
            task: Some(task),
            received: 0,
        }
    }

    /// Send a text message.
    pub fn send(&self, text: &str) {
        self.send_message(Message::Text(text.into()));
    }

    /// Send any WebSocket message.
    pub fn send_message(&self, message: Message) {
        let mut s = lock(&self.socket);
        if let check::ClientMsg::Subscribe(id) = check::classify_client(&message)
            && !s.subscribed.contains(id.as_ref())
        {
            s.subscribed.insert(id.into_owned());
        }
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
    ///
    /// # Panics
    ///
    /// On a message the server may not send at that point of the
    /// protocol (see [`WsClient`]); the message shows the transcript.
    pub async fn recv(&mut self) -> Option<WsMessage> {
        if let Some(m) = self.pop_stashed() {
            return Some(m);
        }
        std::future::poll_fn(|cx| self.poll_socket(cx)).await
    }

    /// Take the next message off the socket, checking it.
    fn poll_socket(&mut self, cx: &mut Context<'_>) -> Poll<Option<WsMessage>> {
        let mut s = lock(&self.socket);
        if let Some(m) = s.to_client.pop_front() {
            let index = self.received;
            self.received += 1;
            if let Some((at, violation)) = &s.violation
                && *at == index
            {
                let violation = violation.clone();
                drop(s);
                panic!("{violation}");
            }
            return Poll::Ready(Some(convert(m)));
        }
        if s.server_gone {
            return Poll::Ready(None);
        }
        s.client_reader = Some(cx.waker().clone());
        Poll::Pending
    }

    /// The next message if one was sent already (no waiting).
    ///
    /// # Panics
    ///
    /// As [`recv`](Self::recv).
    pub fn try_recv(&mut self) -> Option<WsMessage> {
        if let Some(m) = self.pop_stashed() {
            return Some(m);
        }
        match self.poll_socket(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(m) => m,
            Poll::Pending => None,
        }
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
        if !lock(&self.socket).subscribed.contains(id) {
            panic!("next_for({id:?}): this client never subscribed operation {id:?}");
        }
        let mut out = Vec::new();
        loop {
            match self.next_for_subscribed(id).await? {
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
    /// If this client never sent `subscribe` for `id` (nothing could
    /// arrive: it would wait for ever); on a message for `id` that is not a
    /// well-formed `next`, `error` or `complete`; as [`recv`](Self::recv).
    #[track_caller]
    pub fn next_for(
        &mut self,
        id: &str,
    ) -> impl Future<Output = Result<Option<TestResponse>, OperationError>> + '_ {
        if !lock(&self.socket).subscribed.contains(id) {
            panic!("next_for({id:?}): this client never subscribed operation {id:?}");
        }
        let id = id.to_owned();
        async move { self.next_for_subscribed(&id).await }
    }

    async fn next_for_subscribed(
        &mut self,
        id: &str,
    ) -> Result<Option<TestResponse>, OperationError> {
        loop {
            let (message, parsed) = if let Some(stashed) = self.pop_stashed_for(id) {
                (stashed.message, stashed.parsed)
            } else {
                let Some(message) = std::future::poll_fn(|cx| self.poll_socket(cx)).await else {
                    return Err(OperationError::Closed(None));
                };
                (message, None)
            };
            let WsMessage::Text(text) = &message else {
                if matches!(message, WsMessage::Close(_)) {
                    return Err(OperationError::Closed(Some(message)));
                }
                continue;
            };
            let parsed = if let Some(p) = parsed {
                p
            } else {
                let Some((msg_id, parsed)) = parse_op_message(text) else {
                    panic!("not a JSON message: {text}");
                };
                if msg_id.as_deref() != Some(id) {
                    self.push_stash(message, msg_id, Some(parsed));
                    continue;
                }
                parsed
            };
            match parsed {
                ParsedOpMsg::Next(payload) => match response_from_value(payload) {
                    Ok(r) => return Ok(Some(TestResponse::new(r))),
                    Err(e) => panic!("`next` payload is not a GraphQL response ({e}): {text}"),
                },
                ParsedOpMsg::Complete => return Ok(None),
                ParsedOpMsg::Error(payload) => {
                    let errors = match payload {
                        Value::List(errors) => errors
                            .into_iter()
                            .map(error_from_value)
                            .collect::<Result<Vec<_>, _>>()
                            .unwrap_or_else(|e| panic!("invalid `error` payload ({e}): {text}")),
                        _ => panic!("invalid `error` payload: {text}"),
                    };
                    return Err(OperationError::Error(Box::new(TestResponse::new(
                        artemis_server::Response::from_errors(errors),
                    ))));
                }
                ParsedOpMsg::Other => panic!("unexpected message for operation {id:?}: {text}"),
            }
        }
    }

    fn push_stash(&mut self, message: WsMessage, id: Option<String>, parsed: Option<ParsedOpMsg>) {
        let seq = self.stash_head + self.stash.len();
        self.stash.push_back(Some(Stashed { message, parsed }));
        self.stashed_count += 1;
        if let Some(id) = id {
            self.stash_by_id.entry(id).or_default().push_back(seq);
        }
    }

    fn pop_stashed(&mut self) -> Option<WsMessage> {
        while let Some(slot) = self.stash.pop_front() {
            self.stash_head += 1;
            if let Some(stashed) = slot {
                self.stashed_count -= 1;
                if self.stashed_count == 0 {
                    self.stash.clear();
                    self.stash_by_id.clear();
                }
                return Some(stashed.message);
            }
        }
        None
    }

    fn pop_stashed_for(&mut self, id: &str) -> Option<Stashed> {
        let queue = self.stash_by_id.get_mut(id)?;
        let mut found = None;
        while let Some(seq) = queue.pop_front() {
            if seq < self.stash_head {
                continue;
            }
            let idx = seq - self.stash_head;
            if let Some(stashed) = self.stash.get_mut(idx).and_then(Option::take) {
                self.stashed_count -= 1;
                found = Some(stashed);
                break;
            }
        }
        if queue.is_empty() {
            self.stash_by_id.remove(id);
        }
        while matches!(self.stash.front(), Some(None)) {
            self.stash.pop_front();
            self.stash_head += 1;
        }
        found
    }

    /// Hang up and wait until the server's connection task has ended.
    ///
    /// # Panics
    ///
    /// If the connection task panicked, or if the server sent a message
    /// it may not send at that point of the protocol (also one the test
    /// did not read).
    pub async fn close(mut self) {
        self.hang_up();
        if let Some(task) = self.task.take() {
            task.await.expect("the connection task");
        }
        let violation = lock(&self.socket).violation.take();
        if let Some((_, violation)) = violation {
            panic!("{violation}");
        }
    }
}

/// The reply tungstenite sends to a close frame: the same frame, or
/// `1002` for a code a peer may not send (RFC 6455 §7.4).
fn answer(frame: CloseFrame) -> CloseFrame {
    let allowed = matches!(frame.code, 1000..=1003 | 1007..=1014 | 3000..=4999);
    if allowed {
        frame
    } else {
        CloseFrame {
            code: 1002,
            reason: "Protocol violation".into(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::block_on;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    /// A hand-driven server end: reads what the client sent and writes
    /// whatever the test says, as a (mis)behaving server would.
    struct FakeServer(ServerEnd);

    impl FakeServer {
        fn read(&mut self) -> Message {
            let mut cx = Context::from_waker(Waker::noop());
            match Pin::new(&mut self.0).poll_next(&mut cx) {
                Poll::Ready(Some(Ok(m))) => m,
                other => panic!("nothing to read: {other:?}"),
            }
        }

        fn write(&mut self, text: &str) {
            Pin::new(&mut self.0)
                .start_send(Message::Text(text.into()))
                .unwrap_or_else(|_| panic!("the client is gone"));
        }

        fn close(&mut self, code: u16, reason: &str) {
            let frame = CloseFrame {
                code,
                reason: reason.into(),
            };
            let _ = Pin::new(&mut self.0).start_send(Message::Close(Some(frame)));
        }
    }

    fn pair() -> (WsClient, FakeServer) {
        let socket: Socket = Arc::default();
        let server = FakeServer(ServerEnd(Arc::clone(&socket)));
        let client = WsClient {
            socket,
            stash: VecDeque::new(),
            stash_head: 0,
            stashed_count: 0,
            stash_by_id: HashMap::new(),
            task: None,
            received: 0,
        };
        (client, server)
    }

    /// Init, ack, subscribe `1`, all read by the server.
    fn ready() -> (WsClient, FakeServer) {
        let (client, mut server) = pair();
        client.send(r#"{"type":"connection_init"}"#);
        server.read();
        server.write(r#"{"type":"connection_ack"}"#);
        client.subscribe("1", "subscription { a }");
        server.read();
        (client, server)
    }

    const NEXT_1: &str = r#"{"id":"1","type":"next","payload":{"data":{"a":1}}}"#;
    const COMPLETE_1: &str = r#"{"id":"1","type":"complete"}"#;

    fn violation(f: impl FnOnce()) -> String {
        let payload = catch_unwind(AssertUnwindSafe(f))
            .expect_err("the client accepted a frame the protocol forbids");
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default();
        assert!(
            message.contains("graphql-transport-ws violation"),
            "unexpected panic: {message}"
        );
        message
    }

    /// Read everything the server wrote.
    fn drain(client: &mut WsClient) {
        while block_on(client.recv()).is_some() {}
    }

    #[test]
    fn w1_next_after_complete() {
        let (mut client, mut server) = ready();
        server.write(NEXT_1);
        server.write(COMPLETE_1);
        server.write(NEXT_1);
        drop(server);
        assert_eq!(block_on(client.operation("1")).unwrap().len(), 1);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w2_next_after_the_clients_complete_was_read() {
        let (mut client, mut server) = ready();
        server.write(NEXT_1);
        client.complete("1");
        server.read();
        server.write(NEXT_1);
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w3_next_for_an_operation_never_subscribed() {
        let (mut client, mut server) = ready();
        server.write(r#"{"id":"2","type":"next","payload":{"data":{"a":1}}}"#);
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w4_next_before_connection_ack() {
        let (mut client, mut server) = pair();
        client.send(r#"{"type":"connection_init"}"#);
        client.subscribe("1", "subscription { a }");
        server.read();
        server.read();
        server.write(NEXT_1);
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w5_a_second_connection_ack() {
        let (mut client, mut server) = ready();
        server.write(r#"{"type":"connection_ack"}"#);
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w6_a_frame_after_the_servers_close_frame() {
        let (mut client, mut server) = ready();
        server.close(1001, "going away");
        server.write(NEXT_1);
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w7_a_duplicate_subscribe_closes_with_4409() {
        let (mut client, mut server) = ready();
        server.write(NEXT_1);
        client.subscribe("1", "subscription { a }");
        server.read();
        server.close(4400, "wrong");
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w8_a_subscribe_before_connection_init_closes_with_4401() {
        let (mut client, mut server) = pair();
        client.subscribe("1", "subscription { a }");
        server.read();
        server.close(4403, "Forbidden");
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w9_a_second_connection_init_closes_with_4429() {
        let (mut client, mut server) = ready();
        client.send(r#"{"type":"connection_init"}"#);
        server.read();
        server.close(1000, "");
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w10_nothing_is_written_after_the_clients_close_frame() {
        let (mut client, mut server) = ready();
        client.send_message(Message::Close(None));
        server.read();
        server.write(NEXT_1);
        drop(server);
        violation(|| drain(&mut client));
    }

    #[test]
    fn w11_close_reports_a_violation_nobody_read() {
        let (client, mut server) = ready();
        server.write(r#"{"id":"9","type":"complete"}"#);
        drop(server);
        violation(|| block_on(client.close()));
    }

    /// WsClient.tla's first counterexample (a false alarm, W-14): `1`
    /// refused at the operation limit, cancelled, subscribed again and
    /// accepted. The refusal, queued first, answers the cancelled
    /// subscribe, not the new one, which then streams.
    #[test]
    fn w14_a_refusal_owed_to_a_cancelled_subscribe_is_not_the_answer_to_the_next() {
        let (mut client, mut server) = ready();
        client.complete("1");
        server.read();
        client.subscribe("1", "subscription { a }");
        server.read();
        server.write(r#"{"id":"1","type":"error","payload":[{"message":"too many operations"}]}"#);
        server.write(NEXT_1);
        server.write(COMPLETE_1);
        drop(server);
        drain(&mut client);
    }

    /// Once a `next` for the id is written, every owed refusal has been
    /// written: a later `error` answers the stream, and a second one is
    /// flagged.
    #[test]
    fn w15_no_refusal_is_owed_once_the_id_streams() {
        let (mut client, mut server) = ready();
        client.complete("1");
        server.read();
        client.subscribe("1", "subscription { a }");
        server.read();
        server.write(NEXT_1);
        server.write(r#"{"id":"1","type":"error","payload":[{"message":"boom"}]}"#);
        server.write(r#"{"id":"1","type":"error","payload":[{"message":"boom"}]}"#);
        drop(server);
        violation(|| drain(&mut client));
    }
}
