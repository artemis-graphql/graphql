#![allow(missing_docs)]

//! Criterion benchmarks for incremental delivery (`@defer` / `@stream`) in
//! `artemis-core`:
//!
//! - `unused/*` (the leading number): the cost of the directives being
//!   *available but unused*. `option_off` vs `option_on` runs the same
//!   query without directives through `execute` on a schema without and
//!   with `incremental_delivery(true)`; `if_false` runs it with
//!   `@defer(if: false)` and `@stream(if: false)` through
//!   `execute_incremental` (one payload, byte-identical to `execute`).
//! - `first_payload/*`: time to the initial payload. `execute` is the whole
//!   non-incremental response; `defer` is `execute_incremental` up to its
//!   first payload; `defer_all` drains every payload (the incremental tax
//!   is `defer_all - execute`).
//! - `stream_items/{sync,async}/N`: `@stream(initialCount: 0)` over a list of
//!   N items (10..10k), all payloads drained; throughput in items. `sync` is
//!   a list resolved at once (the rest in one payload), `async` an async
//!   list resolver (one item per payload).
//! - `nested_defer/D`: D nested `@defer` fragments, all payloads drained.
//!
//! Run with:
//! `cargo bench -p artemis-core --bench incremental`

use std::hint::black_box;

use artemis_core::incremental::item_stream;
use artemis_core::{
    ExecutionRequest, Schema, SchemaBuilder, Value, execute, execute_incremental, subscription,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const SDL: &str = r"
type Item { id: ID! name: String! }
type Nested { value: String! next: Nested }
type Query {
  hello: String!
  items: [Item!]!
  asyncItems(n: Int!): [Item!]!
  nested: Nested
}
";

fn item(i: usize) -> Value {
    Value::object([
        ("id", Value::String(i.to_string())),
        ("name", Value::String(format!("item {i}"))),
    ])
}

fn schema(incremental: bool) -> Schema {
    SchemaBuilder::new()
        .add_sdl(SDL)
        .incremental_delivery(incremental)
        .sync_list_stream("Query", "asyncItems", |ctx| {
            let n = ctx.arg("n").and_then(Value::as_i64).unwrap_or_default();
            let n = usize::try_from(n).unwrap_or_default();
            Ok(item_stream(subscription::iter((0..n).map(|i| Ok(item(i))))))
        })
        .build()
        .expect("schema")
}

fn nested(depth: usize) -> Value {
    let mut value = Value::Null;
    for d in (0..depth).rev() {
        value = Value::object([("value", Value::String(format!("v{d}"))), ("next", value)]);
    }
    value
}

fn root(items: usize, depth: usize) -> Value {
    Value::object([
        ("hello", Value::from("world")),
        ("items", Value::List((0..items).map(item).collect())),
        ("nested", nested(depth)),
    ])
}

fn request(query: &str, root_value: &Value) -> ExecutionRequest {
    let mut request = ExecutionRequest::new(query);
    request.root_value = root_value.clone();
    request
}

async fn drain(schema: &Schema, request: ExecutionRequest) -> usize {
    match execute_incremental(schema, request).await {
        Ok(mut stream) => {
            let mut n = 0;
            while let Some(payload) = stream.next().await {
                black_box(payload);
                n += 1;
            }
            n
        }
        Err(response) => {
            black_box(response);
            0
        }
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

fn bench_unused(c: &mut Criterion) {
    let rt = rt();
    let off = schema(false);
    let on = schema(true);
    let root = root(100, 0);
    let plain = "{ hello items { id name } }";
    let if_false = "{ hello ... @defer(if: false) { items @stream(if: false) { id name } } }";

    let mut group = c.benchmark_group("unused");
    group.bench_function("option_off", |b| {
        b.iter(|| rt.block_on(execute(&off, request(plain, &root))));
    });
    group.bench_function("option_on", |b| {
        b.iter(|| rt.block_on(execute(&on, request(plain, &root))));
    });
    group.bench_function("if_false", |b| {
        b.iter(|| rt.block_on(drain(&on, request(if_false, &root))));
    });
    group.finish();
}

fn bench_first_payload(c: &mut Criterion) {
    let rt = rt();
    let on = schema(true);
    let root = root(100, 0);
    let plain = "{ hello items { id name } }";
    let deferred = "{ hello ... @defer { items { id name } } }";

    let mut group = c.benchmark_group("first_payload");
    group.bench_function("execute", |b| {
        b.iter(|| rt.block_on(execute(&on, request(plain, &root))));
    });
    group.bench_function("defer", |b| {
        b.iter(|| {
            rt.block_on(async {
                let mut stream = execute_incremental(&on, request(deferred, &root))
                    .await
                    .unwrap();
                black_box(stream.next().await)
            })
        });
    });
    group.bench_function("defer_all", |b| {
        b.iter(|| rt.block_on(drain(&on, request(deferred, &root))));
    });
    group.finish();
}

fn bench_stream_items(c: &mut Criterion) {
    let rt = rt();
    let on = schema(true);
    let mut group = c.benchmark_group("stream_items");
    for n in [10_usize, 100, 1_000, 10_000] {
        group.throughput(Throughput::Elements(n as u64));
        let root = root(n, 0);
        let sync = "{ items @stream(initialCount: 0) { id name } }";
        group.bench_with_input(BenchmarkId::new("sync", n), &n, |b, _| {
            b.iter(|| rt.block_on(drain(&on, request(sync, &root))));
        });
        let asynchronous =
            format!("{{ asyncItems(n: {n}) @stream(initialCount: 0) {{ id name }} }}");
        let empty = Value::Null;
        group.bench_with_input(BenchmarkId::new("async", n), &n, |b, _| {
            b.iter(|| rt.block_on(drain(&on, request(&asynchronous, &empty))));
        });
    }
    group.finish();
}

fn bench_nested_defer(c: &mut Criterion) {
    let rt = rt();
    let on = schema(true);
    let mut group = c.benchmark_group("nested_defer");
    for depth in [1_usize, 4, 16] {
        let root = root(0, depth);
        let mut selection = String::from("value");
        for _ in 1..depth {
            selection = format!("value ... @defer {{ next {{ {selection} }} }}");
        }
        let query = format!("{{ hello ... @defer {{ nested {{ {selection} }} }} }}");
        group.bench_with_input(BenchmarkId::from_parameter(depth), &depth, |b, _| {
            b.iter(|| rt.block_on(drain(&on, request(&query, &root))));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_unused,
    bench_first_payload,
    bench_stream_items,
    bench_nested_defer
);
criterion_main!(benches);
