//! Regression tests for the incremental publisher's lifecycle bugs found by
//! `spec/Publisher.tla` (I-1 to I-5; `spec/README.md` has the traces).
//!
//! Each test drives the real executor through the order of completions of
//! the model's counterexample. "Slow" fields yield once before resolving,
//! so they finish one poll after the fields that resolve at once; no timer
//! is involved.

/// `false`: the incremental executor takes its fast paths where it can.
/// `tests/incremental_on_general.rs` re-runs this file with `true` (its own
/// crate-root constant; this one is then unused).
#[allow(dead_code)]
const FORCE_GENERAL: bool = false;

mod incremental_support;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use artemis_core::incremental::{ItemStream, item_stream};
use artemis_core::{ExecutionRequest, FieldError, SchemaBuilder, Stream, Value};
use incremental_support::execute_incremental;

/// Pending once (waking itself), then ready: a field that resolves one poll
/// later than its synchronous siblings.
struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

async fn payloads(schema: &artemis_core::Schema, query: &str) -> Vec<String> {
    let mut stream = execute_incremental(schema, ExecutionRequest::new(query))
        .await
        .expect("an incremental response");
    let mut out = Vec::new();
    while let Some(payload) = stream.next().await {
        out.push(payload.to_json_string());
    }
    out
}

/// Every `pending` id gets exactly one `completed`, and nothing refers to
/// an id after its `completed`.
fn assert_well_formed(payloads: &[String]) {
    let mut announced = Vec::new();
    let mut completed = Vec::new();
    for (n, payload) in payloads.iter().enumerate() {
        let value = Value::from_json(payload).expect("JSON");
        let obj = value.as_object().expect("object");
        let ids = |key: &str| -> Vec<String> {
            obj.get(key)
                .and_then(Value::as_list)
                .map(|entries| {
                    entries
                        .iter()
                        .map(|e| {
                            e.as_object()
                                .unwrap()
                                .get("id")
                                .unwrap()
                                .as_str()
                                .unwrap()
                                .to_owned()
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        for id in ids("pending") {
            assert!(
                !announced.contains(&id),
                "{id} announced twice: {payloads:?}"
            );
            announced.push(id);
        }
        for id in ids("incremental") {
            assert!(
                announced.contains(&id),
                "{id} used before pending: {payloads:?}"
            );
            assert!(
                !completed.contains(&id),
                "{id} used after completed: {payloads:?}"
            );
        }
        for id in ids("completed") {
            assert!(
                announced.contains(&id),
                "{id} completed before pending: {payloads:?}"
            );
            assert!(
                !completed.contains(&id),
                "{id} completed twice: {payloads:?}"
            );
            completed.push(id);
        }
        let last = n + 1 == payloads.len();
        assert_eq!(
            obj.get("hasNext").and_then(Value::as_bool),
            Some(!last),
            "hasNext of payload {n}: {payloads:?}"
        );
    }
    announced.sort();
    completed.sort();
    assert_eq!(
        announced, completed,
        "every announced id completes: {payloads:?}"
    );
}

/// I-1 (`NoPanic`). `gB = {F, F2}` fails in the same poll in which `gA`
/// completes `P` and releases `F`: `F` fails, which cancels its other
/// grouped field set `gC` after it was queued to start. The publisher
/// panicked ("a started group has its record").
#[tokio::test]
async fn a_group_cancelled_in_the_poll_that_started_it_is_not_run() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String b: String! c: String }")
        .incremental_delivery(true)
        .sync_resolver("Query", "a", |_| Ok(Value::from("a")))
        .sync_resolver("Query", "b", |_| Err(FieldError::new("bad")))
        .sync_resolver("Query", "c", |_| Ok(Value::from("c")))
        .build()
        .unwrap();
    let result = payloads(
        &schema,
        r#"{ ... @defer(label: "P") { a ... @defer(label: "F") { b c } } ... @defer(label: "F2") { b } }"#,
    )
    .await;
    assert_well_formed(&result);
    assert_eq!(
        result,
        [
            r#"{"data":{},"pending":[{"id":"0","path":[],"label":"P"},{"id":"1","path":[],"label":"F2"}],"hasNext":true}"#,
            r#"{"pending":[{"id":"2","path":[],"label":"F"}],"incremental":[{"id":"0","data":{"a":"a"}}],"completed":[{"id":"0"},{"id":"2","errors":[{"message":"bad","locations":[{"line":1,"column":55}],"path":["b"]}]},{"id":"1","errors":[{"message":"bad","locations":[{"line":1,"column":55}],"path":["b"]}]}],"hasNext":false}"#,
        ]
    );
}

/// An async list that never ends and records being dropped.
fn endless(dropped: Arc<AtomicBool>) -> ItemStream {
    struct Endless(Arc<AtomicBool>);
    impl Stream for Endless {
        type Item = Result<Value, FieldError>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }
    impl Drop for Endless {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    item_stream(Endless(dropped))
}

/// I-2 (`EveryAnnouncedCompletes`). The stream `s` is found in `gL = {A,
/// B}` and announced when `A` completes; `B` then fails (`bad`). As is, the
/// failure cancelled the announced stream: it never got its `completed`
/// and the response ended with it pending. A stream that was announced
/// belongs to the data already delivered (under `A`), so it runs on.
#[tokio::test]
async fn an_announced_stream_outlives_the_failure_of_a_sibling_parent() {
    let dropped = Arc::new(AtomicBool::new(false));
    let source_dropped = Arc::clone(&dropped);
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { list: [Int] bad: String! }")
        .incremental_delivery(true)
        .sync_list_stream("Query", "list", move |_| {
            Ok(endless(Arc::clone(&source_dropped)))
        })
        .async_resolver("Query", "bad", |_| async {
            YieldOnce(false).await;
            Err(FieldError::new("bad"))
        })
        .build()
        .unwrap();
    let mut stream = execute_incremental(
        &schema,
        ExecutionRequest::new(
            r#"{ ... @defer(label: "A") { list @stream } ... @defer(label: "B") { list @stream bad } }"#,
        ),
    )
    .await
    .unwrap();
    let mut out = Vec::new();
    for _ in 0..2 {
        out.push(stream.next().await.unwrap().to_json_string());
    }
    assert_eq!(
        out,
        [
            r#"{"data":{},"pending":[{"id":"0","path":[],"label":"A"},{"id":"1","path":[],"label":"B"}],"hasNext":true}"#,
            r#"{"pending":[{"id":"2","path":["list"]}],"incremental":[{"id":"0","data":{"list":[]}}],"completed":[{"id":"0"},{"id":"1","errors":[{"message":"bad","locations":[{"line":1,"column":81}],"path":["bad"]}]}],"hasNext":true}"#,
        ]
    );
    // The stream is still pending: no further payload until its source
    // produces, and its source is alive.
    assert!(!dropped.load(Ordering::SeqCst));
    let waker = std::task::Waker::noop();
    let mut cx = Context::from_waker(waker);
    assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
    drop(stream);
    assert!(dropped.load(Ordering::SeqCst));
}

/// I-3 (`NoDataAfterCompleted`). `gB = {F1, F2}` is delivered when `F1`
/// completes, after `F2` (the fragment with the longer path) failed. As
/// is, the data went under `F2`'s id, after its `completed`; it belongs
/// under `F1` with a `subPath`.
#[tokio::test]
async fn shared_data_is_not_delivered_under_a_completed_fragment() {
    let schema = SchemaBuilder::new()
        .add_sdl("type A { x: String b: String c: String! } type Query { a: A }")
        .incremental_delivery(true)
        .sync_resolver("Query", "a", |_| {
            Ok(Value::object([("x", Value::from("x"))]))
        })
        .async_resolver("A", "b", |_| async {
            YieldOnce(false).await;
            Ok(Value::from("b"))
        })
        .build()
        .unwrap();
    let result = payloads(
        &schema,
        r#"{ a { x } ... @defer(label: "F1") { a { b } } a { ... @defer(label: "F2") { b c } } }"#,
    )
    .await;
    assert_well_formed(&result);
    assert_eq!(
        result,
        [
            r#"{"data":{"a":{"x":"x"}},"pending":[{"id":"0","path":[],"label":"F1"},{"id":"1","path":["a"],"label":"F2"}],"hasNext":true}"#,
            r#"{"completed":[{"id":"1","errors":[{"message":"Cannot return null for non-nullable field A.c.","locations":[{"line":1,"column":79}],"path":["a","c"]}]}],"hasNext":true}"#,
            r#"{"incremental":[{"id":"0","data":{"b":"b"},"subPath":["a"]}],"completed":[{"id":"0"}],"hasNext":false}"#,
        ]
    );
}

/// I-4 (`ParentFirst`). `F` is nested in `P`, and `F`'s fields come before
/// `P`'s own in the document. As is, `F` was treated like a fragment whose
/// parent has no fields: announced with `P` in the initial payload and
/// delivered before it.
#[tokio::test]
async fn a_nested_fragment_listed_first_still_waits_for_its_parent() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String b: String }")
        .incremental_delivery(true)
        .async_resolver("Query", "a", |_| async {
            YieldOnce(false).await;
            Ok(Value::from("a"))
        })
        .sync_resolver("Query", "b", |_| Ok(Value::from("b")))
        .build()
        .unwrap();
    let result = payloads(
        &schema,
        r#"{ ... @defer(label: "P") { ... @defer(label: "F") { b } a } }"#,
    )
    .await;
    assert_well_formed(&result);
    assert_eq!(
        result,
        [
            r#"{"data":{},"pending":[{"id":"0","path":[],"label":"P"}],"hasNext":true}"#,
            r#"{"pending":[{"id":"1","path":[],"label":"F"}],"incremental":[{"id":"0","data":{"a":"a"}},{"id":"1","data":{"b":"b"}}],"completed":[{"id":"0"},{"id":"1"}],"hasNext":false}"#,
        ]
    );
}

/// I-4, the failure side: a nested fragment of a fragment that fails is
/// never announced (as is, the promoted `F` was delivered although its
/// parent failed).
#[tokio::test]
async fn a_nested_fragment_listed_first_is_cancelled_with_its_parent() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String! b: String }")
        .incremental_delivery(true)
        .async_resolver("Query", "a", |_| async {
            YieldOnce(false).await;
            Err(FieldError::new("bad"))
        })
        .sync_resolver("Query", "b", |_| Ok(Value::from("b")))
        .build()
        .unwrap();
    let result = payloads(
        &schema,
        r#"{ ... @defer(label: "P") { ... @defer(label: "F") { b } a } }"#,
    )
    .await;
    assert_well_formed(&result);
    assert_eq!(
        result,
        [
            r#"{"data":{},"pending":[{"id":"0","path":[],"label":"P"}],"hasNext":true}"#,
            r#"{"completed":[{"id":"0","errors":[{"message":"bad","locations":[{"line":1,"column":57}],"path":["a"]}]}],"hasNext":false}"#,
        ]
    );
}

/// I-5 (`FailureReported`). `gB = {F, F2}` fails before `P` completes, while
/// `F` (nested in `P`) is not announced yet. As is, `F` vanished. graphql-js
/// ("Announces a nested fragment before completing its shared failure")
/// announces it when `P` completes and completes it with the errors.
#[tokio::test]
async fn a_fragment_that_failed_before_it_was_announced_reports_the_failure() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String b: String! c: String }")
        .incremental_delivery(true)
        .async_resolver("Query", "a", |_| async {
            YieldOnce(false).await;
            Ok(Value::from("a"))
        })
        .sync_resolver("Query", "b", |_| Err(FieldError::new("bad")))
        .sync_resolver("Query", "c", |_| Ok(Value::from("c")))
        .build()
        .unwrap();
    let result = payloads(
        &schema,
        r#"{ ... @defer(label: "P") { a ... @defer(label: "F") { b c } } ... @defer(label: "F2") { b } }"#,
    )
    .await;
    assert_well_formed(&result);
    assert_eq!(
        result,
        [
            r#"{"data":{},"pending":[{"id":"0","path":[],"label":"P"},{"id":"1","path":[],"label":"F2"}],"hasNext":true}"#,
            r#"{"completed":[{"id":"1","errors":[{"message":"bad","locations":[{"line":1,"column":55}],"path":["b"]}]}],"hasNext":true}"#,
            r#"{"pending":[{"id":"2","path":[],"label":"F"}],"incremental":[{"id":"0","data":{"a":"a"}}],"completed":[{"id":"0"},{"id":"2","errors":[{"message":"bad","locations":[{"line":1,"column":55}],"path":["b"]}]}],"hasNext":false}"#,
        ]
    );
}

/// Instrumentation over a cancelled unit (`CancelledHoldsNothing` in
/// `spec/Publisher.tla`, and the `ExecuteHooks` contract): `F` and `G` share
/// the grouped field set running `forever`, which never resolves. Each
/// fragment fails through its own non-null field, so the shared set owes
/// output to no one and is cancelled while running: its resolver future is
/// dropped before the response ends, and every unit's `on_execute_start` is
/// followed by exactly one `on_execute_end` or `on_execute_cancelled`.
#[tokio::test]
async fn a_running_group_cancelled_by_failures_closes_its_hooks() {
    use artemis_core::{ExecutionInfo, ExecutionResponse, Instrumentation};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Count {
        starts: AtomicUsize,
        ends: AtomicUsize,
        cancelled: AtomicUsize,
    }
    impl Instrumentation for Count {
        fn on_execute_start(&self, _info: &ExecutionInfo<'_>) {
            self.starts.fetch_add(1, Ordering::SeqCst);
        }
        fn on_execute_end(&self, _info: &ExecutionInfo<'_>, _response: &mut ExecutionResponse) {
            self.ends.fetch_add(1, Ordering::SeqCst);
        }
        fn on_execute_cancelled(&self, _info: &ExecutionInfo<'_>) {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dropped);
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { bad: String! bad2: String! forever: String }")
        .incremental_delivery(true)
        .sync_resolver("Query", "bad", |_| Err(FieldError::new("bad")))
        .async_resolver("Query", "bad2", |_| async {
            YieldOnce(false).await;
            Err(FieldError::new("bad2"))
        })
        .async_resolver("Query", "forever", move |_| {
            let guard = Guard(Arc::clone(&flag));
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
                Ok(Value::Null)
            }
        })
        .build()
        .unwrap();
    let count = Arc::new(Count::default());
    let mut request = ExecutionRequest::new(
        r#"{ ... @defer(label: "F") { bad forever } ... @defer(label: "G") { forever bad2 } }"#,
    );
    request.instrumentations.push(count.clone());
    let mut stream = execute_incremental(&schema, request).await.unwrap();
    let mut out = Vec::new();
    while let Some(payload) = stream.next().await {
        out.push(payload.to_json_string());
    }
    assert_well_formed(&out);
    assert!(
        out.last().unwrap().contains(r#""message":"bad2""#),
        "{out:?}"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "the cancelled unit's future is dropped"
    );
    // initial result, {F}, {G} end; {F, G} is cancelled.
    assert_eq!(count.starts.load(Ordering::SeqCst), 4);
    assert_eq!(count.ends.load(Ordering::SeqCst), 3);
    assert_eq!(count.cancelled.load(Ordering::SeqCst), 1);
    drop(stream);
    assert_eq!(
        count.cancelled.load(Ordering::SeqCst),
        1,
        "no second close on drop"
    );
}
