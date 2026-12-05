//! Regression tests for what the subscription models found
//! (`artemis-core/spec/asis/SubscriptionStreamAsIs.tla` and
//! `spec/RequestScope.tla`), one per violated property, plus the operation
//! dispatch table of `Server::execute` and `Server::subscribe`. See
//! `spec/README.md`.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use artemis_core::{FieldError, SUBSCRIPTION_NEEDS_STREAM};
use artemis_dataloader::{BatchLoader, DataLoader, LoadFuture};
use artemis_server::stream::{self, Stream};
use artemis_server::{Request, Response, ResponseStream, Server, Value};

/// Every key `k` is `"name k"`; records each batch.
#[derive(Clone, Default)]
struct Names {
    batches: Arc<Mutex<Vec<Vec<i64>>>>,
}

impl BatchLoader<i64> for Names {
    type Value = Value;
    type Error = FieldError;
    fn load(
        &self,
        keys: &[i64],
    ) -> impl Future<Output = Result<HashMap<i64, Value>, FieldError>> + Send {
        let mut sorted = keys.to_vec();
        sorted.sort_unstable();
        self.batches.lock().unwrap().push(sorted);
        std::future::ready(Ok(keys
            .iter()
            .map(|&k| (k, Value::from(format!("name {k}"))))
            .collect()))
    }
}

/// A source stream that loads each event through a dataloader handle it
/// took from the subscribe resolver's `Ctx`.
struct LoadEach {
    loader: DataLoader<i64, Names>,
    keys: VecDeque<i64>,
    pending: Option<LoadFuture<Value, FieldError>>,
}

impl Stream for LoadEach {
    type Item = Result<Value, FieldError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(load) = self.pending.as_mut() {
                let loaded = std::task::ready!(Pin::new(load).poll(cx));
                self.pending = None;
                return Poll::Ready(Some(loaded.map(|v| v.unwrap_or(Value::Null))));
            }
            let Some(key) = self.keys.pop_front() else {
                return Poll::Ready(None);
            };
            self.pending = Some(self.loader.load(key));
        }
    }
}

/// Counts wake-ups.
#[derive(Default)]
struct CountingWaker(AtomicUsize);

impl Wake for CountingWaker {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Poll `stream` as an executor would: again only after a wake-up. Panics
/// if it returns `Pending` without anything left to wake it (a lost
/// wake-up: the task would sleep forever).
fn next_or_stuck(stream: &mut ResponseStream) -> Option<String> {
    let counter = Arc::new(CountingWaker::default());
    let waker = Waker::from(Arc::clone(&counter));
    let mut cx = Context::from_waker(&waker);
    for _ in 0..100 {
        let before = counter.0.load(Ordering::SeqCst);
        match Pin::new(&mut *stream).poll_next(&mut cx) {
            Poll::Ready(r) => return r.map(|r| r.to_json_string()),
            Poll::Pending => assert!(
                counter.0.load(Ordering::SeqCst) > before,
                "stuck: Pending with nothing left to wake the task"
            ),
        }
    }
    panic!("no progress after 100 polls")
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

/// `SourceLoadsResolve` (S-1): `Ctx::loader` in a subscribe resolver hands
/// out the subscription's dataloader, and a source stream that awaits a
/// load through it (to enrich each event) waited forever: the
/// subscription's scope was only dispatched while the subscribe resolver
/// ran, and nothing drove it while the response stream polled the source.
/// Now the response stream dispatches the subscription's loaders whenever
/// the source is waiting with keys queued, as the executor does for an
/// execution.
#[test]
fn a_source_awaiting_the_subscriptions_loader_is_dispatched() {
    let names = Names::default();
    let server = Server::builder()
        .sdl("type Query { ok: Boolean } type Subscription { names: String! }")
        .query("ok", |_| Ok(true))
        .batch_loader(names.clone())
        .subscription("names", |ctx| {
            Ok(LoadEach {
                loader: ctx.loader::<i64, Names>()?,
                keys: VecDeque::from([1, 2]),
                pending: None,
            })
        })
        .build()
        .unwrap();
    let mut s = rt()
        .block_on(server.subscribe(Request::new("subscription { names }")))
        .unwrap();
    assert_eq!(
        next_or_stuck(&mut s).as_deref(),
        Some(r#"{"data":{"names":"name 1"}}"#)
    );
    assert_eq!(
        next_or_stuck(&mut s).as_deref(),
        Some(r#"{"data":{"names":"name 2"}}"#)
    );
    assert_eq!(next_or_stuck(&mut s), None);
    // One batch per load the source made, on the subscription's loader.
    assert_eq!(*names.batches.lock().unwrap(), vec![vec![1], vec![2]]);
}

/// A batch that never finishes and records when it is dropped.
#[derive(Clone, Default)]
struct Stalls {
    started: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
}

struct DropFlag(Arc<AtomicUsize>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl BatchLoader<i64> for Stalls {
    type Value = Value;
    type Error = FieldError;
    fn load(
        &self,
        _: &[i64],
    ) -> impl Future<Output = Result<HashMap<i64, Value>, FieldError>> + Send {
        self.started.fetch_add(1, Ordering::SeqCst);
        let flag = DropFlag(Arc::clone(&self.dropped));
        async move {
            let _flag = flag;
            std::future::pending::<()>().await;
            unreachable!()
        }
    }
}

/// `NoWorkOnDroppedRegistries` and `DroppedHoldsNothing`
/// (`spec/SubscriptionScope.tla`): dropping the response stream while an
/// event's dataloader wave is in flight drops that batch, the event's
/// registry and the source at once; nothing keeps running for the event.
/// Holds as is; pinned here.
#[test]
fn dropping_mid_wave_cancels_the_events_batch() {
    let stalls = Stalls::default();
    let source_dropped = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&source_dropped);
    let server = Server::builder()
        .sdl("type Query { ok: Boolean } type Subscription { slow: Item! } type Item { id: Int! name: String }")
        .query("ok", |_| Ok(true))
        .batch_loader(stalls.clone())
        .subscription("slow", move |_| {
            let flag = DropFlag(Arc::clone(&flag));
            Ok(WithGuard {
                stream: stream::iter([Value::object([("id", Value::Int(1))])]),
                _guard: flag,
            })
        })
        .resolver_async("Item", "name", |ctx| {
            let loader = ctx.loader::<i64, Stalls>();
            async move { Ok(loader?.load(1).await?.unwrap_or(Value::Null)) }
        })
        .build()
        .unwrap();
    let mut s = rt()
        .block_on(server.subscribe(Request::new("subscription { slow { id name } }")))
        .unwrap();
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    assert!(Pin::new(&mut s).poll_next(&mut cx).is_pending());
    assert_eq!(
        stalls.started.load(Ordering::SeqCst),
        1,
        "the event's wave is in flight"
    );
    assert_eq!(stalls.dropped.load(Ordering::SeqCst), 0);
    drop(s);
    assert_eq!(
        stalls.dropped.load(Ordering::SeqCst),
        1,
        "the batch is dropped"
    );
    assert_eq!(
        source_dropped.load(Ordering::SeqCst),
        1,
        "the source is dropped"
    );
}

/// A stream that carries a value dropped with it (to observe the source's
/// drop).
struct WithGuard<S> {
    stream: S,
    _guard: DropFlag,
}

impl<S: Stream + Unpin> Stream for WithGuard<S> {
    type Item = S::Item;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        Pin::new(&mut self.stream).poll_next(cx)
    }
}

// ---------------------------------------------------------------------------
// Operation dispatch: entry point x operation type x document x selection
// ---------------------------------------------------------------------------

/// What an entry point did with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// One response with `data` (`execute`), or a stream yielding exactly
    /// one such response (`subscribe` of a query or mutation).
    Executed,
    /// A stream of one response per source event.
    Streamed,
    /// A request error (no `data`) whose message contains the text.
    RequestError(&'static str),
}

const DISPATCH_SDL: &str = "type Query { q: Int } type Mutation { m: Int } \
                            type Subscription { s: Int }";

const DOCS: [(&str, &str); 3] = [
    ("query", "query Q { q }"),
    ("mutation", "mutation M { m }"),
    ("subscription", "subscription S { s }"),
];

fn dispatch_server(subscribed: &Arc<AtomicUsize>) -> Server {
    let subscribed = Arc::clone(subscribed);
    Server::builder()
        .sdl(DISPATCH_SDL)
        .query("q", |_| Ok(1))
        .mutation("m", |_| Ok(2))
        .subscription("s", move |_| {
            subscribed.fetch_add(1, Ordering::SeqCst);
            Ok(stream::iter([3_i64, 4]))
        })
        .build()
        .unwrap()
}

/// The expected outcome of one row: the whole decision table.
fn expected(subscribe: bool, op: &str, valid: bool, selection: &str) -> Outcome {
    if !valid {
        return Outcome::RequestError("Cannot query field");
    }
    match selection {
        "unknown" => return Outcome::RequestError("Unknown operation named"),
        "missing" => return Outcome::RequestError("Must provide operation name"),
        _ => {}
    }
    match (subscribe, op) {
        (false, "subscription") => Outcome::RequestError(SUBSCRIPTION_NEEDS_STREAM),
        (true, "subscription") => Outcome::Streamed,
        _ => Outcome::Executed,
    }
}

#[allow(clippy::result_large_err)]
fn run(server: &Server, subscribe: bool, request: Request) -> (Outcome, Vec<String>) {
    let rt = rt();
    let classify = |r: &Response| {
        if r.data.is_some() {
            Outcome::Executed
        } else {
            Outcome::RequestError("")
        }
    };
    if subscribe {
        match rt.block_on(server.subscribe(request)) {
            Err(e) => (classify(&e), vec![e.to_json_string()]),
            Ok(mut s) => {
                let all: Vec<_> = rt.block_on(async {
                    let mut out = Vec::new();
                    while let Some(r) = s.next().await {
                        out.push(r.to_json_string());
                    }
                    out
                });
                let outcome = if all.len() == 1 && !all[0].contains(r#""s":"#) {
                    Outcome::Executed
                } else {
                    Outcome::Streamed
                };
                (outcome, all)
            }
        }
    } else {
        let r = rt.block_on(server.execute(request));
        (classify(&r), vec![r.to_json_string()])
    }
}

/// `Server::execute` and `Server::subscribe` for every operation type, a
/// valid and an invalid document, and an operation selected alone, by
/// `operationName` among several, by an unknown name, or with the name
/// missing among several: 2 x 3 x 2 x 4 = 48 rows. No subscribe resolver
/// runs unless the row streams.
#[test]
fn operation_dispatch_table() {
    let mut rows = 0;
    for subscribe in [false, true] {
        for (op, doc) in DOCS {
            for valid in [true, false] {
                for selection in ["alone", "named", "unknown", "missing"] {
                    rows += 1;
                    let subscribed = Arc::new(AtomicUsize::new(0));
                    let server = dispatch_server(&subscribed);
                    let doc = if valid {
                        doc.to_owned()
                    } else {
                        doc.replace(" }", " nope }")
                    };
                    let others: Vec<&str> = DOCS
                        .iter()
                        .filter(|(o, _)| *o != op)
                        .map(|(_, d)| *d)
                        .collect();
                    let name = &doc[doc.find(' ').unwrap() + 1..doc.find(" {").unwrap()];
                    let request = match selection {
                        "alone" => Request::new(doc.clone()),
                        "named" => Request::new(format!("{} {doc} {}", others[0], others[1]))
                            .operation_name(name),
                        "unknown" => {
                            Request::new(format!("{doc} {}", others[0])).operation_name("Nope")
                        }
                        _ => Request::new(format!("{doc} {}", others[0])),
                    };
                    let want = expected(subscribe, op, valid, selection);
                    let (got, bodies) = run(&server, subscribe, request);
                    let row = format!(
                        "subscribe {subscribe}, {op}, valid {valid}, {selection}: {bodies:?}"
                    );
                    match want {
                        Outcome::RequestError(text) => {
                            assert_eq!(got, Outcome::RequestError(""), "{row}");
                            assert!(bodies[0].contains(text), "{row}");
                        }
                        _ => assert_eq!(got, want, "{row}"),
                    }
                    if want == Outcome::Streamed {
                        assert_eq!(bodies, [r#"{"data":{"s":3}}"#, r#"{"data":{"s":4}}"#]);
                    }
                    assert_eq!(
                        subscribed.load(Ordering::SeqCst),
                        usize::from(want == Outcome::Streamed),
                        "{row}"
                    );
                }
            }
        }
    }
    assert_eq!(rows, 48);
}
