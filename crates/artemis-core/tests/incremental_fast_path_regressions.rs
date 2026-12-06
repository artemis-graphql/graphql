//! Regression tests for divergences between the incremental fast paths of
//! PR #42 and the general incremental executor, found by
//! `incremental_equivalence.rs`. Each test runs the request on the fast
//! paths and forced onto the general path
//! (`IncrementalPathProbe::force_general`) and pins the payloads.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use artemis_core::incremental::__private::{FastPath, IncrementalPathProbe};
use artemis_core::{ExecutionRequest, Schema, SchemaBuilder, Value, execute, execute_incremental};

async fn payloads(
    schema: &Schema,
    query: &str,
    root: &str,
    force: bool,
) -> (Vec<String>, Arc<IncrementalPathProbe>) {
    let mut request = ExecutionRequest::new(query);
    request.root_value = Value::from_json(root).unwrap();
    let probe = Arc::new(if force {
        IncrementalPathProbe::force_general()
    } else {
        IncrementalPathProbe::observe()
    });
    request.data.insert_arc(Arc::clone(&probe));
    let mut stream = execute_incremental(schema, request).await.unwrap();
    let mut out = Vec::new();
    while let Some(p) = stream.next().await {
        out.push(p.to_json_string());
    }
    (out, probe)
}

/// Divergence 1: a list completed with a `CompiledItemPlan` stopped at the
/// first non-null item that failed, so the errors of the later items (and
/// their resolver calls) were missing. The general incremental executor and
/// `execute` complete every item of the list and report every error.
#[tokio::test]
async fn divergence_1_compiled_items_complete_every_item_of_a_failing_list() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let schema = SchemaBuilder::new()
        .add_sdl("type Item { id: ID nn: String! r: String } type Query { ints: [Int!] items: [Item!] s: String }")
        .incremental_delivery(true)
        .sync_resolver("Item", "r", move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Value::from("r"))
        })
        .build()
        .unwrap();
    let root = r#"{"s": "s", "ints": [1, null, 3, "x", 5],
        "items": [{"id": "1", "nn": "a"}, {"id": "2", "nn": null}, {"id": "3", "nn": "c"}, {"id": "4", "nn": null}]}"#;
    let cases = [
        // Initial items only (`initialCount` beyond the list): leaf plan.
        (
            "{ s ints @stream(initialCount: 9) }",
            r#"{"errors":[{"message":"Cannot return null for non-nullable field Query.ints.","locations":[{"line":1,"column":5}],"path":["ints",1]},{"message":"Int cannot represent non-integer value: \"x\"","locations":[{"line":1,"column":5}],"path":["ints",3]}],"data":{"s":"s","ints":null}}"#,
        ),
        // Object plan with a resolver per item.
        (
            "{ s items @stream(initialCount: 9) { id nn r } }",
            r#"{"errors":[{"message":"Cannot return null for non-nullable field Item.nn.","locations":[{"line":1,"column":41}],"path":["items",1,"nn"]},{"message":"Cannot return null for non-nullable field Item.nn.","locations":[{"line":1,"column":41}],"path":["items",3,"nn"]}],"data":{"s":"s","items":null}}"#,
        ),
    ];
    for (query, expected) in cases {
        calls.store(0, Ordering::SeqCst);
        let (fast, probe) = payloads(&schema, query, root, false).await;
        let fast_calls = calls.swap(0, Ordering::SeqCst);
        let (general, _) = payloads(&schema, query, root, true).await;
        let general_calls = calls.swap(0, Ordering::SeqCst);
        assert!(probe.taken(FastPath::CompiledItems) > 0, "{query}");
        assert_eq!(general, [expected], "{query}");
        assert_eq!(fast, general, "{query}");
        assert_eq!(fast_calls, general_calls, "{query}");
        // The same errors as `execute` without the directive.
        // Spaces keep the error locations.
        let plain = query.replace("@stream(initialCount: 9)", &" ".repeat(24));
        let mut request = ExecutionRequest::new(plain);
        request.root_value = Value::from_json(root).unwrap();
        assert_eq!(execute(&schema, request).await.to_json_string(), expected);
    }
    // A stream batch: the later items' errors are dropped (the stream ends
    // at the first failure) on both paths, but every item is completed.
    let query = "{ s items @stream(initialCount: 1) { id nn r } }";
    calls.store(0, Ordering::SeqCst);
    let (fast, _) = payloads(&schema, query, root, false).await;
    let fast_calls = calls.swap(0, Ordering::SeqCst);
    let (general, _) = payloads(&schema, query, root, true).await;
    let general_calls = calls.swap(0, Ordering::SeqCst);
    assert_eq!(fast, general);
    assert_eq!((fast_calls, general_calls), (4, 4));
}
