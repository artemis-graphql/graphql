//! An in-memory WebSocket with a bounded server-to-client buffer.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use artemis_core::{Value, json};
use artemis_server::stream::Stream;
use axum::extract::ws::{CloseFrame, Message};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// In-memory WebSocket.

struct Outbound {
    queue: VecDeque<Message>,
    capacity: usize,
    /// The client side is gone.
    client_gone: bool,
    /// The server side is gone.
    server_gone: bool,
    reader: Option<Waker>,
    writer: Option<Waker>,
}

/// The server's end of an in-memory WebSocket: a `Stream` of what the
/// client sent and a `Sink` into a buffer of `capacity` messages the client
/// reads from.
pub struct ServerSocket {
    inbound: mpsc::UnboundedReceiver<Message>,
    outbound: Arc<Mutex<Outbound>>,
}

/// The client's end.
pub struct ClientSocket {
    inbound: Option<mpsc::UnboundedSender<Message>>,
    outbound: Arc<Mutex<Outbound>>,
}

/// A connected pair; the server may have `capacity` unread messages in
/// flight before its sink reports not ready.
pub fn socket_pair(capacity: usize) -> (ServerSocket, ClientSocket) {
    let (tx, rx) = mpsc::unbounded_channel();
    let outbound = Arc::new(Mutex::new(Outbound {
        queue: VecDeque::new(),
        capacity,
        client_gone: false,
        server_gone: false,
        reader: None,
        writer: None,
    }));
    (
        ServerSocket {
            inbound: rx,
            outbound: Arc::clone(&outbound),
        },
        ClientSocket {
            inbound: Some(tx),
            outbound,
        },
    )
}

impl Stream for ServerSocket {
    type Item = Result<Message, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inbound.poll_recv(cx).map(|m| m.map(Ok))
    }
}

/// The peer is gone.
#[derive(Debug)]
pub struct Gone;

impl futures_util::Sink<Message> for ServerSocket {
    type Error = Gone;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Gone>> {
        let mut out = self.outbound.lock().unwrap();
        if out.client_gone {
            return Poll::Ready(Err(Gone));
        }
        if out.queue.len() < out.capacity {
            Poll::Ready(Ok(()))
        } else {
            out.writer = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Gone> {
        let mut out = self.outbound.lock().unwrap();
        if out.client_gone {
            return Err(Gone);
        }
        out.queue.push_back(item);
        if let Some(w) = out.reader.take() {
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

impl Drop for ServerSocket {
    fn drop(&mut self) {
        let mut out = self.outbound.lock().unwrap();
        out.server_gone = true;
        if let Some(w) = out.reader.take() {
            w.wake();
        }
    }
}

impl Drop for ClientSocket {
    fn drop(&mut self) {
        let mut out = self.outbound.lock().unwrap();
        out.client_gone = true;
        if let Some(w) = out.writer.take() {
            w.wake();
        }
    }
}

impl ClientSocket {
    pub fn send(&self, message: Message) {
        if let Some(tx) = &self.inbound {
            let _ = tx.send(message);
        }
    }

    pub fn send_text(&self, text: &str) {
        self.send(Message::Text(text.into()));
    }

    /// Stop sending (the server sees the end of the stream).
    pub fn hang_up(&mut self) {
        self.inbound = None;
    }

    /// The next message, or `None` once the server is gone and everything
    /// was read.
    pub async fn recv(&self) -> Option<Message> {
        std::future::poll_fn(|cx| {
            let mut out = self.outbound.lock().unwrap();
            if let Some(m) = out.queue.pop_front() {
                if let Some(w) = out.writer.take() {
                    w.wake();
                }
                return Poll::Ready(Some(m));
            }
            if out.server_gone {
                return Poll::Ready(None);
            }
            out.reader = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Messages written by the server and not read yet.
    pub fn unread(&self) -> usize {
        self.outbound.lock().unwrap().queue.len()
    }

    /// Whether the server dropped its end.
    pub fn server_gone(&self) -> bool {
        self.outbound.lock().unwrap().server_gone
    }
}

/// What a client reads, decoded for assertions.
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    /// A text message, as JSON.
    Json(Value),
    /// A close frame.
    Close(u16, String),
    /// Anything else.
    Other(String),
}

impl Received {
    pub fn of(message: Message) -> Self {
        match message {
            Message::Text(t) => {
                Self::Json(json::parse(t.as_str()).unwrap_or_else(|e| panic!("{e}: {t}")))
            }
            Message::Close(Some(CloseFrame { code, reason })) => {
                Self::Close(code, reason.as_str().to_owned())
            }
            Message::Close(None) => Self::Close(1005, String::new()),
            other => Self::Other(format!("{other:?}")),
        }
    }

    /// The message's text form (compact JSON or `close <code> <reason>`).
    pub fn text(&self) -> String {
        match self {
            Self::Json(v) => v.to_json_string(),
            Self::Close(code, reason) => format!("close {code} {reason}"),
            Self::Other(s) => s.clone(),
        }
    }
}
