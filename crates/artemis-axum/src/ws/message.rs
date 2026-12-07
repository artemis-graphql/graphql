//! The `graphql-transport-ws` messages: decoding what a client sends and
//! encoding what the server sends, with `artemis-core`'s JSON (no serde).
//!
//! "PROTOCOL.md" is the protocol document of the `graphql-ws` library
//! (<https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md>); the
//! validation rules follow that library's `validateMessage`
//! (`src/common.ts`).

use std::borrow::Cow;
use std::sync::Arc;

use artemis_core::json::{self, TopLevel};
use artemis_core::{GraphQLError, OrderedMap, Value};
use artemis_server::Response;
use axum::extract::ws::Utf8Bytes;
use bytes::BytesMut;

use crate::params::{Params, has_persisted_identifier};

/// A message a client may send (PROTOCOL.md "Message types": the ones
/// marked "Client -> Server" or bidirectional).
#[derive(Debug)]
pub(crate) enum ClientMessage<'a> {
    /// `connection_init`, with its optional payload object.
    ConnectionInit(Option<OrderedMap<String, Value>>),
    /// `ping`, with its optional payload (echoed in the `pong`).
    Ping(Option<OrderedMap<String, Value>>),
    /// `pong` (a reply or a unidirectional heartbeat; ignored).
    Pong,
    /// `subscribe`: a GraphQL request under a client-chosen id.
    Subscribe { id: Arc<str>, params: Params },
    /// `complete`: the client stopped listening to `id`.
    Complete { id: Cow<'a, str> },
}

/// Why a client message is invalid (PROTOCOL.md "Invalid message": close
/// with `4400: <error-message>`); the text is that message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invalid(pub(crate) String);

fn invalid(message: impl Into<String>) -> Invalid {
    Invalid(message.into())
}

/// Decode one text (or binary, UTF-8) frame.
pub(crate) fn decode(frame: &[u8]) -> Result<ClientMessage<'_>, Invalid> {
    if let Some(fast) = decode_fast(frame) {
        return fast;
    }
    decode_general(frame)
}

/// Fast paths for compact, unescaped client frames: avoids allocating a
/// `String` for `"type"`, borrows `id` on `complete`, and decodes
/// `subscribe`'s `payload` directly with [`json::parse_object_members`]
/// without building an intermediate `Value::Object`.
///
/// Returns `None` for any frame that does not match a canonical compact shape
/// (or fails JSON syntax inside `payload`), falling back to [`decode_general`]
/// so every error message and edge case is identical.
fn decode_fast(frame: &[u8]) -> Option<Result<ClientMessage<'_>, Invalid>> {
    match frame {
        br#"{"type":"ping"}"# => return Some(Ok(ClientMessage::Ping(None))),
        br#"{"type":"pong"}"# => return Some(Ok(ClientMessage::Pong)),
        br#"{"type":"connection_init"}"# => return Some(Ok(ClientMessage::ConnectionInit(None))),
        _ => {}
    }

    // Compact `complete`: `{"id":"<plain>","type":"complete"}` or
    // `{"type":"complete","id":"<plain>"}`.
    if let Some(rest) = frame.strip_prefix(br#"{"id":""#)
        && let Some(id_bytes) = rest.strip_suffix(br#"","type":"complete"}"#)
        && let Some(id) = plain_non_empty_str(id_bytes)
    {
        return Some(Ok(ClientMessage::Complete {
            id: Cow::Borrowed(id),
        }));
    }
    if let Some(rest) = frame.strip_prefix(br#"{"type":"complete","id":""#)
        && let Some(id_bytes) = rest.strip_suffix(br#""}"#)
        && let Some(id) = plain_non_empty_str(id_bytes)
    {
        return Some(Ok(ClientMessage::Complete {
            id: Cow::Borrowed(id),
        }));
    }

    // Compact `subscribe`: `{"id":"<plain>","type":"subscribe","payload":{...}}`
    // or `{"type":"subscribe","id":"<plain>","payload":{...}}`.
    if !frame.ends_with(b"}") {
        return None;
    }
    let (id, payload_slice) = if let Some(rest) = frame.strip_prefix(br#"{"id":""#) {
        let quote = rest.iter().position(|&b| b == b'"')?;
        let id = plain_non_empty_str(&rest[..quote])?;
        let after = rest[quote..].strip_prefix(br#"","type":"subscribe","payload":"#)?;
        (id, &after[..after.len() - 1])
    } else {
        let rest = frame.strip_prefix(br#"{"type":"subscribe","id":""#)?;
        let quote = rest.iter().position(|&b| b == b'"')?;
        let id = plain_non_empty_str(&rest[..quote])?;
        let after = rest[quote..].strip_prefix(br#"","payload":"#)?;
        (id, &after[..after.len() - 1])
    };
    if !payload_slice.starts_with(b"{") {
        return None;
    }
    let params = decode_subscribe_payload_members(payload_slice)?;
    Some(params.map(|params| ClientMessage::Subscribe {
        id: Arc::from(id),
        params,
    }))
}

/// `Some(s)` when `bytes` is non-empty valid UTF-8 with no JSON string
/// characters that require escaping (`"`, `\`, or control chars `< 0x20`).
fn plain_non_empty_str(bytes: &[u8]) -> Option<&str> {
    if bytes.is_empty() || bytes.iter().any(|&b| b == b'"' || b == b'\\' || b < 0x20) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// Decode a `subscribe` payload JSON object directly via
/// [`json::parse_object_members`], keeping the same member-order validation
/// semantics as [`subscribe_payload`] (repeated keys keep first position and
/// last value). Returns `None` on JSON syntax errors (including extra
/// top-level members after `payload`) so the caller falls back to
/// [`decode_general`].
fn decode_subscribe_payload_members(payload: &[u8]) -> Option<Result<Params, Invalid>> {
    const KEYS: [&str; 5] = [
        "query",
        "operationName",
        "variables",
        "extensions",
        "documentId",
    ];
    let mut slots: [Option<Value>; 5] = Default::default();
    let mut order = [0usize; 5];
    let mut seen = 0usize;
    let top = json::parse_object_members(payload, |key, value| {
        let Some(i) = KEYS.iter().position(|k| *k == key) else {
            return;
        };
        if slots[i].is_none() {
            order[seen] = i;
            seen += 1;
        }
        slots[i] = Some(value);
    })
    .ok()?;
    if top != TopLevel::Object {
        return None;
    }
    let mut params = Params::default();
    let mut query = None;
    for &i in &order[..seen] {
        let value = slots[i].take().unwrap_or(Value::Null);
        match i {
            0 => match value {
                Value::String(q) => query = Some(q),
                Value::Null => query = None,
                _ => {
                    return Some(Err(invalid(
                        "Subscribe message payload 'query' property must be a string",
                    )));
                }
            },
            1 => {
                params.operation_name = match value {
                    Value::String(name) => Some(name),
                    Value::Null => None,
                    _ => {
                        return Some(Err(invalid(
                            "Subscribe message payload 'operationName' property must be a string or null",
                        )));
                    }
                };
            }
            2 => match record_or_null(value, "variables") {
                Ok(v) => params.variables = v,
                Err(e) => return Some(Err(e)),
            },
            3 => match record_or_null(value, "extensions") {
                Ok(v) => params.extensions = v,
                Err(e) => return Some(Err(e)),
            },
            _ => {
                params.document_id = match value {
                    Value::String(id) => (!id.is_empty()).then_some(id),
                    Value::Null => None,
                    _ => {
                        return Some(Err(invalid(
                            "Subscribe message payload 'documentId' property must be a string or null",
                        )));
                    }
                };
            }
        }
    }
    if let Some(q) = query {
        params.query = q;
    } else if !has_persisted_identifier(params.document_id.as_deref(), &params.extensions) {
        return Some(Err(invalid(
            "Subscribe message payload 'query' property must be a string",
        )));
    }
    Some(Ok(params))
}

fn decode_general(frame: &[u8]) -> Result<ClientMessage<'_>, Invalid> {
    let mut kind = None;
    let mut id = None;
    let mut payload = None;
    let top = json::parse_object_members(frame, |key, value| match key {
        "type" => kind = Some(value),
        "id" => id = Some(value),
        "payload" => payload = Some(value),
        _ => {}
    })
    .map_err(|e| invalid(format!("Message is not valid JSON: {e}")))?;
    if top != TopLevel::Object {
        return Err(invalid("Message must be a JSON object"));
    }
    let Some(Value::String(kind)) = kind else {
        return Err(invalid("Message is missing the 'type' property"));
    };
    match kind.as_str() {
        "connection_init" => Ok(ClientMessage::ConnectionInit(optional_object(payload)?)),
        "ping" => Ok(ClientMessage::Ping(optional_object(payload)?)),
        "pong" => optional_object(payload).map(|_| ClientMessage::Pong),
        "subscribe" => {
            let id = Arc::from(operation_id(id)?);
            let params = subscribe_payload(payload)?;
            Ok(ClientMessage::Subscribe { id, params })
        }
        "complete" => Ok(ClientMessage::Complete {
            id: Cow::Owned(operation_id(id)?),
        }),
        "connection_ack" | "next" | "error" => Err(invalid(format!(
            "Unexpected message of type '{kind}' from a client"
        ))),
        _ => Err(invalid("Invalid message 'type' property")),
    }
}

/// `payload?: Record<string, unknown> | null`.
fn optional_object(payload: Option<Value>) -> Result<Option<OrderedMap<String, Value>>, Invalid> {
    match payload {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(invalid(
            "Message 'payload' property must be an object or null",
        )),
    }
}

/// `id: string`, non-empty.
fn operation_id(id: Option<Value>) -> Result<String, Invalid> {
    match id {
        Some(Value::String(id)) if !id.is_empty() => Ok(id),
        Some(Value::String(_)) => Err(invalid("Message 'id' property must not be empty")),
        _ => Err(invalid("Message 'id' property must be a string")),
    }
}

/// `payload: { query?: string; documentId?: string | null; operationName?: string | null;
/// variables?: Record | null; extensions?: Record | null }`.
fn subscribe_payload(payload: Option<Value>) -> Result<Params, Invalid> {
    let Some(Value::Object(payload)) = payload else {
        return Err(invalid(
            "Subscribe message 'payload' property must be an object",
        ));
    };
    let mut params = Params::default();
    let mut query = None;
    for (key, value) in payload {
        match key.as_str() {
            "query" => match value {
                Value::String(q) => query = Some(q),
                Value::Null => query = None,
                _ => {
                    return Err(invalid(
                        "Subscribe message payload 'query' property must be a string",
                    ));
                }
            },
            "documentId" => {
                params.document_id = match value {
                    Value::String(id) => (!id.is_empty()).then_some(id),
                    Value::Null => None,
                    _ => {
                        return Err(invalid(
                            "Subscribe message payload 'documentId' property must be a string or null",
                        ));
                    }
                };
            }
            "operationName" => {
                params.operation_name = match value {
                    Value::String(name) => Some(name),
                    Value::Null => None,
                    _ => {
                        return Err(invalid(
                            "Subscribe message payload 'operationName' property must be a string or null",
                        ));
                    }
                };
            }
            "variables" => params.variables = record_or_null(value, "variables")?,
            "extensions" => params.extensions = record_or_null(value, "extensions")?,
            _ => {}
        }
    }
    if let Some(q) = query {
        params.query = q;
    } else if !has_persisted_identifier(params.document_id.as_deref(), &params.extensions) {
        return Err(invalid(
            "Subscribe message payload 'query' property must be a string",
        ));
    }
    Ok(params)
}

fn record_or_null(value: Value, name: &str) -> Result<OrderedMap<String, Value>, Invalid> {
    match value {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(OrderedMap::new()),
        _ => Err(invalid(format!(
            "Subscribe message payload '{name}' property must be an object or null"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Encoding.

/// Minimum slab size reserved when growing a connection's reusable WS frame
/// buffer, amortizing allocation across pipelined small frames.
const FRAME_SLAB_MIN: usize = 4096;

const NEXT_SUFFIX: &str = r#"next","payload":"#;

fn with_payload(kind: &str, payload: &OrderedMap<String, Value>) -> Utf8Bytes {
    let mut out = String::with_capacity(32);
    out.push_str(r#"{"type":""#);
    out.push_str(kind);
    out.push_str(r#"","payload":{"#);
    for (i, (key, value)) in payload.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_str(&mut out, key);
        out.push(':');
        value.write_json(&mut out);
    }
    out.push_str("}}");
    Utf8Bytes::from(out)
}

/// `{"type":"connection_ack"[,"payload":{…}]}`.
pub(crate) fn connection_ack(payload: Option<&OrderedMap<String, Value>>) -> Utf8Bytes {
    match payload {
        None => Utf8Bytes::from_static(r#"{"type":"connection_ack"}"#),
        Some(payload) => with_payload("connection_ack", payload),
    }
}

/// A `ping` without payload: the keep-alive.
pub(crate) const PING: &str = r#"{"type":"ping"}"#;

/// Keep-alive `ping` as static [`Utf8Bytes`] (zero allocations).
pub(crate) const fn ping() -> Utf8Bytes {
    Utf8Bytes::from_static(PING)
}

/// `{"type":"pong"[,"payload":{…}]}`.
pub(crate) fn pong(payload: Option<&OrderedMap<String, Value>>) -> Utf8Bytes {
    match payload {
        None => Utf8Bytes::from_static(r#"{"type":"pong"}"#),
        Some(payload) => with_payload("pong", payload),
    }
}

/// Append `s` as a JSON string.
fn write_str(out: &mut String, s: &str) {
    // `Value::write_json` owns the escaping rules; strings without
    // characters to escape (ids are usually short and plain) are copied.
    let needs_escape = s.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20);
    if needs_escape {
        Value::String(s.to_owned()).write_json(out);
    } else {
        out.push('"');
        out.push_str(s);
        out.push('"');
    }
}

/// The frames of one operation, sharing the encoded id: built once when
/// the operation starts, and written into a connection-owned reusable
/// `BytesMut` slab so streamed frames allocate zero buffers.
#[derive(Debug, Clone)]
pub(crate) struct OperationFrames {
    /// `{"id":"<escaped_id>","type":"next","payload":`.
    /// The common prefix `{"id":"<escaped_id>","type":"` is the slice up to
    /// `next_head.len() - NEXT_SUFFIX.len()`.
    next_head: Box<str>,
}

impl OperationFrames {
    pub(crate) fn new(id: &str) -> Self {
        let mut head = String::with_capacity(id.len() + 18 + NEXT_SUFFIX.len());
        head.push_str(r#"{"id":"#);
        write_str(&mut head, id);
        head.push_str(r#","type":""#);
        head.push_str(NEXT_SUFFIX);
        Self {
            next_head: head.into_boxed_str(),
        }
    }

    fn type_head(&self) -> &[u8] {
        &self.next_head.as_bytes()[..self.next_head.len() - NEXT_SUFFIX.len()]
    }

    /// `{"id":…,"type":"next","payload":<response>}` written into `buf`.
    /// `frame_hint` records the largest frame written so far so subsequent
    /// frames skip walking the response tree with `json_size_hint`.
    pub(crate) fn next_into(
        &self,
        response: &Response,
        buf: &mut BytesMut,
        frame_hint: &mut u32,
    ) -> Utf8Bytes {
        let needed = if *frame_hint == 0 {
            self.next_head.len() + 1 + response.json_size_hint()
        } else {
            *frame_hint as usize
        };
        if buf.capacity() < needed {
            buf.reserve(needed.max(FRAME_SLAB_MIN));
        }
        buf.extend_from_slice(self.next_head.as_bytes());
        response.write_json_bytes(|chunk| buf.extend_from_slice(chunk));
        buf.extend_from_slice(b"}");
        let bytes = buf.split().freeze();
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        *frame_hint = (*frame_hint).max(len);
        Utf8Bytes::try_from(bytes).expect("JSON frame is valid UTF-8")
    }

    /// `{"id":…,"type":"error","payload":[<GraphQLError>…]}` (PROTOCOL.md
    /// "Error": the payload is a list of GraphQL errors).
    pub(crate) fn error(&self, errors: &[GraphQLError]) -> Utf8Bytes {
        let head = self.type_head();
        let mut out = String::with_capacity(head.len() + 24 + errors.len() * 64);
        out.push_str(std::str::from_utf8(head).expect("valid UTF-8 prefix"));
        out.push_str(r#"error","payload":["#);
        for (i, error) in errors.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            error.to_value().write_json(&mut out);
        }
        out.push_str("]}");
        Utf8Bytes::from(out)
    }

    /// `{"id":…,"type":"complete"}` written into `buf`.
    pub(crate) fn complete_into(&self, buf: &mut BytesMut) -> Utf8Bytes {
        let head = self.type_head();
        let needed = head.len() + 10;
        if buf.capacity() < needed {
            buf.reserve(needed.max(FRAME_SLAB_MIN));
        }
        buf.extend_from_slice(head);
        buf.extend_from_slice(br#"complete"}"#);
        Utf8Bytes::try_from(buf.split().freeze()).expect("JSON frame is valid UTF-8")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format_decoded(res: Result<ClientMessage<'_>, Invalid>) -> String {
        match res {
            Ok(ClientMessage::ConnectionInit(p)) => format!("init {p:?}"),
            Ok(ClientMessage::Ping(p)) => format!("ping {p:?}"),
            Ok(ClientMessage::Pong) => "pong".to_owned(),
            Ok(ClientMessage::Subscribe { id, params }) => format!(
                "subscribe {id} {:?} {:?} {:?} {:?}",
                params.query, params.operation_name, params.variables, params.extensions
            ),
            Ok(ClientMessage::Complete { id }) => format!("complete {id}"),
            Err(Invalid(message)) => format!("invalid: {message}"),
        }
    }

    fn decoded(text: &str) -> String {
        let fast = format_decoded(decode(text.as_bytes()));
        let general = format_decoded(decode_general(text.as_bytes()));
        assert_eq!(fast, general, "fast path disagreed with general on: {text}");
        fast
    }

    #[test]
    fn decodes_every_client_message() {
        assert_eq!(decoded(r#"{"type":"connection_init"}"#), "init None");
        assert_eq!(
            decoded(r#"{"type":"connection_init","payload":null}"#),
            "init None"
        );
        assert!(decoded(r#"{"type":"connection_init","payload":{"token":"t"}}"#).contains("token"));
        assert_eq!(decoded(r#"{"type":"ping"}"#), "ping None");
        assert!(decoded(r#"{"type":"ping","payload":{"n":1}}"#).starts_with("ping Some"));
        assert_eq!(decoded(r#"{"type":"pong","payload":{}}"#), "pong");
        assert_eq!(
            decoded(r#"{"id":"1","type":"subscribe","payload":{"query":"{ a }"}}"#),
            r#"subscribe 1 "{ a }" None {} {}"#
        );
        assert_eq!(
            decoded(
                r#"{"type":"subscribe","id":"x","payload":{"query":"q","operationName":"A","variables":{"v":1},"extensions":null}}"#
            ),
            r#"subscribe x "q" Some("A") {"v": Int(1)} {}"#
        );
        assert_eq!(decoded(r#"{"id":"7","type":"complete"}"#), "complete 7");
        assert_eq!(decoded(r#"{"type":"complete","id":"7"}"#), "complete 7");
        // Fast-path edge cases: escaped id, trailing extra keys, repeated keys,
        // non-object payload, invalid JSON inside payload.
        for extra in [
            r#"{"id":"a\"b","type":"complete"}"#,
            r#"{"id":"1","type":"subscribe","payload":{"query":"{ a }"},"extra":1}"#,
            r#"{"id":"1","type":"subscribe","payload":{"query":"{ a }","query":"{ b }"}}"#,
            r#"{"id":"1","type":"subscribe","payload":{"query":1,"variables":2}}"#,
            r#"{"id":"1","type":"subscribe","payload":{"variables":2,"query":1}}"#,
            r#"{"type":"subscribe","id":"1","payload":{"query":"{ a }","operationName":"Q","variables":{"k":1},"extensions":{"e":true}}}"#,
            r#"{"id":"1","type":"subscribe","payload":null}"#,
            r#"{"id":"1","type":"subscribe","payload":{invalid}}"#,
            r#"{"id":"","type":"complete"}"#,
            r#"{"type":"complete","id":""}"#,
            r#"{"id":"a\nb","type":"complete"}"#,
        ] {
            let _ = decoded(extra);
        }
        assert_eq!(
            format_decoded(decode(b"{\"id\":\"\xff\",\"type\":\"complete\"}")),
            format_decoded(decode_general(b"{\"id\":\"\xff\",\"type\":\"complete\"}"))
        );
    }

    #[test]
    fn rejects_invalid_messages() {
        for text in [
            "",
            "not json",
            "[]",
            "1",
            r#"{"type":1}"#,
            "{}",
            r#"{"type":"unknown"}"#,
            r#"{"type":"connection_ack"}"#,
            r#"{"type":"next","id":"1","payload":{}}"#,
            r#"{"type":"error","id":"1","payload":[]}"#,
            r#"{"type":"connection_init","payload":[]}"#,
            r#"{"type":"ping","payload":"x"}"#,
            r#"{"type":"subscribe","payload":{"query":"q"}}"#,
            r#"{"type":"subscribe","id":"","payload":{"query":"q"}}"#,
            r#"{"type":"subscribe","id":1,"payload":{"query":"q"}}"#,
            r#"{"type":"subscribe","id":"1"}"#,
            r#"{"type":"subscribe","id":"1","payload":{}}"#,
            r#"{"type":"subscribe","id":"1","payload":{"query":null}}"#,
            r#"{"type":"subscribe","id":"1","payload":{"query":"q","variables":[]}}"#,
            r#"{"type":"subscribe","id":"1","payload":{"query":"q","operationName":1}}"#,
            r#"{"type":"subscribe","id":"1","payload":{"query":"q","extensions":"e"}}"#,
            r#"{"type":"complete"}"#,
            r#"{"type":"complete","id":""}"#,
        ] {
            assert!(
                decoded(text).starts_with("invalid: "),
                "{text}: {}",
                decoded(text)
            );
        }
        assert!(decode(b"\xff").is_err());
    }

    #[test]
    fn encodes_server_messages() {
        assert_eq!(connection_ack(None), r#"{"type":"connection_ack"}"#);
        let mut payload = OrderedMap::new();
        payload.insert("a\"b".to_owned(), Value::Int(1));
        assert_eq!(
            connection_ack(Some(&payload)),
            r#"{"type":"connection_ack","payload":{"a\"b":1}}"#
        );
        assert_eq!(PING, ping().as_str());
        assert_eq!(
            pong(Some(&OrderedMap::new())),
            r#"{"type":"pong","payload":{}}"#
        );
        let frames = OperationFrames::new("op\"1");
        let mut data = OrderedMap::new();
        data.insert("n".to_owned(), Value::Int(3));
        let response = Response::new(Some(Value::Object(data)), Vec::new());
        let mut buf = BytesMut::new();
        let mut hint = 0;
        assert_eq!(
            frames.next_into(&response, &mut buf, &mut hint),
            r#"{"id":"op\"1","type":"next","payload":{"data":{"n":3}}}"#
        );
        assert_eq!(
            frames.error(&[GraphQLError::new("bad"), GraphQLError::new("worse")]),
            r#"{"id":"op\"1","type":"error","payload":[{"message":"bad"},{"message":"worse"}]}"#
        );
        assert_eq!(
            frames.complete_into(&mut buf),
            r#"{"id":"op\"1","type":"complete"}"#
        );
        // Every encoded frame decodes as JSON.
        for text in [
            frames.next_into(&response, &mut buf, &mut hint),
            frames.complete_into(&mut buf),
        ] {
            assert!(json::parse(&text).is_ok(), "{text}");
        }
    }
}
