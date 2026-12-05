//! The `graphql-transport-ws` messages: decoding what a client sends and
//! encoding what the server sends, with `artemis-core`'s JSON (no serde).
//!
//! "PROTOCOL.md" is the protocol document of the `graphql-ws` library
//! (<https://github.com/enisdenjo/graphql-ws/blob/master/PROTOCOL.md>); the
//! validation rules follow that library's `validateMessage`
//! (`src/common.ts`).

use artemis_core::json::{self, TopLevel};
use artemis_core::{GraphQLError, OrderedMap, Value};
use artemis_server::Response;

use crate::params::Params;

/// A message a client may send (PROTOCOL.md "Message types": the ones
/// marked "Client -> Server" or bidirectional).
#[derive(Debug)]
pub(crate) enum ClientMessage {
    /// `connection_init`, with its optional payload object.
    ConnectionInit(Option<OrderedMap<String, Value>>),
    /// `ping`, with its optional payload (echoed in the `pong`).
    Ping(Option<OrderedMap<String, Value>>),
    /// `pong` (a reply or a unidirectional heartbeat; ignored).
    Pong,
    /// `subscribe`: a GraphQL request under a client-chosen id.
    Subscribe { id: String, params: Params },
    /// `complete`: the client stopped listening to `id`.
    Complete { id: String },
}

/// Why a client message is invalid (PROTOCOL.md "Invalid message": close
/// with `4400: <error-message>`); the text is that message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invalid(pub(crate) String);

fn invalid(message: impl Into<String>) -> Invalid {
    Invalid(message.into())
}

/// Decode one text (or binary, UTF-8) frame.
pub(crate) fn decode(frame: &[u8]) -> Result<ClientMessage, Invalid> {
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
            let id = operation_id(id)?;
            let params = subscribe_payload(payload)?;
            Ok(ClientMessage::Subscribe { id, params })
        }
        "complete" => Ok(ClientMessage::Complete {
            id: operation_id(id)?,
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

/// `payload: { query: string; operationName?: string | null;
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
                _ => {
                    return Err(invalid(
                        "Subscribe message payload 'query' property must be a string",
                    ));
                }
            },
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
    params.query = query
        .ok_or_else(|| invalid("Subscribe message payload 'query' property must be a string"))?;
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

fn with_payload(kind: &str, payload: Option<&OrderedMap<String, Value>>) -> String {
    let mut out = String::with_capacity(24);
    out.push_str(r#"{"type":""#);
    out.push_str(kind);
    out.push('"');
    if let Some(payload) = payload {
        out.push_str(r#","payload":"#);
        // A borrowed map cannot be written as a `Value` without a copy;
        // write its members one by one.
        out.push('{');
        for (i, (key, value)) in payload.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_str(&mut out, key);
            out.push(':');
            value.write_json(&mut out);
        }
        out.push('}');
    }
    out.push('}');
    out
}

/// `{"type":"connection_ack"[,"payload":{…}]}`.
pub(crate) fn connection_ack(payload: Option<&OrderedMap<String, Value>>) -> String {
    with_payload("connection_ack", payload)
}

/// `{"type":"ping"[,"payload":{…}]}`.
pub(crate) fn ping(payload: Option<&OrderedMap<String, Value>>) -> String {
    with_payload("ping", payload)
}

/// `{"type":"pong"[,"payload":{…}]}`.
pub(crate) fn pong(payload: Option<&OrderedMap<String, Value>>) -> String {
    with_payload("pong", payload)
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
/// the operation starts, so each `next` is one allocation (the frame) on
/// top of encoding the response into it.
#[derive(Debug, Clone)]
pub(crate) struct OperationFrames {
    /// `{"id":"<id>","type":"`.
    head: String,
}

impl OperationFrames {
    pub(crate) fn new(id: &str) -> Self {
        let mut head = String::with_capacity(id.len() + 18);
        head.push_str(r#"{"id":"#);
        write_str(&mut head, id);
        head.push_str(r#","type":""#);
        Self { head }
    }

    /// `{"id":…,"type":"next","payload":<response>}`.
    pub(crate) fn next(&self, response: &Response) -> String {
        let mut out = String::with_capacity(self.head.len() + 16 + response.json_size_hint());
        out.push_str(&self.head);
        out.push_str(r#"next","payload":"#);
        response.write_json(&mut out);
        out.push('}');
        out
    }

    /// `{"id":…,"type":"error","payload":[<GraphQLError>…]}` (PROTOCOL.md
    /// "Error": the payload is a list of GraphQL errors).
    pub(crate) fn error(&self, errors: &[GraphQLError]) -> String {
        let mut out = String::with_capacity(self.head.len() + 24 + errors.len() * 64);
        out.push_str(&self.head);
        out.push_str(r#"error","payload":["#);
        for (i, error) in errors.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            error.to_value().write_json(&mut out);
        }
        out.push_str("]}");
        out
    }

    /// `{"id":…,"type":"complete"}`.
    pub(crate) fn complete(&self) -> String {
        let mut out = String::with_capacity(self.head.len() + 10);
        out.push_str(&self.head);
        out.push_str(r#"complete"}"#);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(text: &str) -> String {
        match decode(text.as_bytes()) {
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
        assert_eq!(ping(None), r#"{"type":"ping"}"#);
        assert_eq!(
            pong(Some(&OrderedMap::new())),
            r#"{"type":"pong","payload":{}}"#
        );
        let frames = OperationFrames::new("op\"1");
        let mut data = OrderedMap::new();
        data.insert("n".to_owned(), Value::Int(3));
        let response = Response {
            data: Some(Value::Object(data)),
            errors: Vec::new(),
            extensions: OrderedMap::new(),
        };
        assert_eq!(
            frames.next(&response),
            r#"{"id":"op\"1","type":"next","payload":{"data":{"n":3}}}"#
        );
        assert_eq!(
            frames.error(&[GraphQLError::new("bad"), GraphQLError::new("worse")]),
            r#"{"id":"op\"1","type":"error","payload":[{"message":"bad"},{"message":"worse"}]}"#
        );
        assert_eq!(frames.complete(), r#"{"id":"op\"1","type":"complete"}"#);
        // Every encoded frame decodes as JSON.
        for text in [frames.next(&response), frames.complete()] {
            assert!(json::parse(&text).is_ok(), "{text}");
        }
    }
}
