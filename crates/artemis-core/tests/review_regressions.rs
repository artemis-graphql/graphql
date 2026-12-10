//! Regression tests for issues found in the Milestone 3 code review.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use artemis_core::{
    BatchDispatcher, BoxFuture, ExecutionRequest, FieldTimingInstrumentation, Instrumentation,
    MaxComplexityInstrumentation, MaxDepthInstrumentation, Schema, SchemaBuilder, Value, execute,
    validate,
};

fn parse(src: &str) -> artemis_parser::Document {
    let out = artemis_parser::parse(src);
    assert!(out.is_ok(), "{:?}", out.errors);
    out.document
}

/// A dispatcher that reports pending keys but dispatches none on its first wave,
/// and only releases the waiting resolver on a later wave.
struct StallingDispatcher {
    released: Arc<AtomicBool>,
    waves: std::sync::atomic::AtomicUsize,
}

impl BatchDispatcher for StallingDispatcher {
    fn has_pending(&self) -> bool {
        !self.released.load(Ordering::SeqCst)
    }

    fn dispatch(&self) -> BoxFuture<'_, usize> {
        Box::pin(async move {
            let wave = self.waves.fetch_add(1, Ordering::SeqCst);
            if wave == 0 {
                0
            } else {
                self.released.store(true, Ordering::SeqCst);
                1
            }
        })
    }
}

/// Future that stays pending until `flag` is set, re-waking itself each poll.
struct WaitFor(Arc<AtomicBool>);

impl std::future::Future for WaitFor {
    type Output = ();
    fn poll(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0.load(Ordering::SeqCst) {
            std::task::Poll::Ready(())
        } else {
            // Deliberately registers no waker: only the dispatch driver can make progress.
            std::task::Poll::Pending
        }
    }
}

#[tokio::test]
async fn empty_dispatch_wave_does_not_hang_execution() {
    let released = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&released);
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String }")
        .async_resolver("Query", "a", move |_| {
            let flag = Arc::clone(&flag);
            async move {
                WaitFor(flag).await;
                Ok(Value::from("done"))
            }
        })
        .build()
        .unwrap();

    let dispatcher = Arc::new(StallingDispatcher {
        released,
        waves: std::sync::atomic::AtomicUsize::new(0),
    });
    // Run execution in its own task so nothing but the dispatch driver can wake it
    // (a timer in the same task would mask a missing wake-up).
    let task = tokio::spawn(async move {
        execute(
            &schema,
            ExecutionRequest::new("{ a }").dispatcher(dispatcher),
        )
        .await
    });
    let resp = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("execution must not hang after an empty dispatch wave")
        .expect("execution task panicked");
    assert!(resp.is_ok(), "{:?}", resp.errors);
    assert_eq!(resp.data, Some(Value::object([("a", Value::from("done"))])));
}

fn chained_fragments(n: usize) -> String {
    let mut doc = String::from("{ user { ...F0 } }\n");
    for i in 0..n {
        let next = i + 1;
        if next < n {
            writeln!(
                doc,
                "fragment F{i} on User {{ a {{ ...F{next} }} b {{ ...F{next} }} }}"
            )
            .unwrap();
        } else {
            writeln!(doc, "fragment F{i} on User {{ id }}").unwrap();
        }
    }
    doc
}

fn user_schema() -> Schema {
    SchemaBuilder::new()
        .add_sdl(
            r"
            type Query { user: User users(first: Int): [User!]! }
            type User { id: ID! a: User b: User friends(first: Int): [User!]! }
            ",
        )
        .build()
        .unwrap()
}

#[test]
fn depth_and_complexity_are_linear_in_re_spread_fragments() {
    // Without memoization this is ~2^40 traversals and never finishes, so run it on
    // a watchdog thread instead of letting the test hang.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let schema = user_schema();
        let doc = parse(&chained_fragments(40));
        let depth = MaxDepthInstrumentation::new(100).measure_document(&doc);
        let complexity = MaxComplexityInstrumentation::new(10).measure_document(&schema, &doc);
        let _ = tx.send((depth, complexity));
    });
    let (depth, complexity) = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("depth/complexity measurement must not be exponential in fragment spreads");
    assert_eq!(depth, 41);
    assert!(complexity > 10);
}

#[test]
fn variable_limit_argument_cannot_bypass_complexity_limit() {
    let schema = user_schema();
    let doc = parse("query($n: Int) { users(first: $n) { friends(first: $n) { id } } }");

    let limiter = MaxComplexityInstrumentation::new(20);
    // users: 1 + 100 * (friends: 1 + 100 * 1)
    assert_eq!(limiter.measure_document(&schema, &doc), 1 + 100 * (1 + 100));

    let mut errors = Vec::new();
    limiter.on_validate_end(&schema, &doc, &mut errors);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].message.contains("Query complexity"));

    // The cap is configurable.
    let lenient = MaxComplexityInstrumentation::new(20).with_variable_list_multiplier(2);
    assert_eq!(lenient.measure_document(&schema, &doc), 1 + 2 * (1 + 2));

    // Literal limits are still honoured exactly.
    let literal = parse("{ users(first: 3) { id } }");
    assert_eq!(limiter.measure_document(&schema, &literal), 1 + 3);
}

#[tokio::test]
async fn field_timing_does_not_leak_between_requests() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String b: String }")
        .sync_resolver("Query", "a", |_| Ok(Value::from("a")))
        .sync_resolver("Query", "b", |_| Ok(Value::from("b")))
        .build()
        .unwrap();
    let timing = Arc::new(FieldTimingInstrumentation::new(true));

    for query in ["{ a }", "{ b }"] {
        let resp = execute(
            &schema,
            ExecutionRequest::new(query)
                .instrumentation(Arc::clone(&timing) as Arc<dyn Instrumentation>),
        )
        .await;
        assert!(resp.is_ok(), "{:?}", resp.errors);
        assert_eq!(timing.timings().len(), 1, "samples leaked for {query}");
    }
    assert_eq!(timing.timings()[0].field_name, "b");
}

#[tokio::test]
async fn unknown_fields_are_omitted_when_validation_is_disabled() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String }")
        .sync_resolver("Query", "a", |_| Ok(Value::from("x")))
        .build()
        .unwrap();

    let resp = execute(&schema, ExecutionRequest::new("{ a b }").validate(false)).await;
    assert!(resp.is_ok(), "{:?}", resp.errors);
    assert_eq!(resp.data, Some(Value::object([("a", Value::from("x"))])));

    // Also under a serial (mutation) root.
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String } type Mutation { m: String }")
        .sync_resolver("Mutation", "m", |_| Ok(Value::from("y")))
        .build()
        .unwrap();
    let resp = execute(
        &schema,
        ExecutionRequest::new("mutation { m nope }").validate(false),
    )
    .await;
    assert!(resp.is_ok(), "{:?}", resp.errors);
    assert_eq!(resp.data, Some(Value::object([("m", Value::from("y"))])));
}

#[tokio::test]
async fn custom_scalar_literal_may_contain_variables() {
    let schema = SchemaBuilder::new()
        .add_sdl("scalar JSON type Query { echo(j: JSON): JSON }")
        .sync_resolver("Query", "echo", |ctx| {
            Ok(ctx.arg_value("j").cloned().unwrap_or(Value::Null))
        })
        .build()
        .unwrap();

    let doc = parse("query($x: Int) { echo(j: {k: $x, l: [$x, 2]}) }");
    assert_eq!(validate(&schema, &doc), []);

    let resp = execute(
        &schema,
        ExecutionRequest::new("query($x: Int) { echo(j: {k: $x, l: [$x, 2]}) }")
            .variable("x", Value::Int(7)),
    )
    .await;
    assert!(resp.is_ok(), "{:?}", resp.errors);
    assert_eq!(
        resp.data,
        Some(Value::object([(
            "echo",
            Value::object([
                ("k", Value::Int(7)),
                ("l", Value::List(vec![Value::Int(7), Value::Int(2)])),
            ]),
        )]))
    );
}

#[tokio::test]
async fn schema_defaults_coerce_nested_input_field_defaults() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r"
            input Inner { f: Float = 1 }
            input Outer { inner: Inner = {} }
            type Query { a(i: Inner = {}): String b(o: Outer = {}): String }
            ",
        )
        .sync_resolver("Query", "a", |ctx| {
            Ok(Value::String(format!("{:?}", ctx.arg_value("i"))))
        })
        .sync_resolver("Query", "b", |ctx| {
            Ok(Value::String(format!("{:?}", ctx.arg_value("o"))))
        })
        .build()
        .unwrap();

    let resp = execute(&schema, ExecutionRequest::new("{ a b }")).await;
    assert!(resp.is_ok(), "{:?}", resp.errors);
    let data = resp.data.unwrap();
    let obj = data.as_object().unwrap();
    for field in ["a", "b"] {
        let debug = obj.get(field).and_then(Value::as_str).unwrap();
        assert!(debug.contains("Float(1.0)"), "{field}: {debug}");
        assert!(!debug.contains("Int(1)"), "{field}: {debug}");
    }
}

#[test]
fn overlapping_field_errors_are_reported_in_document_order() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String b: String c: String d: String }")
        .build()
        .unwrap();
    let doc = parse("{ x: a x: b y: c y: d z: a z: c }");
    let first: Vec<String> = validate(&schema, &doc)
        .into_iter()
        .map(|e| e.message)
        .collect();
    assert_eq!(first.len(), 3, "{first:?}");
    assert!(first[0].contains("\"x\""), "{first:?}");
    assert!(first[1].contains("\"y\""), "{first:?}");
    assert!(first[2].contains("\"z\""), "{first:?}");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn error_order_is_independent_of_parent_representation() {
    let sdl = r"
        type Query {
            linearObj: Wrapper
            sharedObj: Wrapper
            uniqueObj: Wrapper
            hashedObj: Wrapper
            linearList: Wrapper
            sharedList: Wrapper
        }
        type Wrapper {
            child: Child
            children: [Child]
        }
        type Child {
            id: ID!
            f0: String
            f3: [Int]
        }
    ";

    let linear_child_json = r#"{"id": null, "f0": "ok"}"#;
    let linear_wrapper_obj = Value::from_json(&format!(r#"{{"child": {linear_child_json}}}"#))
        .expect("valid linear wrapper");
    let shared_child = Value::object([("id", Value::Null), ("f0", Value::from("ok"))]);
    let shared_wrapper_obj = Arc::new(Value::object([("child", shared_child.clone())]));

    let mut hashed_pairs: Vec<(String, Value)> = (0..14)
        .map(|i| (format!("extra_{i}"), Value::Int(i)))
        .collect();
    hashed_pairs.push(("child".to_owned(), shared_child.clone()));
    let hashed_wrapper_obj = Arc::new(Value::object(hashed_pairs));

    let linear_wrapper_list =
        Value::from_json(&format!(r#"{{"children": [{linear_child_json}]}}"#))
            .expect("valid linear list wrapper");
    let shared_wrapper_list = Arc::new(Value::object([(
        "children",
        Value::List(vec![shared_child]),
    )]));

    let shared_obj_clone = Arc::clone(&shared_wrapper_obj);
    let hashed_obj_clone = Arc::clone(&hashed_wrapper_obj);
    let shared_list_clone = Arc::clone(&shared_wrapper_list);

    let schema = SchemaBuilder::new()
        .add_sdl(sdl)
        .sync_resolver("Query", "linearObj", move |_| Ok(linear_wrapper_obj.clone()))
        .sync_resolver("Query", "sharedObj", move |_| {
            Ok((*shared_obj_clone).clone())
        })
        .sync_resolver("Query", "uniqueObj", |_| {
            Ok(Value::object([(
                "child",
                Value::object([("id", Value::Null), ("f0", Value::from("ok"))]),
            )]))
        })
        .sync_resolver("Query", "hashedObj", move |_| {
            Ok((*hashed_obj_clone).clone())
        })
        .sync_resolver("Query", "linearList", move |_| {
            Ok(linear_wrapper_list.clone())
        })
        .sync_resolver("Query", "sharedList", move |_| {
            Ok((*shared_list_clone).clone())
        })
        // Resolver-backed non-iterable `f3` for `[Int]`.
        .sync_resolver("Child", "f3", |_| Ok(Value::Int(42)))
        .build()
        .unwrap();

    // Nested object under parent: compare Linear, shared SharedSlice, unique SharedSlice, Hashed.
    let mut obj_baseline = None;
    for field in ["linearObj", "sharedObj", "uniqueObj", "hashedObj"] {
        let query = format!("{{ w: {field} {{ child {{ id f0 f3 }} }} }}");
        let resp = execute(&schema, ExecutionRequest::new(query)).await;
        assert_eq!(resp.errors.len(), 2, "{field}: {:?}", resp.errors);
        assert!(
            resp.errors[0].message.contains("Expected Iterable"),
            "{field}: expected f3 error first (matching Linear), got {:?}",
            resp.errors
        );
        assert!(
            resp.errors[1]
                .message
                .contains("Cannot return null for non-nullable field Child.id"),
            "{field}: expected id error second, got {:?}",
            resp.errors
        );
        match &obj_baseline {
            None => obj_baseline = Some((resp.data, resp.errors)),
            Some((data, errors)) => {
                assert_eq!(&resp.data, data, "{field} data mismatch");
                assert_eq!(&resp.errors, errors, "{field} errors mismatch");
            }
        }
    }

    // Nested list under parent: compare Linear vs shared SharedSlice.
    let linear_list_resp = execute(
        &schema,
        ExecutionRequest::new("{ w: linearList { children { id f0 f3 } } }"),
    )
    .await;
    let shared_list_resp = execute(
        &schema,
        ExecutionRequest::new("{ w: sharedList { children { id f0 f3 } } }"),
    )
    .await;
    assert_eq!(linear_list_resp.errors.len(), 2);
    assert!(
        linear_list_resp.errors[0]
            .message
            .contains("Expected Iterable"),
        "expected f3 error first, got {:?}",
        linear_list_resp.errors
    );
    assert_eq!(shared_list_resp.data, linear_list_resp.data);
    assert_eq!(shared_list_resp.errors, linear_list_resp.errors);
}
