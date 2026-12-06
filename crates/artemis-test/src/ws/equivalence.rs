//! PR #47 replaced `WsClient`'s stash (a queue scanned, and every entry
//! re-decoded, on each `next_for`) with one indexed by operation id that
//! keeps the decoded message, and decodes operation messages by streaming
//! their members. This suite runs PR #46's reads ([`RefClient`], a
//! test-only copy of its `recv`, `try_recv`, `next_for` and `operation`
//! over the same socket) and the current ones side by side on two clients
//! fed the same server frames: many operations' messages interleaved,
//! reads by id in every order, ids reused after completion, messages for
//! unknown ids, cancelled subscribes with refusals still owed (W-14),
//! malformed payloads, WebSocket pings and close frames. Every read must
//! give the same result (or the same panic), and the stash the same size.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use axum::extract::ws::{CloseFrame, Message};
use futures_core::Stream;
use futures_sink::Sink;

use super::*;
use crate::decode::equivalence::reference::response_from_value;
use crate::test_support::{Rng, outcome, quietly, settings, shrink};

fn client(socket: &Socket) -> WsClient {
    WsClient {
        socket: Arc::clone(socket),
        stash: VecDeque::new(),
        stash_head: 0,
        stashed_count: 0,
        stash_by_id: HashMap::new(),
        task: None,
        received: 0,
    }
}

/// PR #46's reads (`origin/stack/36-test-implicit-states`, `src/ws/mod.rs`)
/// over a client's socket, with PR #46's own stash.
struct RefClient {
    inner: WsClient,
    stash: VecDeque<WsMessage>,
}

impl RefClient {
    async fn recv(&mut self) -> Option<WsMessage> {
        if let Some(m) = self.stash.pop_front() {
            return Some(m);
        }
        std::future::poll_fn(|cx| self.inner.poll_socket(cx)).await
    }

    fn try_recv(&mut self) -> Option<WsMessage> {
        if let Some(m) = self.stash.pop_front() {
            return Some(m);
        }
        match self
            .inner
            .poll_socket(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(m) => m,
            Poll::Pending => None,
        }
    }

    async fn operation(&mut self, id: &str) -> Result<Vec<TestResponse>, OperationError> {
        let mut out = Vec::new();
        loop {
            match self.next_for(id).await? {
                Some(r) => out.push(r),
                None => return Ok(out),
            }
        }
    }

    fn next_for(
        &mut self,
        id: &str,
    ) -> impl Future<Output = Result<Option<TestResponse>, OperationError>> + '_ {
        if !lock(&self.inner.socket).subscribed.contains(id) {
            panic!("next_for({id:?}): this client never subscribed operation {id:?}");
        }
        let id = id.to_owned();
        async move { self.next_for_subscribed(&id).await }
    }

    async fn next_for_subscribed(
        &mut self,
        id: &str,
    ) -> Result<Option<TestResponse>, OperationError> {
        let mut skipped = Vec::new();
        let result = loop {
            let message = match self.stash_position(id) {
                Some(i) => self.stash.remove(i),
                None => std::future::poll_fn(|cx| self.inner.poll_socket(cx)).await,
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
}

/// The server's end of one socket, driven by hand.
struct Server(Option<ServerEnd>);

impl Server {
    fn read_all(&mut self) {
        let Some(end) = self.0.as_mut() else { return };
        let mut cx = Context::from_waker(Waker::noop());
        while let Poll::Ready(Some(_)) = Pin::new(&mut *end).poll_next(&mut cx) {}
    }

    fn write(&mut self, m: Message) {
        if let Some(end) = self.0.as_mut() {
            let _ = Pin::new(end).start_send(m);
        }
    }
}

/// One step of a script, applied to both clients.
#[derive(Debug, Clone)]
enum Step {
    Subscribe(&'static str),
    Cancel(&'static str),
    /// The server reads what the client sent, then writes this.
    Write(Frame),
    /// The server goes away.
    Hangup,
    Recv,
    TryRecv,
    NextFor(&'static str),
    Operation(&'static str),
}

#[derive(Debug, Clone)]
enum Frame {
    Text(String),
    Ping,
    Close(u16),
}

impl Frame {
    fn message(&self) -> Message {
        match self {
            Self::Text(t) => Message::Text(t.as_str().into()),
            Self::Ping => Message::Ping(Vec::new().into()),
            Self::Close(code) => Message::Close(Some(CloseFrame {
                code: *code,
                reason: "bye".into(),
            })),
        }
    }
}

struct Side<C> {
    client: C,
    server: Server,
}

fn setup() -> (Side<WsClient>, Side<RefClient>) {
    let a: Socket = Arc::default();
    let b: Socket = Arc::default();
    let mut new = Side {
        client: client(&a),
        server: Server(Some(ServerEnd(Arc::clone(&a)))),
    };
    let mut old = Side {
        client: RefClient {
            inner: client(&b),
            stash: VecDeque::new(),
        },
        server: Server(Some(ServerEnd(Arc::clone(&b)))),
    };
    new.client.send(r#"{"type":"connection_init"}"#);
    old.client.inner.send(r#"{"type":"connection_init"}"#);
    for s in [&mut new.server, &mut old.server] {
        s.read_all();
        s.write(Message::Text(r#"{"type":"connection_ack"}"#.into()));
    }
    (new, old)
}

/// Poll a read once: it must be ready (the script only reads what is
/// there, or after the server went away).
fn now<T: std::fmt::Debug>(f: impl Future<Output = T>) -> String {
    match crate::poll_once(f) {
        Some(v) => format!("{v:?}"),
        None => "pending".to_owned(),
    }
}

/// Run `script` on both sides; the first difference.
fn difference(script: &[Step]) -> Option<String> {
    compare(script).err()
}

/// Run `script` on both sides: how many reads were compared (the script
/// stops at the first panic or waiting read), or the first difference.
fn compare(script: &[Step]) -> Result<usize, String> {
    let mut compared = 0;
    let (mut new, mut old) = setup();
    for (i, step) in script.iter().enumerate() {
        let (a, b) = match step {
            Step::Subscribe(id) => {
                new.client.subscribe(id, "subscription { a }");
                old.client.inner.subscribe(id, "subscription { a }");
                continue;
            }
            Step::Cancel(id) => {
                new.client.complete(id);
                old.client.inner.complete(id);
                continue;
            }
            Step::Write(f) => {
                for s in [&mut new.server, &mut old.server] {
                    s.read_all();
                    s.write(f.message());
                }
                continue;
            }
            Step::Hangup => {
                for s in [&mut new.server, &mut old.server] {
                    s.read_all();
                    s.0 = None;
                }
                continue;
            }
            Step::Recv => (
                outcome(|| now(new.client.recv())),
                outcome(|| now(old.client.recv())),
            ),
            Step::TryRecv => (
                outcome(|| format!("{:?}", new.client.try_recv())),
                outcome(|| format!("{:?}", old.client.try_recv())),
            ),
            Step::NextFor(id) => (
                outcome(|| now(new.client.next_for(id))),
                outcome(|| now(old.client.next_for(id))),
            ),
            Step::Operation(id) => (
                outcome(|| now(new.client.operation(id))),
                outcome(|| now(old.client.operation(id))),
            ),
        };
        if a != b {
            return Err(format!("step {i} {step:?}: {a:?}\n  PR #46: {b:?}"));
        }
        compared += 1;
        // Both waiting: the script read something that is not there (its
        // count is approximate). Dropping a waiting read is where the two
        // differ on purpose (`a_cancelled_next_for_keeps_...`): stop here.
        if a.is_err() || a.as_ref().is_ok_and(|s| s == "pending") {
            return Ok(compared);
        }
        let (n, o) = (new.client.stashed_count, old.client.stash.len());
        if n != o {
            return Err(format!("step {i}: {n} stashed, PR #46 {o}"));
        }
        if format!("{:?}", new.client) != format!("WsClient {{ stashed: {o}, .. }}") {
            return Err(format!("step {i}: {:?}", new.client));
        }
    }
    Ok(compared)
}

const IDS: [&str; 4] = ["1", "2", "3", "a\"b"];

fn id_json(id: &str) -> String {
    Value::from(id).to_json_string()
}

fn next(id: &str, n: usize) -> Frame {
    Frame::Text(format!(
        r#"{{"id":{},"type":"next","payload":{{"data":{{"n":{n}}}}}}}"#,
        id_json(id)
    ))
}

/// A random script: operations subscribed, streamed, completed, cancelled
/// and subscribed again, with reads in any order. Mostly what a correct
/// server writes (so scripts get far), sometimes not.
#[allow(clippy::too_many_lines)]
fn gen_script(rng: &mut Rng) -> Vec<Step> {
    // Per id: subscribed (the client may read it), running (the server may
    // write for it).
    let mut subscribed: HashMap<&'static str, bool> = HashMap::new();
    let mut running: HashMap<&'static str, bool> = HashMap::new();
    // Messages written and not yet read (for "only read what is there").
    let mut unread_by_id: HashMap<&'static str, usize> = HashMap::new();
    let mut unread = 0usize;
    let mut gone = false;
    let mut script = Vec::new();
    let mut n = 0;
    for _ in 0..rng.below(60) {
        let id = *rng.pick(&IDS);
        let step = match rng.below(14) {
            0 | 1 if !running.get(id).copied().unwrap_or(false) => {
                subscribed.insert(id, true);
                running.insert(id, true);
                Step::Subscribe(id)
            }
            2 if running.get(id).copied().unwrap_or(false) && rng.chance(40) => {
                running.insert(id, false);
                Step::Cancel(id)
            }
            3..=7 if running.get(id).copied().unwrap_or(false) && !gone => {
                n += 1;
                let frame = match rng.below(20) {
                    0..=12 => next(id, n),
                    13 | 14 => {
                        running.insert(id, false);
                        Frame::Text(format!(r#"{{"id":{},"type":"complete"}}"#, id_json(id)))
                    }
                    15 => {
                        running.insert(id, false);
                        Frame::Text(format!(
                            r#"{{"id":{},"type":"error","payload":[{{"message":"m{n}","path":["a",{n}]}}]}}"#,
                            id_json(id)
                        ))
                    }
                    16 => Frame::Text(format!(
                        r#"{{"type":"next","payload":{{"data":{{"n":{n}}}}},"id":{},"id":"zz"}}"#,
                        id_json(id)
                    )),
                    17 if id == "1" => Frame::Text(format!(
                        r#"{{"id":"1","type":"next","payload":{{"data":{{"n":{n}}},"extensions":{{"e":1}}}}}}"#
                    )),
                    18 => Frame::Text(format!(
                        r#"{{"id":{},"type":"next","payload":{{"errors":5,"foo":1}}}}"#,
                        id_json(id)
                    )),
                    _ => Frame::Text(format!(
                        r#"{{"id":{},"type":"next","payload":{{"data":{{"n":{n}}},"hasNext":false,"pending":[{{"id":"0","path":[]}}]}}}}"#,
                        id_json(id)
                    )),
                };
                if matches!(frame, Frame::Text(ref t) if !t.contains("\"zz\"")) {
                    *unread_by_id.entry(id).or_default() += 1;
                }
                unread += 1;
                Step::Write(frame)
            }
            8 if !gone => {
                unread += 1;
                Step::Write(match rng.below(6) {
                    0 => Frame::Ping,
                    1 => Frame::Text(r#"{"type":"ping"}"#.to_owned()),
                    2 => Frame::Text(r#"{"type":"pong","payload":{"x":1}}"#.to_owned()),
                    3 => next("9", 0),
                    4 if rng.chance(30) => {
                        gone = true;
                        Frame::Close(1000)
                    }
                    _ => Frame::Text(r#"{"type":"pong"}"#.to_owned()),
                })
            }
            9 if rng.chance(10) && !gone => {
                gone = true;
                Step::Hangup
            }
            10 if unread > 0 || gone => {
                unread = unread.saturating_sub(1);
                Step::Recv
            }
            11 => {
                unread = unread.saturating_sub(1);
                Step::TryRecv
            }
            12 | 13
                if subscribed.get(id).copied().unwrap_or(false)
                    && (gone || unread_by_id.get(id).copied().unwrap_or(0) > 0) =>
            {
                if let Some(c) = unread_by_id.get_mut(id) {
                    *c = c.saturating_sub(1);
                }
                if gone && rng.chance(50) {
                    Step::Operation(id)
                } else {
                    Step::NextFor(id)
                }
            }
            _ => continue,
        };
        script.push(step);
    }
    // Read whatever is left once the server is gone.
    if rng.chance(50) {
        script.push(Step::Hangup);
        for id in IDS {
            if subscribed.get(id).copied().unwrap_or(false) && rng.chance(50) {
                script.push(Step::Operation(id));
            }
        }
        for _ in 0..rng.below(8) {
            script.push(Step::Recv);
        }
    }
    script
}

#[test]
fn random_scripts_read_as_pr46_read_them() {
    let (seed, cases) = settings();
    let mut compared = 0usize;
    quietly(|| {
        for case in 0..cases {
            let mut rng = Rng::for_case(seed, "ws-stash", case);
            let script = gen_script(&mut rng);
            match compare(&script) {
                Ok(n) => compared += n,
                Err(d) => {
                    let small = shrink(&script, |s| difference(s).is_some());
                    panic!(
                        "seed {seed:#x} case {case}: {d}\n  shrunk: {small:?}\n  {}",
                        difference(&small).unwrap_or_default()
                    );
                }
            }
        }
    });
    // Scripts get far enough to compare several reads each on average.
    assert!(
        compared > usize::try_from(cases * 3).unwrap_or(0),
        "{compared} reads compared"
    );
}

/// Reads by id in every order over four interleaved operations.
#[test]
fn reads_by_id_in_every_order() {
    let ids = ["1", "2", "3", "a\"b"];
    let mut writes = Vec::new();
    for n in 0..3 {
        for id in ids {
            writes.push(Step::Write(next(id, n)));
        }
    }
    for id in ids {
        writes.push(Step::Write(Frame::Text(format!(
            r#"{{"id":{},"type":"complete"}}"#,
            id_json(id)
        ))));
    }
    // Every permutation of the four ids, each read in full, then the rest.
    let mut perms = Vec::new();
    permute(&mut ids.to_vec(), 0, &mut perms);
    quietly(|| {
        for perm in perms {
            for split in [false, true] {
                let mut script: Vec<Step> = ids.iter().map(|id| Step::Subscribe(id)).collect();
                script.extend(writes.iter().cloned());
                for id in &perm {
                    if split {
                        script.push(Step::NextFor(id));
                        script.push(Step::Recv);
                    } else {
                        script.push(Step::Operation(id));
                    }
                }
                script.push(Step::Hangup);
                script.extend(std::iter::repeat_n(Step::Recv, 20));
                assert_eq!(difference(&script), None, "{perm:?}");
            }
        }
    });
}

fn permute(items: &mut Vec<&'static str>, k: usize, out: &mut Vec<Vec<&'static str>>) {
    if k == items.len() {
        out.push(items.clone());
        return;
    }
    for i in k..items.len() {
        items.swap(k, i);
        permute(items, k + 1, out);
        items.swap(k, i);
    }
}

/// W-14 through the client: a refusal owed to a cancelled subscribe, the
/// id subscribed again, read by id.
#[test]
fn a_refusal_owed_to_a_cancelled_subscribe_reads_the_same() {
    let script = vec![
        Step::Subscribe("1"),
        Step::Cancel("1"),
        Step::Subscribe("1"),
        Step::Write(next("2", 0)),
        Step::Write(Frame::Text(
            r#"{"id":"1","type":"error","payload":[{"message":"too many operations"}]}"#.to_owned(),
        )),
        Step::Write(next("1", 1)),
        Step::Write(Frame::Text(r#"{"id":"1","type":"complete"}"#.to_owned())),
        Step::NextFor("1"),
        Step::NextFor("1"),
        Step::NextFor("1"),
        Step::Hangup,
        Step::Recv,
        Step::Recv,
    ];
    quietly(|| assert_eq!(difference(&script), None));
}

/// Reads after the connection ended, and a `next_for` for an id that was
/// never subscribed: the same results and panics.
#[test]
fn ends_and_misuse_read_the_same() {
    quietly(|| {
        for script in [
            vec![Step::NextFor("1")],
            vec![
                Step::Subscribe("1"),
                Step::Hangup,
                Step::NextFor("1"),
                Step::Recv,
            ],
            vec![
                Step::Subscribe("1"),
                Step::Write(next("1", 0)),
                Step::Write(Frame::Close(1000)),
                Step::Operation("1"),
                Step::Recv,
                Step::NextFor("1"),
            ],
            vec![
                Step::Subscribe("1"),
                Step::Subscribe("2"),
                Step::Write(next("2", 0)),
                Step::Write(Frame::Ping),
                Step::Write(Frame::Text(
                    r#"{"id":"1","type":"next","payload":5}"#.to_owned(),
                )),
                Step::NextFor("1"),
            ],
            vec![
                Step::Subscribe("1"),
                Step::Write(Frame::Text(
                    r#"{"id":"1","type":"error","payload":{}}"#.to_owned(),
                )),
                Step::NextFor("1"),
            ],
            vec![
                Step::Subscribe("1"),
                Step::Write(Frame::Text(r#"{"id":"1","type":"pong"}"#.to_owned())),
                Step::NextFor("1"),
            ],
            vec![
                Step::Subscribe("1"),
                Step::Write(next("7", 0)),
                Step::NextFor("1"),
            ],
        ] {
            assert_eq!(difference(&script), None, "{script:?}");
        }
    });
}

/// A `next_for` dropped while it waits (inside a timeout or a `select!`)
/// after taking other operations' messages off the socket. PR #46 kept
/// those in a local list it appended to the stash only when the read
/// finished, so they were lost; PR #47 stashes each at once, so they are
/// still read. This is the only behaviour of the stash that changed, and
/// it changed for the better: pinned here.
#[test]
fn a_cancelled_next_for_keeps_the_other_operations_messages() {
    let (mut new, mut old) = setup();
    for id in ["1", "2"] {
        new.client.subscribe(id, "subscription { a }");
        old.client.inner.subscribe(id, "subscription { a }");
    }
    for s in [&mut new.server, &mut old.server] {
        s.read_all();
        s.write(next("2", 1).message());
        s.write(next("2", 2).message());
    }
    assert!(crate::poll_once(new.client.next_for("1")).is_none());
    assert!(crate::poll_once(old.client.next_for("1")).is_none());
    let kept: Vec<String> = std::iter::from_fn(|| new.client.try_recv())
        .map(|m| m.to_string())
        .collect();
    assert_eq!(
        kept,
        [
            r#"{"type":"connection_ack"}"#,
            r#"{"id":"2","type":"next","payload":{"data":{"n":1}}}"#,
            r#"{"id":"2","type":"next","payload":{"data":{"n":2}}}"#,
        ]
    );
    // PR #46 lost all three.
    assert_eq!(old.client.try_recv(), None);
}

/// Operation messages with repeated, reordered, escaped or extra members:
/// `next_for` decodes the envelope by streaming its members (the last of
/// a repeated key wins, as in `artemis_core::json`), PR #46 parsed the
/// whole message into a `Value`. Every frame here is one the checker lets
/// through, so the read itself is compared.
#[test]
fn odd_envelopes_read_as_pr46_read_them() {
    let frames = [
        r#"{"id":"2","id":"1","type":"next","payload":{"data":{"n":1}}}"#,
        r#"{"id":"1","id":"2","type":"next","payload":{"data":{"n":1}}}"#,
        r#"{"id":1,"id":"1","type":"next","payload":{"data":{"n":1}}}"#,
        r#"{"id":"1","type":"complete","type":"next","payload":{"data":{"n":2}}}"#,
        r#"{"id":"1","type":"next","type":"complete"}"#,
        r#"{"id":"1","type":"next","payload":5,"payload":{"data":{"n":3}}}"#,
        r#"{"id":"1","type":"next","payload":{"data":{"n":3}},"payload":5}"#,
        r#"{"payload":{"data":{"n":4}},"type":"next","id":"1"}"#,
        r#"{"id":"1","type":"next","payload":{"data":{"n":5}},"extra":[1,{"id":"2"}]}"#,
        r#"{"id":"1","type":"next","payload":{"data":null,"errors":[{"message":"m"}]},"payload":{"data":{"n":6}}}"#,
        r#"{"id":"1","type":"error","payload":[{"message":"x"}],"payload":[{"message":"y"}]}"#,
        r#"{"id":"1","type":"next","payload":{"data":{}}}"#,
        r#"{"id":"1","type":"next","payload":{"data":{"s":"😀"}}}"#,
        " { \"id\" : \"1\" , \"type\" : \"next\" , \"payload\" : { \"data\" : { } } } ",
        r#"{"id":"1","type":"next","payload":{"data":{"n":1e2,"m":-0.5,"k":12345678901234567890}}}"#,
        r#"{"id":"1","type":"next","payload":{"data":{"n":1},"data":{"n":2}}}"#,
    ];
    let mut compared = 0;
    quietly(|| {
        for frame in frames {
            for first in ["1", "2"] {
                let script = vec![
                    Step::Subscribe("1"),
                    Step::Subscribe("2"),
                    Step::Write(Frame::Text(frame.to_owned())),
                    Step::Write(next("2", 7)),
                    Step::Write(Frame::Text(r#"{"id":"2","type":"complete"}"#.to_owned())),
                    Step::NextFor(first),
                    Step::NextFor(if first == "1" { "2" } else { "1" }),
                    Step::NextFor("2"),
                    Step::Recv,
                    Step::Hangup,
                    Step::Recv,
                ];
                match compare(&script) {
                    Ok(n) => compared += n,
                    Err(diff) => panic!("{frame}: {diff}"),
                }
            }
        }
    });
    assert!(
        compared >= frames.len() * 2 * 3,
        "{compared} reads compared"
    );
}
