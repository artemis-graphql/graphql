//! The `graphql-transport-ws` protocol checker inside the in-memory
//! socket (spec/WsClient.tla, `chk`).
//!
//! The socket sees every client message when the server *reads* it and
//! every frame when the server *writes* it, in the order the connection
//! task did both, so the checker knows exactly what the server had handled
//! when it wrote each frame. It tracks two explicit machines:
//!
//! - the connection, [`Conn`], moved by [`conn_read`] and [`conn_write`];
//! - each operation id, [`Op`] plus a count of refusals that may still be
//!   owed, moved by [`op_event`].
//!
//! The checker knows the protocol, not the server's configuration: it does
//! not know `max_operations`, so a `subscribe` read while an earlier one
//! for the same id is unanswered may have been refused (`error` owed) or
//! be a duplicate (4409); it accepts either. Frames the server may write
//! are exactly those of `WsConnection.tla` (checked by `WsClient.tla`,
//! with the control queue and operation frames it abstracts).

use std::collections::HashMap;

use artemis_core::Value;
use axum::extract::ws::Message;

/// The connection, as far as the server's frames are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Conn {
    /// `connection_init` not read yet.
    AwaitingInit,
    /// `connection_init` read, `connection_ack` not written yet.
    Initialising,
    /// `connection_ack` written.
    Ready,
    /// A message was read that requires the connection to close with
    /// `code` (4401, 4409, 4429); `init_read` / `acked` as before it.
    Expecting {
        code: u16,
        init_read: bool,
        acked: bool,
    },
    /// The server wrote its close frame.
    Closed,
    /// The server read the client's close frame (the socket answers it).
    PeerClosed,
}

/// A client message, as the server decodes it (artemis-axum
/// `ws::message::decode_general`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClientMsg {
    Init,
    Subscribe(String),
    Complete(String),
    CloseFrame,
    /// `ping`, `pong`, a WebSocket ping or pong, or a message the server
    /// closes with 4400.
    Other,
}

/// What a client message does to the connection. `streaming`: the
/// subscribed id has an operation known to be running (it wrote `next`).
pub(crate) fn conn_read(conn: Conn, msg: &ClientMsg, streaming: bool) -> Conn {
    match (conn, msg) {
        (Conn::Closed, _) => Conn::Closed,
        (_, ClientMsg::CloseFrame) => Conn::PeerClosed,
        (Conn::AwaitingInit, ClientMsg::Init) => Conn::Initialising,
        (Conn::AwaitingInit, ClientMsg::Subscribe(_)) => Conn::Expecting {
            code: 4401,
            init_read: false,
            acked: false,
        },
        (Conn::Initialising, ClientMsg::Init) => Conn::Expecting {
            code: 4429,
            init_read: true,
            acked: false,
        },
        (Conn::Ready, ClientMsg::Init) => Conn::Expecting {
            code: 4429,
            init_read: true,
            acked: true,
        },
        (Conn::Ready, ClientMsg::Subscribe(_)) if streaming => Conn::Expecting {
            code: 4409,
            init_read: true,
            acked: true,
        },
        // A subscribe while the hook runs is 4401 or, when the hook has
        // just accepted (the ack queued, not written), registered: either.
        (Conn::Initialising | Conn::Ready, ClientMsg::Subscribe(_))
        | (_, ClientMsg::Complete(_) | ClientMsg::Other)
        | (Conn::Expecting { .. } | Conn::PeerClosed, _) => conn,
    }
}

/// A frame the server wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerFrame {
    Ack,
    /// `ping` / `pong`, or a WebSocket ping or pong.
    Control,
    Next(String),
    Complete(String),
    Error(String),
    Close(u16),
    /// Not a `graphql-transport-ws` server message.
    Unknown,
}

/// Which operation frame (for [`conn_write`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Write {
    Ack,
    Control,
    /// `next` or `complete`.
    OpFrame,
    Error,
    Close(u16),
    Unknown,
}

/// What a frame does to the connection, or why the server may not write it.
#[allow(clippy::match_same_arms)] // one row per protocol rule
pub(crate) fn conn_write(conn: Conn, write: Write) -> Result<Conn, String> {
    match (conn, write) {
        (Conn::Closed, _) => Err("a frame after the server's close frame".to_owned()),
        (Conn::PeerClosed, _) => {
            Err("a frame after the server read the client's close frame".to_owned())
        }
        (_, Write::Unknown) => Err("not a graphql-transport-ws server message".to_owned()),
        (_, Write::Control) => Ok(conn),
        (Conn::AwaitingInit, Write::Ack) => {
            Err("connection_ack before connection_init was read".to_owned())
        }
        (Conn::Initialising, Write::Ack) => Ok(Conn::Ready),
        (Conn::Ready, Write::Ack) => Err("a second connection_ack".to_owned()),
        (
            Conn::Expecting {
                code,
                init_read,
                acked,
            },
            Write::Ack,
        ) => {
            if init_read && !acked {
                Ok(Conn::Expecting {
                    code,
                    init_read,
                    acked: true,
                })
            } else if acked {
                Err("a second connection_ack".to_owned())
            } else {
                Err("connection_ack before connection_init was read".to_owned())
            }
        }
        (Conn::Ready, Write::OpFrame | Write::Error) => Ok(conn),
        (Conn::AwaitingInit | Conn::Initialising, Write::OpFrame | Write::Error)
        | (Conn::Expecting { acked: false, .. }, Write::Error) => {
            Err("an operation frame before connection_ack".to_owned())
        }
        (Conn::Expecting { code, .. }, Write::OpFrame) => Err(format!(
            "an operation frame after a message that closes the connection with {code}"
        )),
        // Only refusals (control replies) may still go out; `op_event`
        // checks it is one.
        (Conn::Expecting { acked: true, .. }, Write::Error) => Ok(conn),
        (Conn::Expecting { code, .. }, Write::Close(c)) if c != code && c != 1009 => Err(format!(
            "closed with {c}, where the client's message requires {code}"
        )),
        (_, Write::Close(_)) => Ok(Conn::Closed),
    }
}

/// One operation id. The model's `subs` / `framed`: `Requested` is one
/// unanswered `subscribe`, `Requested2` two (the first may have been
/// refused), `Streaming*` the same after a `next` (so the server
/// registered it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Op {
    #[default]
    Idle,
    Requested,
    Requested2,
    Streaming,
    Streaming2,
}

/// What happens to an operation id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpEvent {
    /// A `subscribe` the server registers or refuses (not a 4401 / 4409).
    Subscribe,
    /// The client's `complete`, read.
    Cancel,
    Next,
    Complete,
    /// `error`; `closing`: a message requiring a close was read (only a
    /// refusal may still be written).
    Error {
        closing: bool,
    },
}

/// Refusals (`error`) that may still come for subscribes the client
/// cancelled before they were answered, at most 2.
pub(crate) type Owed = u8;

/// The only place an operation id's state changes.
///
/// Refusals are control frames, queued when the `subscribe` is read and
/// written in order before any operation frame (`Connection::poll_write`).
/// So an owed refusal comes before any `error` for a later `subscribe` of
/// the same id, and once a `next` or `complete` for the id is written
/// every owed refusal has been written (or never will be).
#[allow(clippy::match_same_arms)] // one row per protocol rule
pub(crate) fn op_event(op: Op, owed: Owed, event: OpEvent) -> Result<(Op, Owed), &'static str> {
    use Op::{Idle, Requested, Requested2, Streaming, Streaming2};
    match (op, event) {
        (Idle, OpEvent::Subscribe) => Ok((Requested, owed)),
        (Requested | Requested2, OpEvent::Subscribe) => Ok((Requested2, owed)),
        // A known-running id is a 4409 (`conn_read`), not a subscription.
        (Streaming | Streaming2, OpEvent::Subscribe) => Ok((op, owed)),
        (Idle | Streaming | Streaming2, OpEvent::Cancel) => Ok((Idle, owed)),
        (Requested, OpEvent::Cancel) => Ok((Idle, (owed + 1).min(2))),
        (Requested2, OpEvent::Cancel) => Ok((Idle, 2)),
        (Idle, OpEvent::Next) => Err("`next` for an operation that is not running"),
        (Requested | Streaming, OpEvent::Next) => Ok((Streaming, 0)),
        (Requested2 | Streaming2, OpEvent::Next) => Ok((Streaming2, 0)),
        (Idle, OpEvent::Complete) => Err("`complete` for an operation that is not running"),
        (Requested | Streaming, OpEvent::Complete) => Ok((Idle, 0)),
        (Requested2, OpEvent::Complete) => Ok((Requested, 0)),
        (Streaming2, OpEvent::Complete) => Ok((Streaming, 0)),
        (_, OpEvent::Error { .. }) if owed > 0 => Ok((op, owed - 1)),
        (Requested, OpEvent::Error { .. }) | (Streaming, OpEvent::Error { closing: false }) => {
            Ok((Idle, 0))
        }
        (Requested2, OpEvent::Error { .. }) => Ok((Requested, 0)),
        (Streaming2, OpEvent::Error { closing: false }) => Ok((Streaming, 0)),
        (Idle, OpEvent::Error { .. }) => Err("`error` for an operation that is not running"),
        (Streaming | Streaming2, OpEvent::Error { closing: true }) => {
            Err("`error` for a running operation after a message that closes the connection")
        }
    }
}

/// The checker: the connection, every operation id, and the first
/// violation.
#[derive(Debug)]
pub(crate) struct Checker {
    conn: Conn,
    ops: HashMap<String, (Op, u8)>,
    /// The last events, for messages.
    transcript: Vec<String>,
}

impl Default for Checker {
    fn default() -> Self {
        Self {
            conn: Conn::AwaitingInit,
            ops: HashMap::new(),
            transcript: Vec::new(),
        }
    }
}

const TRANSCRIPT: usize = 16;

impl Checker {
    fn log(&mut self, line: String) {
        if self.transcript.len() == TRANSCRIPT {
            self.transcript.remove(0);
        }
        self.transcript.push(line);
    }

    /// The transcript, one event per line.
    pub(crate) fn transcript(&self) -> String {
        self.transcript.iter().fold(String::new(), |mut out, l| {
            out.push_str("  ");
            out.push_str(l);
            out.push('\n');
            out
        })
    }

    /// The server read `message`.
    pub(crate) fn read(&mut self, message: &Message) {
        let msg = classify_client(message);
        self.log(format!("server read   {}", show(message)));
        let streaming = match &msg {
            ClientMsg::Subscribe(id) => matches!(
                self.ops.get(id.as_str()),
                Some((Op::Streaming | Op::Streaming2, _))
            ),
            _ => false,
        };
        let before = self.conn;
        self.conn = conn_read(before, &msg, streaming);
        let registers = matches!(before, Conn::Initialising | Conn::Ready) && self.conn == before;
        match msg {
            ClientMsg::Subscribe(id) if registers => self.op(&id, OpEvent::Subscribe).ok(),
            ClientMsg::Complete(id) if !matches!(before, Conn::Closed | Conn::PeerClosed) => {
                self.op(&id, OpEvent::Cancel).ok()
            }
            _ => None,
        };
    }

    fn op(&mut self, id: &str, event: OpEvent) -> Result<(), String> {
        let (op, owed) = self.ops.get(id).copied().unwrap_or_default();
        let (next, owed) = op_event(op, owed, event).map_err(|e| format!("{e} ({id:?})"))?;
        self.ops.insert(id.to_owned(), (next, owed));
        Ok(())
    }

    /// The server wrote `message`: `Err` with the violation.
    pub(crate) fn write(&mut self, message: &Message) -> Result<(), String> {
        self.log(format!("server wrote  {}", show(message)));
        let frame = classify_server(message);
        let write = match &frame {
            ServerFrame::Ack => Write::Ack,
            ServerFrame::Control => Write::Control,
            ServerFrame::Next(_) | ServerFrame::Complete(_) => Write::OpFrame,
            ServerFrame::Error(_) => Write::Error,
            ServerFrame::Close(c) => Write::Close(*c),
            ServerFrame::Unknown => Write::Unknown,
        };
        let closing = matches!(self.conn, Conn::Expecting { .. });
        self.conn = conn_write(self.conn, write)?;
        match frame {
            ServerFrame::Next(id) => self.op(&id, OpEvent::Next),
            ServerFrame::Complete(id) => self.op(&id, OpEvent::Complete),
            ServerFrame::Error(id) => self.op(&id, OpEvent::Error { closing }),
            _ => Ok(()),
        }
    }

    /// Whether the server has read the client's close frame and not
    /// written its own (the socket then answers it).
    pub(crate) fn answers_peer_close(&self) -> bool {
        self.conn == Conn::PeerClosed
    }
}

fn show(message: &Message) -> String {
    match message {
        Message::Text(t) => t.as_str().to_owned(),
        Message::Close(Some(f)) => format!("close {} {}", f.code, f.reason.as_str()),
        Message::Close(None) => "close".to_owned(),
        other => format!("{other:?}"),
    }
}

fn object(message: &Message) -> Option<artemis_core::OrderedMap<String, Value>> {
    let text = match message {
        Message::Text(t) => t.as_str(),
        Message::Binary(b) => std::str::from_utf8(b).ok()?,
        _ => return None,
    };
    match Value::from_json(text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn non_empty_id(obj: &artemis_core::OrderedMap<String, Value>) -> Option<String> {
    match obj.get("id") {
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        _ => None,
    }
}

fn object_or_null(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null | Value::Object(_)))
}

/// The server's decoding of a client message (`decode_general`): an
/// invalid message is `Other` (the server closes with 4400).
pub(crate) fn classify_client(message: &Message) -> ClientMsg {
    if matches!(message, Message::Close(_)) {
        return ClientMsg::CloseFrame;
    }
    let Some(obj) = object(message) else {
        return ClientMsg::Other;
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("connection_init") if object_or_null(obj.get("payload")) => ClientMsg::Init,
        Some("subscribe") => {
            let (Some(id), Some(Value::Object(payload))) = (non_empty_id(&obj), obj.get("payload"))
            else {
                return ClientMsg::Other;
            };
            let valid = matches!(payload.get("query"), Some(Value::String(_)))
                && matches!(
                    payload.get("operationName"),
                    None | Some(Value::Null | Value::String(_))
                )
                && object_or_null(payload.get("variables"))
                && object_or_null(payload.get("extensions"));
            if valid {
                ClientMsg::Subscribe(id)
            } else {
                ClientMsg::Other
            }
        }
        Some("complete") => non_empty_id(&obj).map_or(ClientMsg::Other, ClientMsg::Complete),
        _ => ClientMsg::Other,
    }
}

/// A frame the server wrote.
pub(crate) fn classify_server(message: &Message) -> ServerFrame {
    match message {
        Message::Close(frame) => {
            return ServerFrame::Close(frame.as_ref().map_or(1005, |f| f.code));
        }
        Message::Ping(_) | Message::Pong(_) => return ServerFrame::Control,
        Message::Binary(_) => return ServerFrame::Unknown,
        Message::Text(_) => {}
    }
    let Some(obj) = object(message) else {
        return ServerFrame::Unknown;
    };
    let id = || match obj.get("id") {
        Some(Value::String(id)) => Some(id.clone()),
        _ => None,
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("connection_ack") => ServerFrame::Ack,
        Some("ping" | "pong") => ServerFrame::Control,
        Some("next") => id().map_or(ServerFrame::Unknown, ServerFrame::Next),
        Some("complete") => id().map_or(ServerFrame::Unknown, ServerFrame::Complete),
        Some("error") => id().map_or(ServerFrame::Unknown, ServerFrame::Error),
        _ => ServerFrame::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AWAIT: Conn = Conn::AwaitingInit;
    const INIT: Conn = Conn::Initialising;
    const READY: Conn = Conn::Ready;
    const fn expecting(code: u16, init_read: bool, acked: bool) -> Conn {
        Conn::Expecting {
            code,
            init_read,
            acked,
        }
    }

    /// WsClient.tla's `Read`, connection part, row by row (`Complete` and
    /// `Other` never change the connection).
    #[test]
    fn conn_read_agrees_with_the_model_on_every_pair() {
        let sub = ClientMsg::Subscribe("a".into());
        let states = [
            AWAIT,
            INIT,
            READY,
            expecting(4409, true, true),
            Conn::Closed,
            Conn::PeerClosed,
        ];
        let rows: [(Conn, &ClientMsg, bool, Conn); 18] = [
            (AWAIT, &ClientMsg::Init, false, INIT),
            (AWAIT, &sub, false, expecting(4401, false, false)),
            (AWAIT, &ClientMsg::CloseFrame, false, Conn::PeerClosed),
            (INIT, &ClientMsg::Init, false, expecting(4429, true, false)),
            (INIT, &sub, false, INIT),
            (INIT, &ClientMsg::CloseFrame, false, Conn::PeerClosed),
            (READY, &ClientMsg::Init, false, expecting(4429, true, true)),
            (READY, &sub, false, READY),
            (READY, &sub, true, expecting(4409, true, true)),
            (READY, &ClientMsg::CloseFrame, false, Conn::PeerClosed),
            (
                expecting(4409, true, true),
                &ClientMsg::Init,
                false,
                expecting(4409, true, true),
            ),
            (
                expecting(4409, true, true),
                &sub,
                true,
                expecting(4409, true, true),
            ),
            (
                expecting(4409, true, true),
                &ClientMsg::CloseFrame,
                false,
                Conn::PeerClosed,
            ),
            (Conn::Closed, &ClientMsg::Init, false, Conn::Closed),
            (Conn::Closed, &sub, false, Conn::Closed),
            (Conn::Closed, &ClientMsg::CloseFrame, false, Conn::Closed),
            (Conn::PeerClosed, &ClientMsg::Init, false, Conn::PeerClosed),
            (
                Conn::PeerClosed,
                &ClientMsg::CloseFrame,
                false,
                Conn::PeerClosed,
            ),
        ];
        for (conn, msg, streaming, expected) in rows {
            assert_eq!(
                conn_read(conn, msg, streaming),
                expected,
                "{conn:?} x {msg:?}"
            );
        }
        for conn in states {
            for msg in [ClientMsg::Complete("a".into()), ClientMsg::Other] {
                assert_eq!(conn_read(conn, &msg, false), conn, "{conn:?} x {msg:?}");
            }
        }
    }

    /// WsClient.tla's `Write`, connection part, row by row.
    #[test]
    fn conn_write_agrees_with_the_model_on_every_pair() {
        let ok = |c: Conn| Ok::<Conn, ()>(c);
        let rows: Vec<(Conn, Write, Result<Conn, ()>)> = vec![
            (AWAIT, Write::Ack, Err(())),
            (AWAIT, Write::Control, ok(AWAIT)),
            (AWAIT, Write::OpFrame, Err(())),
            (AWAIT, Write::Error, Err(())),
            (AWAIT, Write::Close(4408), ok(Conn::Closed)),
            (AWAIT, Write::Unknown, Err(())),
            (INIT, Write::Ack, ok(READY)),
            (INIT, Write::Control, ok(INIT)),
            (INIT, Write::OpFrame, Err(())),
            (INIT, Write::Error, Err(())),
            (INIT, Write::Close(4403), ok(Conn::Closed)),
            (READY, Write::Ack, Err(())),
            (READY, Write::Control, ok(READY)),
            (READY, Write::OpFrame, ok(READY)),
            (READY, Write::Error, ok(READY)),
            (READY, Write::Close(1001), ok(Conn::Closed)),
            (
                expecting(4429, true, false),
                Write::Ack,
                ok(expecting(4429, true, true)),
            ),
            (expecting(4429, true, true), Write::Ack, Err(())),
            (expecting(4401, false, false), Write::Ack, Err(())),
            (
                expecting(4409, true, true),
                Write::Control,
                ok(expecting(4409, true, true)),
            ),
            (expecting(4409, true, true), Write::OpFrame, Err(())),
            (
                expecting(4409, true, true),
                Write::Error,
                ok(expecting(4409, true, true)),
            ),
            (expecting(4401, false, false), Write::Error, Err(())),
            (
                expecting(4409, true, true),
                Write::Close(4409),
                ok(Conn::Closed),
            ),
            (
                expecting(4409, true, true),
                Write::Close(1009),
                ok(Conn::Closed),
            ),
            (expecting(4409, true, true), Write::Close(4400), Err(())),
            (expecting(4401, false, false), Write::Close(4403), Err(())),
            (Conn::Closed, Write::Control, Err(())),
            (Conn::Closed, Write::Close(1000), Err(())),
            (Conn::PeerClosed, Write::Control, Err(())),
            (Conn::PeerClosed, Write::OpFrame, Err(())),
        ];
        for (conn, write, expected) in rows {
            assert_eq!(
                conn_write(conn, write).map_err(|_| ()),
                expected,
                "{conn:?} x {write:?}"
            );
        }
    }

    /// `WsClient.tla`'s per-id `subs` / `framed` / `owed` moves, row by
    /// row: every (`Op`, owed, `OpEvent`) triple.
    #[test]
    #[allow(clippy::too_many_lines, clippy::type_complexity)] // the table
    fn op_event_agrees_with_the_model_on_every_pair() {
        use Op::{Idle, Requested, Requested2, Streaming, Streaming2};
        let e = |closing| OpEvent::Error { closing };
        let bad = Err(());
        let rows: Vec<(Op, Owed, OpEvent, Result<(Op, Owed), ()>)> = vec![
            (Idle, 0, OpEvent::Subscribe, Ok((Requested, 0))),
            (Idle, 0, OpEvent::Cancel, Ok((Idle, 0))),
            (Idle, 0, OpEvent::Next, bad),
            (Idle, 0, OpEvent::Complete, bad),
            (Idle, 0, e(false), bad),
            (Idle, 0, e(true), bad),
            (Idle, 1, OpEvent::Subscribe, Ok((Requested, 1))),
            (Idle, 1, OpEvent::Cancel, Ok((Idle, 1))),
            (Idle, 1, OpEvent::Next, bad),
            (Idle, 1, OpEvent::Complete, bad),
            (Idle, 1, e(false), Ok((Idle, 0))),
            (Idle, 1, e(true), Ok((Idle, 0))),
            (Idle, 2, OpEvent::Subscribe, Ok((Requested, 2))),
            (Idle, 2, OpEvent::Cancel, Ok((Idle, 2))),
            (Idle, 2, OpEvent::Next, bad),
            (Idle, 2, OpEvent::Complete, bad),
            (Idle, 2, e(false), Ok((Idle, 1))),
            (Idle, 2, e(true), Ok((Idle, 1))),
            (Requested, 0, OpEvent::Subscribe, Ok((Requested2, 0))),
            (Requested, 0, OpEvent::Cancel, Ok((Idle, 1))),
            (Requested, 0, OpEvent::Next, Ok((Streaming, 0))),
            (Requested, 0, OpEvent::Complete, Ok((Idle, 0))),
            (Requested, 0, e(false), Ok((Idle, 0))),
            (Requested, 0, e(true), Ok((Idle, 0))),
            (Requested, 1, OpEvent::Subscribe, Ok((Requested2, 1))),
            (Requested, 1, OpEvent::Cancel, Ok((Idle, 2))),
            (Requested, 1, OpEvent::Next, Ok((Streaming, 0))),
            (Requested, 1, OpEvent::Complete, Ok((Idle, 0))),
            (Requested, 1, e(false), Ok((Requested, 0))),
            (Requested, 1, e(true), Ok((Requested, 0))),
            (Requested, 2, OpEvent::Subscribe, Ok((Requested2, 2))),
            (Requested, 2, OpEvent::Cancel, Ok((Idle, 2))),
            (Requested, 2, OpEvent::Next, Ok((Streaming, 0))),
            (Requested, 2, OpEvent::Complete, Ok((Idle, 0))),
            (Requested, 2, e(false), Ok((Requested, 1))),
            (Requested, 2, e(true), Ok((Requested, 1))),
            (Requested2, 0, OpEvent::Subscribe, Ok((Requested2, 0))),
            (Requested2, 0, OpEvent::Cancel, Ok((Idle, 2))),
            (Requested2, 0, OpEvent::Next, Ok((Streaming2, 0))),
            (Requested2, 0, OpEvent::Complete, Ok((Requested, 0))),
            (Requested2, 0, e(false), Ok((Requested, 0))),
            (Requested2, 0, e(true), Ok((Requested, 0))),
            (Requested2, 1, OpEvent::Subscribe, Ok((Requested2, 1))),
            (Requested2, 1, OpEvent::Cancel, Ok((Idle, 2))),
            (Requested2, 1, OpEvent::Next, Ok((Streaming2, 0))),
            (Requested2, 1, OpEvent::Complete, Ok((Requested, 0))),
            (Requested2, 1, e(false), Ok((Requested2, 0))),
            (Requested2, 1, e(true), Ok((Requested2, 0))),
            (Requested2, 2, OpEvent::Subscribe, Ok((Requested2, 2))),
            (Requested2, 2, OpEvent::Cancel, Ok((Idle, 2))),
            (Requested2, 2, OpEvent::Next, Ok((Streaming2, 0))),
            (Requested2, 2, OpEvent::Complete, Ok((Requested, 0))),
            (Requested2, 2, e(false), Ok((Requested2, 1))),
            (Requested2, 2, e(true), Ok((Requested2, 1))),
            (Streaming, 0, OpEvent::Subscribe, Ok((Streaming, 0))),
            (Streaming, 0, OpEvent::Cancel, Ok((Idle, 0))),
            (Streaming, 0, OpEvent::Next, Ok((Streaming, 0))),
            (Streaming, 0, OpEvent::Complete, Ok((Idle, 0))),
            (Streaming, 0, e(false), Ok((Idle, 0))),
            (Streaming, 0, e(true), bad),
            (Streaming, 1, OpEvent::Subscribe, Ok((Streaming, 1))),
            (Streaming, 1, OpEvent::Cancel, Ok((Idle, 1))),
            (Streaming, 1, OpEvent::Next, Ok((Streaming, 0))),
            (Streaming, 1, OpEvent::Complete, Ok((Idle, 0))),
            (Streaming, 1, e(false), Ok((Streaming, 0))),
            (Streaming, 1, e(true), Ok((Streaming, 0))),
            (Streaming, 2, OpEvent::Subscribe, Ok((Streaming, 2))),
            (Streaming, 2, OpEvent::Cancel, Ok((Idle, 2))),
            (Streaming, 2, OpEvent::Next, Ok((Streaming, 0))),
            (Streaming, 2, OpEvent::Complete, Ok((Idle, 0))),
            (Streaming, 2, e(false), Ok((Streaming, 1))),
            (Streaming, 2, e(true), Ok((Streaming, 1))),
            (Streaming2, 0, OpEvent::Subscribe, Ok((Streaming2, 0))),
            (Streaming2, 0, OpEvent::Cancel, Ok((Idle, 0))),
            (Streaming2, 0, OpEvent::Next, Ok((Streaming2, 0))),
            (Streaming2, 0, OpEvent::Complete, Ok((Streaming, 0))),
            (Streaming2, 0, e(false), Ok((Streaming, 0))),
            (Streaming2, 0, e(true), bad),
            (Streaming2, 1, OpEvent::Subscribe, Ok((Streaming2, 1))),
            (Streaming2, 1, OpEvent::Cancel, Ok((Idle, 1))),
            (Streaming2, 1, OpEvent::Next, Ok((Streaming2, 0))),
            (Streaming2, 1, OpEvent::Complete, Ok((Streaming, 0))),
            (Streaming2, 1, e(false), Ok((Streaming2, 0))),
            (Streaming2, 1, e(true), Ok((Streaming2, 0))),
            (Streaming2, 2, OpEvent::Subscribe, Ok((Streaming2, 2))),
            (Streaming2, 2, OpEvent::Cancel, Ok((Idle, 2))),
            (Streaming2, 2, OpEvent::Next, Ok((Streaming2, 0))),
            (Streaming2, 2, OpEvent::Complete, Ok((Streaming, 0))),
            (Streaming2, 2, e(false), Ok((Streaming2, 1))),
            (Streaming2, 2, e(true), Ok((Streaming2, 1))),
        ];
        assert_eq!(rows.len(), 5 * 3 * 6);
        for (op, owed, event, expected) in rows {
            assert_eq!(
                op_event(op, owed, event).map_err(|_| ()),
                expected,
                "{op:?} owing {owed} x {event:?}"
            );
        }
    }

    #[test]
    fn client_messages_are_decoded_as_the_server_does() {
        let t = |s: &str| classify_client(&Message::Text(s.into()));
        assert_eq!(t(r#"{"type":"connection_init"}"#), ClientMsg::Init);
        assert_eq!(
            t(r#"{"type":"connection_init","payload":null}"#),
            ClientMsg::Init
        );
        assert_eq!(
            t(r#"{"type":"connection_init","payload":1}"#),
            ClientMsg::Other
        );
        assert_eq!(
            t(r#"{"id":"1","type":"subscribe","payload":{"query":"{a}"}}"#),
            ClientMsg::Subscribe("1".into())
        );
        assert_eq!(
            t(r#"{"id":"","type":"subscribe","payload":{"query":"{a}"}}"#),
            ClientMsg::Other
        );
        assert_eq!(
            t(r#"{"id":"1","type":"subscribe","payload":{}}"#),
            ClientMsg::Other
        );
        assert_eq!(
            t(r#"{"id":"1","type":"subscribe","payload":{"query":"{a}","operationName":1}}"#),
            ClientMsg::Other
        );
        assert_eq!(
            t(r#"{"id":"1","type":"subscribe","payload":{"query":"{a}","variables":[]}}"#),
            ClientMsg::Other
        );
        assert_eq!(
            t(r#"{"id":"1","type":"complete"}"#),
            ClientMsg::Complete("1".into())
        );
        assert_eq!(t(r#"{"type":"ping"}"#), ClientMsg::Other);
        assert_eq!(t("not json"), ClientMsg::Other);
        assert_eq!(
            classify_client(&Message::Close(None)),
            ClientMsg::CloseFrame
        );
    }
}
