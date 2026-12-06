//! PR #47 replaced the checker's JSON decoding (`artemis_core::json`, then
//! a lookup in the decoded object) with a hand-written scanner
//! ([`JsonScanner`]), and its transcript with a lazily formatted one. This
//! suite checks both against the general implementation and against PR
//! #46's checker ([`reference`], a test-only copy):
//!
//! - the scanner accepts exactly the objects `artemis_core::json::parse`
//!   accepts (a hand-written corpus, then a seeded random generator of
//!   valid documents and byte-level mutations of them);
//! - `classify_client` / `classify_server` decide exactly as PR #46's did,
//!   for every message type with missing, extra, repeated and wrong-typed
//!   fields, as text and as binary;
//! - the checker, fed random read/write sequences and PR #46's planted
//!   server bugs, reports the same violations with the same transcript.

use std::borrow::Cow;

use artemis_core::Value;
use axum::extract::ws::{CloseFrame, Message};

use super::*;
use crate::test_support::{Rng, gen_string, gen_value, gen_ws, mutate, settings, shrink};

/// PR #46's classification and checker (`origin/stack/36-test-implicit-states`,
/// `src/ws/check.rs`), copied verbatim but for owned ids.
mod reference {
    use std::collections::HashMap;

    use artemis_core::{OrderedMap, Value};
    use axum::extract::ws::Message;

    use super::super::{
        ClientMsg, Conn, Op, OpEvent, ServerFrame, Write, conn_read, conn_write, op_event,
    };

    fn object(message: &Message) -> Option<OrderedMap<String, Value>> {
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

    fn non_empty_id(obj: &OrderedMap<String, Value>) -> Option<String> {
        match obj.get("id") {
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            _ => None,
        }
    }

    fn object_or_null(v: Option<&Value>) -> bool {
        matches!(v, None | Some(Value::Null | Value::Object(_)))
    }

    pub(super) fn classify_client(message: &Message) -> ClientMsg<'static> {
        if matches!(message, Message::Close(_)) {
            return ClientMsg::CloseFrame;
        }
        let Some(obj) = object(message) else {
            return ClientMsg::Other;
        };
        match obj.get("type").and_then(Value::as_str) {
            Some("connection_init") if object_or_null(obj.get("payload")) => ClientMsg::Init,
            Some("subscribe") => {
                let (Some(id), Some(Value::Object(payload))) =
                    (non_empty_id(&obj), obj.get("payload"))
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
                    ClientMsg::Subscribe(id.into())
                } else {
                    ClientMsg::Other
                }
            }
            Some("complete") => {
                non_empty_id(&obj).map_or(ClientMsg::Other, |id| ClientMsg::Complete(id.into()))
            }
            _ => ClientMsg::Other,
        }
    }

    pub(super) fn classify_server(message: &Message) -> ServerFrame<'static> {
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
            Some("next") => id().map_or(ServerFrame::Unknown, |i| ServerFrame::Next(i.into())),
            Some("complete") => {
                id().map_or(ServerFrame::Unknown, |i| ServerFrame::Complete(i.into()))
            }
            Some("error") => id().map_or(ServerFrame::Unknown, |i| ServerFrame::Error(i.into())),
            _ => ServerFrame::Unknown,
        }
    }

    pub(super) struct Checker {
        conn: Conn,
        ops: HashMap<String, (Op, u8)>,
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

        pub(super) fn transcript(&self) -> String {
            self.transcript.iter().fold(String::new(), |mut out, l| {
                out.push_str("  ");
                out.push_str(l);
                out.push('\n');
                out
            })
        }

        pub(super) fn read(&mut self, message: &Message) {
            let msg = classify_client(message);
            self.log(format!("server read   {}", show(message)));
            let streaming = match &msg {
                ClientMsg::Subscribe(id) => matches!(
                    self.ops.get(id.as_ref()),
                    Some((Op::Streaming | Op::Streaming2, _))
                ),
                _ => false,
            };
            let before = self.conn;
            self.conn = conn_read(before, &msg, streaming);
            let registers =
                matches!(before, Conn::Initialising | Conn::Ready) && self.conn == before;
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

        pub(super) fn write(&mut self, message: &Message) -> Result<(), String> {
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

        pub(super) fn answers_peer_close(&self) -> bool {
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
}

// ---------------------------------------------------------------------------
// The comparisons.

/// The scanner's verdict on a whole document: an object, valid to the end.
fn scan_ok(text: &str) -> bool {
    let mut p = JsonScanner::new(text);
    p.skip_ws();
    p.object(|_, p| p.skip_value())
        .and_then(|()| p.finish())
        .is_ok()
}

/// The general decoder's verdict on the same.
fn core_ok(text: &str) -> bool {
    matches!(artemis_core::json::parse(text), Ok(Value::Object(_)))
}

fn text(s: &str) -> Message {
    Message::Text(s.into())
}

/// The first difference between the scanner (and the classification built
/// on it) and the references, for `doc` as a text message and as bytes.
fn difference(doc: &str) -> Option<String> {
    let (scanned, decoded) = (scan_ok(doc), core_ok(doc));
    if scanned != decoded {
        return Some(format!(
            "scanner accepts: {scanned}, artemis_core::json accepts: {decoded}"
        ));
    }
    let m = text(doc);
    let (new, old) = (classify_client(&m), reference::classify_client(&m));
    if new != old {
        return Some(format!("classify_client: {new:?}, PR #46: {old:?}"));
    }
    let (new, old) = (classify_server(&m), reference::classify_server(&m));
    if new != old {
        return Some(format!("classify_server: {new:?}, PR #46: {old:?}"));
    }
    let b = Message::Binary(doc.as_bytes().to_vec().into());
    let (new, old) = (classify_client(&b), reference::classify_client(&b));
    if new != old {
        return Some(format!(
            "classify_client (binary): {new:?}, PR #46: {old:?}"
        ));
    }
    None
}

#[track_caller]
fn assert_same(doc: &str) {
    if let Some(d) = difference(doc) {
        let chars: Vec<char> = doc.chars().collect();
        let small: String = shrink(&chars, |c| {
            difference(&c.iter().collect::<String>()).is_some()
        })
        .into_iter()
        .collect();
        panic!(
            "{d}\n  input: {doc:?}\n  shrunk: {small:?} ({})",
            difference(&small).unwrap_or_default()
        );
    }
}

// ---------------------------------------------------------------------------
// Hand-written corpus.

/// Values in every place a value can be: as `payload`, inside a list, as
/// a subscribe payload member, as the id and type, and on their own.
fn in_every_position(value: &str) -> Vec<String> {
    vec![
        value.to_owned(),
        format!(r#"{{"type":"next","id":"1","payload":{value}}}"#),
        format!(r#"{{"type":"next","id":"1","payload":{{"data":[{value}]}}}}"#),
        format!(r#"{{"payload":[{value},{value}],"type":"error","id":"1"}}"#),
        format!(r#"{{"type":"connection_init","payload":{value}}}"#),
        format!(r#"{{"id":"1","type":"subscribe","payload":{{"query":{value}}}}}"#),
        format!(
            r#"{{"id":"1","type":"subscribe","payload":{{"query":"{{a}}","operationName":{value}}}}}"#
        ),
        format!(
            r#"{{"id":"1","type":"subscribe","payload":{{"query":"{{a}}","variables":{value}}}}}"#
        ),
        format!(
            r#"{{"id":"1","type":"subscribe","payload":{{"query":"{{a}}","extensions":{value}}}}}"#
        ),
        format!(r#"{{"id":{value},"type":"complete"}}"#),
        format!(r#"{{"id":"1","type":{value}}}"#),
        format!(r#"{{"type":"next","id":"1","payload":{{"k":{value}}},"extra":{value}}}"#),
    ]
}

/// Strings: every escape, surrogates paired and alone, control characters.
const STRINGS: &[&str] = &[
    r#""""#,
    r#""a""#,
    r#""é😀""#,
    r#""\"\\\/\b\f\n\r\t""#,
    r#""\u0000\u001f\u0020\u007F""#,
    r#""\u00e9\u00E9""#,
    r#""\ud83d\ude00""#,
    r#""\uD83D\uDE00""#,
    r#""\ud83d""#,
    r#""\ude00""#,
    r#""\ude00\ud83d""#,
    r#""\ud83d\u0041""#,
    r#""\ud83dx""#,
    r#""\ud83d\""#,
    r#""\ud83d\u""#,
    r#""\ud83d\ud83d""#,
    r#""\u12""#,
    r#""\u12g4""#,
    r#""\x41""#,
    r#""\a""#,
    r#""\'""#,
    r#""\"#,
    r#"""#,
    "\"a\u{1}b\"",
    "\"a\tb\"",
    "\"a\nb\"",
    "\"a\u{7f}b\"",
    "\"\u{feff}\"",
    r#""next""#,
    r#""\u006eext""#,
    r#""ne\u0078t""#,
    r#""connection_ack""#,
    r#""subscribe""#,
    r#""1""#,
];

/// Numbers: signs, leading zeros, fractions, exponents, range.
const NUMBERS: &[&str] = &[
    "0",
    "-0",
    "1",
    "-1",
    "01",
    "-01",
    "00",
    "1.",
    ".1",
    "-.1",
    "+1",
    "-",
    "1.0",
    "1.5e3",
    "1E3",
    "1e+3",
    "1e-3",
    "1e",
    "1e+",
    "1e-",
    "1.e3",
    "-0.0e-0",
    "0e0",
    "1e308",
    "1e309",
    "-1e309",
    "1e-400",
    "1e999999999999",
    "1e-999999999999",
    "123456789012345678",
    "1234567890123456789",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "-9223372036854775809",
    "18446744073709551616",
    "123456789012345678901234567890",
    "0x10",
    "1_000",
    "Infinity",
    "-Infinity",
    "NaN",
    "1 2",
];

const LITERALS: &[&str] = &[
    "true", "false", "null", "tru", "nul", "fals", "True", "NULL", "truex", "nullnull",
];

const CONTAINERS: &[&str] = &[
    "{}",
    "[]",
    "{ }",
    "[ ]",
    "[1,]",
    "[,1]",
    "[1,,2]",
    "[1 2]",
    "{\"a\":1,}",
    "{,\"a\":1}",
    "{\"a\" 1}",
    "{\"a\":}",
    "{a:1}",
    "{'a':1}",
    "{\"a\":1 \"b\":2}",
    "{\"a\":1}}",
    "[[]]]",
    "{\"a\":[{\"b\":{}}]}",
    "[",
    "{",
    "]",
    "}",
    "{\"a\":1",
    "[1",
    "{\"a\":1,\"a\":2}",
    "{\"\":1}",
    "{\"\\u0000\":1}",
];

#[test]
fn the_corpus_is_classified_as_artemis_core_json_and_pr46_do() {
    for value in STRINGS
        .iter()
        .chain(NUMBERS)
        .chain(LITERALS)
        .chain(CONTAINERS)
    {
        for doc in in_every_position(value) {
            assert_same(&doc);
        }
    }
}

/// Every raw byte below 0x20 (and 0x20, 0x7f) inside a string, plain and
/// after an escape (the scanner's slow path), in every position: a raw
/// control character makes the message invalid JSON. The corpus above
/// had only a few of them; a scanner that let 0x1f through went unseen.
#[test]
fn raw_control_characters_in_strings_in_every_position() {
    for b in (0_u8..=0x20).chain([0x7f]) {
        let c = char::from(b);
        for value in [
            format!("\"{c}\""),
            format!("\"a{c}b\""),
            format!("\"\\n{c}\""),
            format!("\"\\u0041{c}\""),
        ] {
            for doc in in_every_position(&value) {
                assert_same(&doc);
            }
        }
    }
}

/// A number with more digits than an `f64` can hold is out of range for
/// `artemis_core::json` (it is neither an `i64` nor a finite double), so
/// a frame carrying one is not a `graphql-transport-ws` message (PR #46
/// flagged it). PR #47's scanner only range-checked numbers with a
/// fraction or an exponent.
#[test]
fn an_integer_too_large_for_a_double_is_out_of_range() {
    let huge = format!("1{}", "0".repeat(309));
    assert!(artemis_core::json::parse(&huge).is_err());
    let negative = format!("-{huge}");
    let fits = format!("1{}", "0".repeat(307));
    for value in [&huge, &negative, &fits] {
        for doc in in_every_position(value) {
            assert_same(&doc);
        }
    }
    let frame = format!(r#"{{"type":"next","id":"1","payload":{{"data":{{"n":{huge}}}}}}}"#);
    assert_eq!(classify_server(&text(&frame)), ServerFrame::Unknown);
}

#[test]
fn whitespace_bom_empty_input_and_trailing_data() {
    let base = r#"{"type":"next","id":"1","payload":{"data":{"a":[1,2]}}}"#;
    let mut docs = vec![
        String::new(),
        " ".to_owned(),
        "\n".to_owned(),
        "null".to_owned(),
        "[]".to_owned(),
        "\"x\"".to_owned(),
        format!("\u{feff}{base}"),
        format!("{base}\u{feff}"),
        format!("{base} "),
        format!(" \t\r\n{base}\r\n\t "),
        format!("{base}x"),
        format!("{base}{base}"),
        format!("{base},"),
        format!("{base}\u{0}"),
        format!("\u{a0}{base}"),
        format!("\u{b}{base}"),
        format!("\u{c}{base}"),
        base.replace(',', " , ").replace(':', " : "),
        base.replace(',', "\n,\n").replace(':', "\t:\t"),
        base.replace(',', "\u{a0},"),
        base.replace(',', "\u{c},"),
    ];
    for ws in [" ", "\t", "\r", "\n", "\r\n"] {
        docs.push(
            base.replace('{', &format!("{{{ws}"))
                .replace('}', &format!("{ws}}}")),
        );
        docs.push(
            base.replace('[', &format!("[{ws}"))
                .replace(']', &format!("{ws}]")),
        );
    }
    for doc in docs {
        assert_same(&doc);
    }
}

/// `artemis_core::json` refuses nesting beyond `DEFAULT_MAX_DEPTH` (the
/// top-level object counting as one level); the scanner counts the same
/// way, and stops there instead of recursing without bound.
#[test]
fn nesting_depth_is_limited_as_in_artemis_core_json() {
    for depth in [1, 2, 100, 125, 126, 127, 128, 129, 130, 200] {
        let lists = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let objects = format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth));
        for value in [&lists, &objects] {
            for doc in in_every_position(value) {
                assert_same(&doc);
            }
        }
    }
    // Unclosed and very deep: refused at the limit, without exhausting the
    // stack (each level is a frame of `skip_value`).
    for value in ["[".repeat(1_000_000), "{\"a\":".repeat(300_000)] {
        let doc = format!(r#"{{"type":"next","id":"1","payload":{value}"#);
        assert!(!scan_ok(&doc));
        assert_eq!(classify_server(&text(&doc)), ServerFrame::Unknown);
    }
}

/// Repeated keys: `artemis_core::json` keeps the last value (at the first
/// position), and PR #46 looked the key up in that object; the scanner
/// lets each occurrence overwrite the last.
#[test]
fn repeated_keys_keep_the_last_occurrence() {
    let docs = [
        r#"{"type":"next","type":"complete","id":"1"}"#,
        r#"{"type":"complete","type":"next","id":"1","payload":{}}"#,
        r#"{"type":"next","type":1,"id":"1"}"#,
        r#"{"type":1,"type":"next","id":"1"}"#,
        r#"{"type":"next","id":"1","id":"2"}"#,
        r#"{"type":"next","id":"1","id":2}"#,
        r#"{"type":"next","id":2,"id":"1"}"#,
        r#"{"type":"complete","id":"1","id":""}"#,
        r#"{"type":"complete","id":"","id":"1"}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":"{a}"},"payload":1}"#,
        r#"{"type":"subscribe","id":"1","payload":1,"payload":{"query":"{a}"}}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":"{a}"},"payload":null}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":"{a}"},"payload":{}}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":"{a}","query":1}}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":1,"query":"{a}"}}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":"{a}","variables":[],"variables":{}}}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":"{a}","variables":{},"variables":[]}}"#,
        r#"{"type":"subscribe","id":"1","payload":{"query":"{a}","operationName":1,"operationName":null}}"#,
        r#"{"type":"connection_init","payload":1,"payload":{}}"#,
        r#"{"type":"connection_init","payload":{},"payload":1}"#,
        r#"{"\u0074ype":"next","\u0069d":"1"}"#,
        r#"{"type":"next","i\u0064":"1","id":"2"}"#,
    ];
    for doc in docs {
        assert_same(doc);
    }
}

/// Every `graphql-transport-ws` message type, with its fields missing,
/// extra, empty, wrong-typed, and in any order.
#[test]
fn every_message_type_with_missing_extra_and_wrong_fields() {
    let types = [
        "connection_init",
        "connection_ack",
        "ping",
        "pong",
        "subscribe",
        "next",
        "error",
        "complete",
        "Next",
        "",
        "unknown",
    ];
    let ids: &[Option<&str>] = &[
        None,
        Some(r#""1""#),
        Some(r#""""#),
        Some(r#""a\nb""#),
        Some("1"),
        Some("null"),
        Some("[]"),
        Some("{}"),
    ];
    let payloads: &[Option<&str>] = &[
        None,
        Some("null"),
        Some("{}"),
        Some("[]"),
        Some("1"),
        Some(r#""x""#),
        Some(r#"{"query":"{a}"}"#),
        Some(r#"{"query":"{a}","operationName":"A","variables":{"x":1},"extensions":{}}"#),
        Some(r#"{"query":"{a}","operationName":null,"variables":null,"extensions":null}"#),
        Some(r#"{"query":null}"#),
        Some(r#"{"query":1}"#),
        Some(r#"{"query":"{a}","operationName":[]}"#),
        Some(r#"{"query":"{a}","variables":"x"}"#),
        Some(r#"{"query":"{a}","extensions":true}"#),
        Some(r#"{"data":{"a":1}}"#),
        Some(r#"[{"message":"boom"}]"#),
    ];
    let mut n = 0;
    for ty in types {
        for &id in ids {
            for &payload in payloads {
                let mut fields = vec![format!(r#""type":"{ty}""#)];
                if let Some(id) = id {
                    fields.push(format!(r#""id":{id}"#));
                }
                if let Some(p) = payload {
                    fields.push(format!(r#""payload":{p}"#));
                }
                assert_same(&format!("{{{}}}", fields.join(",")));
                fields.reverse();
                assert_same(&format!("{{{}}}", fields.join(",")));
                fields.push(r#""extra":{"type":"next","id":"9"}"#.to_owned());
                assert_same(&format!("{{{}}}", fields.join(",")));
                n += 3;
            }
        }
        // The type itself missing or wrong-typed.
        assert_same(&format!(r#"{{"ty":"{ty}","id":"1"}}"#));
    }
    for ty in ["1", "null", "true", "[]", "{}", r#"["next"]"#] {
        assert_same(&format!(r#"{{"type":{ty},"id":"1","payload":{{}}}}"#));
    }
    assert!(n > 1000);
}

#[test]
fn non_text_messages() {
    let frames = [
        Message::Close(None),
        Message::Close(Some(CloseFrame {
            code: 4400,
            reason: "x".into(),
        })),
        Message::Ping(vec![1].into()),
        Message::Pong(Vec::new().into()),
        Message::Binary(vec![0xff, 0xfe].into()),
        Message::Binary(br#"{"type":"next","id":"1"}"#.to_vec().into()),
        Message::Binary(br#"{"type":"complete","id":"\xc3"}"#.to_vec().into()),
        Message::Binary(
            b"{\"type\":\"complete\",\"id\":\"\xc3\x28\"}"
                .to_vec()
                .into(),
        ),
        Message::Binary(
            b"{\"type\":\"complete\",\"id\":\"\xed\xa0\x80\"}"
                .to_vec()
                .into(),
        ),
    ];
    for m in &frames {
        assert_eq!(classify_client(m), reference::classify_client(m), "{m:?}");
        assert_eq!(classify_server(m), reference::classify_server(m), "{m:?}");
    }
}

// ---------------------------------------------------------------------------
// Random documents.

/// A random message: mostly the shape of a `graphql-transport-ws` message,
/// with every field optional, repeated, reordered or wrong-typed.
fn gen_message(rng: &mut Rng) -> String {
    let types = [
        "\"connection_init\"",
        "\"connection_ack\"",
        "\"ping\"",
        "\"pong\"",
        "\"subscribe\"",
        "\"next\"",
        "\"error\"",
        "\"complete\"",
        "\"\\u006eext\"",
        "\"bogus\"",
        "1",
        "null",
    ];
    let ids = [
        "\"1\"",
        "\"2\"",
        "\"\"",
        "\"a\\u0000\"",
        "7",
        "null",
        "[\"1\"]",
    ];
    let mut fields: Vec<String> = Vec::new();
    for _ in 0..=rng.below(4) {
        let field = match rng.below(9) {
            0 | 1 => format!("\"type\":{}", rng.pick(&types)),
            2 | 3 => format!("\"id\":{}", rng.pick(&ids)),
            4 => {
                let mut members = Vec::new();
                if rng.chance(80) {
                    members.push(format!(
                        "\"query\":{}",
                        if rng.chance(85) {
                            gen_string(rng)
                        } else {
                            gen_value(rng, 1)
                        }
                    ));
                }
                for key in ["operationName", "variables", "extensions"] {
                    if rng.chance(30) {
                        members.push(format!("\"{key}\":{}", gen_value(rng, 2)));
                    }
                }
                if rng.chance(20) {
                    members.push(format!("\"other\":{}", gen_value(rng, 2)));
                }
                if rng.chance(30) {
                    members.reverse();
                }
                format!("\"payload\":{{{}}}", members.join(","))
            }
            5 | 6 => format!("\"payload\":{}", gen_value(rng, 3)),
            7 => format!(
                "\"{}\":{}",
                rng.pick(&["extra", "Type", "ID"]),
                gen_value(rng, 2)
            ),
            _ => format!("\"type\":\"next\",\"id\":{}", rng.pick(&ids)),
        };
        fields.push(field);
    }
    format!("{}{{{}}}{}", gen_ws(rng), fields.join(","), gen_ws(rng))
}

#[test]
fn random_documents_and_mutations_are_classified_as_artemis_core_json_and_pr46_do() {
    let (seed, cases) = settings();
    let mut kinds = [0usize; 2];
    for case in 0..cases * 4 {
        let mut rng = Rng::for_case(seed, "ws-json", case);
        let doc = if rng.chance(50) {
            gen_message(&mut rng)
        } else {
            format!(
                r#"{{"type":"next","id":"1","payload":{}}}"#,
                gen_value(&mut rng, 4)
            )
        };
        let doc = if rng.chance(50) {
            mutate(&mut rng, &doc)
        } else {
            doc
        };
        kinds[usize::from(core_ok(&doc))] += 1;
        if let Some(d) = difference(&doc) {
            let chars: Vec<char> = doc.chars().collect();
            let small: String = shrink(&chars, |c| {
                difference(&c.iter().collect::<String>()).is_some()
            })
            .into_iter()
            .collect();
            panic!(
                "seed {seed:#x} case {case}: {d}\n  input: {doc:?}\n  shrunk: {small:?} ({})",
                difference(&small).unwrap_or_default()
            );
        }
    }
    // Both verdicts are well represented.
    assert!(kinds[0] > 1000 && kinds[1] > 1000, "{kinds:?}");
}

// ---------------------------------------------------------------------------
// The checker as a whole.

#[derive(Debug, Clone)]
enum Step {
    /// The server read a client message.
    Read(Message),
    /// The server wrote a frame.
    Write(Message),
}

/// Run `steps` through both checkers; the first difference.
fn checker_difference(steps: &[Step]) -> Option<String> {
    let mut new = Checker::default();
    let mut old = reference::Checker::default();
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Read(m) => {
                new.read(m);
                old.read(m);
            }
            Step::Write(m) => {
                let (a, b) = (new.write(m), old.write(m));
                if a != b {
                    return Some(format!("step {i}: {a:?} vs PR #46 {b:?}"));
                }
            }
        }
        if new.answers_peer_close() != old.answers_peer_close() {
            return Some(format!("step {i}: answers_peer_close differs"));
        }
        let (a, b) = (new.transcript(), old.transcript());
        if a != b {
            return Some(format!("step {i}: transcript\n{a}vs PR #46\n{b}"));
        }
    }
    None
}

fn close(code: u16) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: "r".into(),
    }))
}

fn gen_step(rng: &mut Rng) -> Step {
    let id = *rng.pick(&["1", "2", "3"]);
    let client = [
        r#"{"type":"connection_init"}"#.to_owned(),
        format!(r#"{{"id":"{id}","type":"subscribe","payload":{{"query":"{{a}}"}}}}"#),
        format!(r#"{{"id":"{id}","type":"subscribe","payload":{{"query":"{{a}}"}}}}"#),
        format!(r#"{{"id":"{id}","type":"complete"}}"#),
        r#"{"type":"ping"}"#.to_owned(),
    ];
    let server = [
        r#"{"type":"connection_ack"}"#.to_owned(),
        format!(r#"{{"id":"{id}","type":"next","payload":{{"data":{{"a":1}}}}}}"#),
        format!(r#"{{"id":"{id}","type":"next","payload":{{"data":{{"a":1}}}}}}"#),
        format!(r#"{{"id":"{id}","type":"next","payload":{{"data":{{"a":1}}}}}}"#),
        format!(r#"{{"id":"{id}","type":"complete"}}"#),
        format!(r#"{{"id":"{id}","type":"error","payload":[{{"message":"m"}}]}}"#),
        r#"{"type":"pong"}"#.to_owned(),
        r#"{"type":"ping"}"#.to_owned(),
    ];
    if rng.chance(55) {
        let m = if rng.chance(3) {
            if rng.chance(50) {
                close(1000)
            } else {
                Message::Close(None)
            }
        } else if rng.chance(8) {
            text(&mutate(rng, rng.clone().pick(&client).as_str()))
        } else {
            text(rng.pick(&client).as_str())
        };
        Step::Read(m)
    } else {
        let m = if rng.chance(4) {
            close(*rng.pick(&[1000, 4400, 4401, 4409, 4429, 1009]))
        } else if rng.chance(3) {
            Message::Ping(Vec::new().into())
        } else if rng.chance(8) {
            text(&mutate(rng, rng.clone().pick(&server).as_str()))
        } else {
            text(rng.pick(&server).as_str())
        };
        Step::Write(m)
    }
}

#[test]
fn random_sequences_get_the_same_verdicts_and_transcripts_as_pr46() {
    let (seed, cases) = settings();
    let mut violations = 0usize;
    for case in 0..cases {
        let mut rng = Rng::for_case(seed, "ws-checker", case);
        let mut steps = vec![
            Step::Read(text(r#"{"type":"connection_init"}"#)),
            Step::Write(text(r#"{"type":"connection_ack"}"#)),
        ];
        if rng.chance(20) {
            steps.clear();
        }
        for _ in 0..rng.below(40) {
            steps.push(gen_step(&mut rng));
        }
        if let Some(d) = checker_difference(&steps) {
            let small = shrink(&steps, |s| checker_difference(s).is_some());
            panic!("seed {seed:#x} case {case}: {d}\n  shrunk: {small:#?}");
        }
        let mut c = Checker::default();
        violations += usize::from(steps.iter().any(|s| match s {
            Step::Read(m) => {
                c.read(m);
                false
            }
            Step::Write(m) => c.write(m).is_err(),
        }));
    }
    assert!(violations > usize::try_from(cases / 10).unwrap_or(0));
}

/// PR #46's eleven planted server bugs (`spec/WsClientPlant*.cfg`, unit
/// tests `w1`…`w11`), as frame sequences: each is flagged at the planted
/// frame, with the same violation and transcript as PR #46's checker.
#[test]
#[allow(clippy::too_many_lines)]
fn pr46_planted_server_bugs_are_flagged_with_the_same_message() {
    let r = |s: &str| Step::Read(text(s));
    let w = |s: &str| Step::Write(text(s));
    let init = r#"{"type":"connection_init"}"#;
    let ack = r#"{"type":"connection_ack"}"#;
    let sub1 = r#"{"id":"1","type":"subscribe","payload":{"query":"subscription { a }"}}"#;
    let next1 = r#"{"id":"1","type":"next","payload":{"data":{"a":1}}}"#;
    let complete1 = r#"{"id":"1","type":"complete"}"#;
    let error1 = r#"{"id":"1","type":"error","payload":[{"message":"m"}]}"#;
    let plants: Vec<(&str, Vec<Step>, &str)> = vec![
        (
            "nextAfterComplete",
            vec![r(init), w(ack), r(sub1), w(next1), w(complete1), w(next1)],
            "`next` for an operation that is not running (\"1\")",
        ),
        (
            "nextAfterCancel",
            vec![r(init), w(ack), r(sub1), r(complete1), w(next1)],
            "`next` for an operation that is not running (\"1\")",
        ),
        (
            "nextBeforeAck",
            vec![r(init), r(sub1), w(next1)],
            "an operation frame before connection_ack",
        ),
        (
            "duplicateAck",
            vec![r(init), w(ack), w(ack)],
            "a second connection_ack",
        ),
        (
            "frameAfterClose",
            vec![r(init), w(ack), r(sub1), Step::Write(close(1001)), w(next1)],
            "a frame after the server's close frame",
        ),
        (
            "wrongCloseCode",
            vec![
                r(init),
                w(ack),
                r(sub1),
                w(next1),
                r(sub1),
                Step::Write(close(4400)),
            ],
            "closed with 4400, where the client's message requires 4409",
        ),
        (
            "unknownId",
            vec![
                r(init),
                w(ack),
                r(sub1),
                w(r#"{"id":"2","type":"next","payload":{"data":{"a":1}}}"#),
            ],
            "`next` for an operation that is not running (\"2\")",
        ),
        (
            "writeAfterPeerClose",
            vec![
                r(init),
                w(ack),
                r(sub1),
                Step::Read(Message::Close(None)),
                w(next1),
            ],
            "a frame after the server read the client's close frame",
        ),
        (
            "keepServingDuplicate",
            vec![r(init), w(ack), r(sub1), w(next1), r(sub1), w(next1)],
            "an operation frame after a message that closes the connection with 4409",
        ),
        (
            "completeAfterError",
            vec![r(init), w(ack), r(sub1), w(error1), w(complete1)],
            "`complete` for an operation that is not running (\"1\")",
        ),
        (
            "errorForStreaming",
            vec![r(init), w(ack), r(sub1), w(next1), r(init), w(error1)],
            "`error` for a running operation after a message that closes the connection (\"1\")",
        ),
    ];
    for (name, steps, expected) in plants {
        assert_eq!(checker_difference(&steps), None, "{name}");
        let mut c = Checker::default();
        let mut flagged = None;
        for (i, s) in steps.iter().enumerate() {
            match s {
                Step::Read(m) => c.read(m),
                Step::Write(m) => {
                    if let Err(e) = c.write(m) {
                        flagged = Some((i, e));
                        break;
                    }
                }
            }
        }
        assert_eq!(
            flagged,
            Some((steps.len() - 1, expected.to_owned())),
            "{name}"
        );
    }
}

/// The scanner borrows ids without escapes and decodes escaped ones: both
/// compare equal to PR #46's owned ids (checked above); the borrowed case
/// is really borrowed.
#[test]
fn ids_without_escapes_are_borrowed() {
    let m = text(r#"{"id":"abc","type":"next","payload":{}}"#);
    assert!(matches!(
        classify_server(&m),
        ServerFrame::Next(Cow::Borrowed("abc"))
    ));
    let m = text(r#"{"id":"a\u0062c","type":"next","payload":{}}"#);
    assert!(matches!(classify_server(&m), ServerFrame::Next(Cow::Owned(ref s)) if s == "abc"));
}
