//! Deterministic allocation-counting harness for incremental delivery through
//! `artemis-server` (`Server::execute_incremental` and `list_stream`).
//!
//! Run with:
//! `cargo bench -p artemis-server --bench incremental_allocs`

use std::collections::HashMap;
use std::hint::black_box;

use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};
use artemis_dataloader::{BatchLoader, DataLoader};
use artemis_server::{Error, Request, Server, Value, stream};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

const SDL: &str = r"
type Item { id: Int! label: String! }
type Query {
  hello: String!
  slow: String!
  numbers(n: Int!): [Int!]!
  items(n: Int!): [Item!]!
}
";

struct LabelLoader;

impl BatchLoader for LabelLoader {
    type Key = i64;
    type Value = String;
    type Error = String;

    fn load(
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

fn server(incremental: bool) -> Server {
    Server::builder()
        .sdl(SDL)
        .incremental_delivery(incremental)
        .query("hello", |_| Ok("world"))
        .query("slow", |_| Ok("later"))
        .list_stream("Query", "numbers", |ctx| {
            let n: i64 = ctx.arg("n")?;
            Ok(stream::iter(0..n))
        })
        .list_stream("Query", "items", |ctx| {
            let n: i64 = ctx.arg("n")?;
            Ok(stream::iter(
                (0..n).map(|i| Value::object([("id", Value::Int(i))])),
            ))
        })
        .resolver_async("Item", "label", |ctx| {
            let id = ctx
                .parent()
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let loader = ctx.loader::<LabelLoader>();
            async move {
                let v = loader?
                    .load(id)
                    .await
                    .map_err(Error::new)?
                    .unwrap_or_default();
                Ok(v)
            }
        })
        .loader(|| DataLoader::new(LabelLoader))
        .build()
        .expect("valid server")
}

async fn drain(server: &Server, query: &str) -> usize {
    match server.execute_incremental(Request::new(query)).await {
        Ok(mut payloads) => {
            let mut n = 0;
            while let Some(payload) = payloads.next().await {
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

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let off = server(false);
    let on = server(true);

    // Warm up.
    rt.block_on(off.execute(Request::new("{ hello slow }")));
    rt.block_on(drain(&on, "{ hello ... @defer { slow } }"));

    let mut rows: Vec<(&'static str, u64, AllocReport)> = Vec::new();

    let (_, r) =
        measure_allocs(|| black_box(rt.block_on(off.execute(Request::new("{ hello slow }")))));
    rows.push(("server_unused/execute_option_off", 1, r));

    let (_, r) =
        measure_allocs(|| black_box(rt.block_on(on.execute(Request::new("{ hello slow }")))));
    rows.push(("server_unused/execute_option_on", 1, r));

    let (_, r) = measure_allocs(|| black_box(rt.block_on(drain(&on, "{ hello slow }"))));
    rows.push(("server_unused/execute_incremental", 1, r));

    let (_, r) = measure_allocs(|| {
        black_box(rt.block_on(drain(&on, "{ hello ... @defer(if: false) { slow } }")))
    });
    rows.push(("server_unused/if_false", 1, r));

    let deferred = "{ hello ... @defer { slow } }";
    let (_, r) = measure_allocs(|| black_box(rt.block_on(on.execute(Request::new(deferred)))));
    rows.push(("server_defer/merged", 1, r));

    let (_, r) = measure_allocs(|| black_box(rt.block_on(drain(&on, deferred))));
    rows.push(("server_defer/payloads", 1, r));

    let (_, r_100) = measure_allocs(|| {
        black_box(rt.block_on(drain(&on, "{ numbers(n: 100) @stream(initialCount: 0) }")))
    });
    let (_, r_1000) = measure_allocs(|| {
        black_box(rt.block_on(drain(&on, "{ numbers(n: 1000) @stream(initialCount: 0) }")))
    });
    rows.push(("server_stream/1000 (per item)", 1_000, r_1000));
    rows.push(("server_stream/delta (1000-100)", 900, minus(r_1000, r_100)));

    let (_, r) = measure_allocs(|| {
        black_box(rt.block_on(on.execute(Request::new("{ items(n: 100) { id label } }"))))
    });
    rows.push(("server_stream_dl/plain_100 (per item)", 100, r));

    let (_, r) = measure_allocs(|| {
        black_box(rt.block_on(drain(
            &on,
            "{ items(n: 100) @stream(initialCount: 0) { id label } }",
        )))
    });
    rows.push(("server_stream_dl/stream_100 (per item)", 100, r));

    println!("\n=== artemis-server incremental deterministic allocation report ===");
    print_alloc_table(&rows);
}
