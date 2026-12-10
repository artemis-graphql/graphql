//! Deterministic allocation-counting harness for incremental delivery
//! (`@defer` / `@stream`) in `artemis-core`.
//!
//! Reports allocation counts, bytes allocated, and peak live heap across:
//! - directives available but unused (`option_off`, `option_on`,
//!   `execute_incremental`, `if_false`)
//! - initial payload and total incremental tax (`first_payload/*`)
//! - defer shapes (one, 8 siblings, shared-field deduplication, nested 1/4/16)
//! - `@stream` sync and async per-item cost (`10..1000` plus per-item delta
//!   `1000 - 100` vs plain non-streamed list of 1,000 items)
//! - streamed objects with a dataloader-backed field (`plain`, `sync`, `async`)
//!
//! Run with:
//! `cargo bench -p artemis-core --bench incremental_allocs`

use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;

use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};
use artemis_core::incremental::item_stream;
use artemis_core::{
    BatchDispatcher, BoxFuture, ExecutionRequest, FieldError, Schema, SchemaBuilder, Value,
    execute, execute_incremental, subscription,
};
use artemis_dataloader::{BatchLoader, DataLoader, LoaderRegistry};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

const SDL: &str = r"
type Item { id: ID! name: String! }
type DlItem { id: Int! label: String! }
type Nested { value: String! next: Nested }
type Bag { f0: String! f1: String! f2: String! f3: String! f4: String! f5: String! f6: String! f7: String! }
type Query {
  hello: String!
  items: [Item!]!
  asyncItems(n: Int!): [Item!]!
  dlItems: [DlItem!]!
  asyncDlItems(n: Int!): [DlItem!]!
  nested: Nested
  bag: Bag!
}
";

struct RegistryDispatcher(Arc<LoaderRegistry>);

impl BatchDispatcher for RegistryDispatcher {
    fn has_pending(&self) -> bool {
        self.0.has_pending()
    }

    fn dispatch(&self) -> BoxFuture<'_, usize> {
        Box::pin(self.0.dispatch_all())
    }
}

struct FastBatchLoader;

impl BatchLoader for FastBatchLoader {
    type Key = i64;
    type Value = String;
    type Error = String;

    fn load_batch(
        &self,
        keys: &[i64],
    ) -> impl std::future::Future<Output = Result<HashMap<i64, Self::Value>, Self::Error>> + Send
    {
        std::future::ready(Ok(keys
            .iter()
            .map(|&k| (k, format!("label-{k}")))
            .collect()))
    }
}

fn item(i: usize) -> Value {
    Value::object([
        ("id", Value::String(i.to_string())),
        ("name", Value::String(format!("item {i}"))),
    ])
}

fn dl_item(i: usize) -> Value {
    Value::object([("id", Value::Int(i64::try_from(i).unwrap_or(0)))])
}

fn bag_value() -> Value {
    Value::object([
        ("f0", Value::from("v0")),
        ("f1", Value::from("v1")),
        ("f2", Value::from("v2")),
        ("f3", Value::from("v3")),
        ("f4", Value::from("v4")),
        ("f5", Value::from("v5")),
        ("f6", Value::from("v6")),
        ("f7", Value::from("v7")),
    ])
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

fn dl_root(items: usize) -> Value {
    Value::object([("dlItems", Value::List((0..items).map(dl_item).collect()))])
}

fn bag_root() -> Value {
    Value::object([("bag", bag_value())])
}

fn schema(incremental: bool) -> Schema {
    SchemaBuilder::new()
        .add_sdl(SDL)
        .incremental_delivery(incremental)
        .sync_list_stream("Query", "asyncItems", |ctx| {
            let n = ctx
                .arg_value("n")
                .and_then(Value::as_i64)
                .unwrap_or_default();
            let n = usize::try_from(n).unwrap_or_default();
            Ok(item_stream(subscription::iter((0..n).map(|i| Ok(item(i))))))
        })
        .sync_list_stream("Query", "asyncDlItems", |ctx| {
            let n = ctx
                .arg_value("n")
                .and_then(Value::as_i64)
                .unwrap_or_default();
            let n = usize::try_from(n).unwrap_or_default();
            Ok(item_stream(subscription::iter(
                (0..n).map(|i| Ok(dl_item(i))),
            )))
        })
        .async_resolver("DlItem", "label", |ctx| {
            let id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let reg = ctx.data_arc::<LoaderRegistry>().unwrap();
            async move {
                let loader = reg.get::<FastBatchLoader>().unwrap();
                let v = loader
                    .load(id)
                    .await
                    .map_err(FieldError::new)?
                    .unwrap_or_default();
                Ok(Value::String(v))
            }
        })
        .build()
        .expect("schema")
}

fn request(query: &str, root_value: &Value) -> ExecutionRequest {
    let mut request = ExecutionRequest::new(query);
    request.root_value = root_value.clone();
    request
}

fn dl_request(query: &str, root_value: &Value) -> ExecutionRequest {
    let reg = Arc::new(LoaderRegistry::new().loader(DataLoader::new(FastBatchLoader)));
    let mut req = ExecutionRequest::new(query)
        .data_arc(Arc::clone(&reg))
        .dispatcher(Arc::new(RegistryDispatcher(reg)));
    req.root_value = root_value.clone();
    req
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

fn minus(long: AllocReport, short: AllocReport) -> AllocReport {
    AllocReport {
        allocs: long.allocs.saturating_sub(short.allocs),
        deallocs: long.deallocs.saturating_sub(short.deallocs),
        reallocs: long.reallocs.saturating_sub(short.reallocs),
        bytes_allocated: long.bytes_allocated.saturating_sub(short.bytes_allocated),
        bytes_deallocated: long
            .bytes_deallocated
            .saturating_sub(short.bytes_deallocated),
        peak_live_bytes: long.peak_live_bytes.saturating_sub(short.peak_live_bytes),
        net_live_bytes: long.net_live_bytes - short.net_live_bytes,
    }
}

#[allow(clippy::cast_possible_wrap)]
fn delta(a: u64, b: u64) -> i64 {
    a as i64 - b as i64
}

#[allow(clippy::too_many_lines)]
fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    let off = schema(false);
    let on = schema(true);
    let root_100 = root(100, 0);
    let root_dl_100 = dl_root(100);
    let root_bag = bag_root();
    let empty = Value::Null;

    let plain = "{ hello items { id name } }";
    let if_false = "{ hello ... @defer(if: false) { items @stream(if: false) { id name } } }";
    let deferred = "{ hello ... @defer { items { id name } } }";

    // Warm up lazy statics outside measurement.
    rt.block_on(execute(&off, request(plain, &root_100)));
    rt.block_on(drain(&on, request(deferred, &root_100)));

    let mut rows: Vec<(&'static str, u64, AllocReport)> = Vec::new();

    // 1. Unused / if: false
    let req = request(plain, &root_100);
    let (_, r_off) = measure_allocs(|| black_box(rt.block_on(execute(&off, req))));
    rows.push(("unused/option_off", 1, r_off));

    let req = request(plain, &root_100);
    let (_, r_on) = measure_allocs(|| black_box(rt.block_on(execute(&on, req))));
    rows.push(("unused/option_on", 1, r_on));

    let req = request(plain, &root_100);
    let (n, r_exec_inc) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    assert_eq!(n, 1);
    rows.push(("unused/execute_incremental", 1, r_exec_inc));

    let req = request(if_false, &root_100);
    let (n, r_if_false) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    assert_eq!(n, 1);
    rows.push(("unused/if_false", 1, r_if_false));

    // 2. First payload & incremental tax
    let req = request(plain, &root_100);
    let (_, r_plain) = measure_allocs(|| black_box(rt.block_on(execute(&on, req))));
    rows.push(("first_payload/execute", 1, r_plain));

    let req = request(deferred, &root_100);
    let (_, r_first) = measure_allocs(|| {
        rt.block_on(async {
            let mut stream = execute_incremental(&on, req).await.unwrap();
            black_box(stream.next().await)
        })
    });
    rows.push(("first_payload/defer", 1, r_first));

    let req = request(deferred, &root_100);
    let (n, r_defer_all) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    assert_eq!(n, 2);
    rows.push(("first_payload/defer_all", 1, r_defer_all));

    // 3. Defer shapes
    let siblings_plain = "{ bag { f0 f1 f2 f3 f4 f5 f6 f7 } }";
    let siblings_defer = "{ bag { \
        ... @defer(label: \"d0\") { f0 } \
        ... @defer(label: \"d1\") { f1 } \
        ... @defer(label: \"d2\") { f2 } \
        ... @defer(label: \"d3\") { f3 } \
        ... @defer(label: \"d4\") { f4 } \
        ... @defer(label: \"d5\") { f5 } \
        ... @defer(label: \"d6\") { f6 } \
        ... @defer(label: \"d7\") { f7 } \
    } }";
    let shared_dedup = "{ bag { \
        f0 \
        ... @defer(label: \"a\") { f0 f1 f2 f3 } \
        ... @defer(label: \"b\") { f2 f3 f4 f5 } \
        ... @defer(label: \"c\") { f4 f5 f6 f7 } \
    } }";

    let req = request(siblings_plain, &root_bag);
    let (_, r) = measure_allocs(|| black_box(rt.block_on(execute(&on, req))));
    rows.push(("defer_shapes/siblings_8_plain", 1, r));

    let req = request(siblings_defer, &root_bag);
    let (_, r) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    rows.push(("defer_shapes/siblings_8", 1, r));

    let req = request(shared_dedup, &root_bag);
    let (_, r) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    rows.push(("defer_shapes/shared_dedup", 1, r));

    for depth in [1_usize, 4, 16] {
        let r_nested = root(0, depth);
        let mut selection = String::from("value");
        for _ in 1..depth {
            selection = format!("value ... @defer {{ next {{ {selection} }} }}");
        }
        let query = format!("{{ hello ... @defer {{ nested {{ {selection} }} }} }}");
        let req = request(&query, &r_nested);
        let (_, rep) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
        let label: &'static str = Box::leak(format!("nested_defer/{depth}").into_boxed_str());
        rows.push((label, 1, rep));
    }

    // 4. @stream per-item cost: plain vs sync vs async (100 and 1000 items)
    let root_1000 = root(1_000, 0);
    let plain_items = "{ items { id name } }";
    let sync_stream = "{ items @stream(initialCount: 0) { id name } }";

    let req = request(plain_items, &root_100);
    let (_, r_plain_100) = measure_allocs(|| black_box(rt.block_on(execute(&on, req))));
    let req = request(plain_items, &root_1000);
    let (_, r_plain_1000) = measure_allocs(|| black_box(rt.block_on(execute(&on, req))));
    rows.push(("stream_items/plain/1000 (per item)", 1_000, r_plain_1000));
    rows.push((
        "stream_items/plain/delta (1000-100)",
        900,
        minus(r_plain_1000, r_plain_100),
    ));

    let req = request(sync_stream, &root_100);
    let (_, sync_small) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    let req = request(sync_stream, &root_1000);
    let (_, sync_large) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    rows.push(("stream_items/sync/1000 (per item)", 1_000, sync_large));
    rows.push((
        "stream_items/sync/delta (1000-100)",
        900,
        minus(sync_large, sync_small),
    ));

    let async_small_q = "{ asyncItems(n: 100) @stream(initialCount: 0) { id name } }";
    let async_large_q = "{ asyncItems(n: 1000) @stream(initialCount: 0) { id name } }";
    let req = request(async_small_q, &empty);
    let (n, async_small) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    assert_eq!(n, 102);
    let req = request(async_large_q, &empty);
    let (n, async_large) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    assert_eq!(n, 1002);
    rows.push(("stream_items/async/1000 (per item)", 1_000, async_large));
    rows.push((
        "stream_items/async/delta (1000-100)",
        900,
        minus(async_large, async_small),
    ));

    // 5. Streamed objects with a dataloader-backed field (100 items)
    let req = dl_request("{ dlItems { id label } }", &root_dl_100);
    let (_, r) = measure_allocs(|| black_box(rt.block_on(execute(&on, req))));
    rows.push(("stream_dataloader/plain_100 (per item)", 100, r));

    let req = dl_request(
        "{ dlItems @stream(initialCount: 0) { id label } }",
        &root_dl_100,
    );
    let (_, r) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    rows.push(("stream_dataloader/sync_100 (per item)", 100, r));

    let req = dl_request(
        "{ asyncDlItems(n: 100) @stream(initialCount: 0) { id label } }",
        &empty,
    );
    let (_, r) = measure_allocs(|| black_box(rt.block_on(drain(&on, req))));
    rows.push(("stream_dataloader/async_100 (per item)", 100, r));

    println!("\n=== artemis-core incremental deterministic allocation report ===");
    print_alloc_table(&rows);

    println!("\n=== key deltas ===");
    println!(
        "  unused option_on - option_off:          {:>+6} allocs  {:>+8} B",
        delta(r_on.allocs, r_off.allocs),
        delta(r_on.bytes_allocated, r_off.bytes_allocated),
    );
    println!(
        "  unused execute_incremental - option_on: {:>+6} allocs  {:>+8} B",
        delta(r_exec_inc.allocs, r_on.allocs),
        delta(r_exec_inc.bytes_allocated, r_on.bytes_allocated),
    );
    println!(
        "  unused if_false - option_on:            {:>+6} allocs  {:>+8} B",
        delta(r_if_false.allocs, r_on.allocs),
        delta(r_if_false.bytes_allocated, r_on.bytes_allocated),
    );
    println!(
        "  incremental tax (defer_all - execute):  {:>+6} allocs  {:>+8} B",
        delta(r_defer_all.allocs, r_plain.allocs),
        delta(r_defer_all.bytes_allocated, r_plain.bytes_allocated),
    );
}
