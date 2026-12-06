#![allow(missing_docs)]

//! Criterion benchmarks for incremental delivery through `Server`:
//!
//! - `server_unused/*` (the leading number): a query without `@defer` /
//!   `@stream` through `Server::execute` on a server built without and with
//!   `incremental_delivery(true)`, and through `Server::execute_incremental`
//!   (one payload).
//! - `server_defer/*`: `{ hello ... @defer { slow } }` merged by `execute`
//!   vs every payload of `execute_incremental`.
//! - `server_stream/N`: `@stream(initialCount: 0)` over a list-stream
//!   resolver of N items, every payload drained; throughput in items.
//!
//! Run with:
//! `cargo bench -p artemis-server --bench incremental`

use std::hint::black_box;

use artemis_server::{Request, Server, stream};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const SDL: &str = "type Query { hello: String! slow: String! numbers(n: Int!): [Int!]! }";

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
        .build()
        .expect("valid server")
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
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

fn bench_incremental(c: &mut Criterion) {
    let rt = rt();
    let off = server(false);
    let on = server(true);

    let mut group = c.benchmark_group("server_unused");
    group.bench_function("execute_option_off", |b| {
        b.iter(|| rt.block_on(off.execute(Request::new("{ hello slow }"))));
    });
    group.bench_function("execute_option_on", |b| {
        b.iter(|| rt.block_on(on.execute(Request::new("{ hello slow }"))));
    });
    group.bench_function("execute_incremental", |b| {
        b.iter(|| rt.block_on(drain(&on, "{ hello slow }")));
    });
    group.bench_function("if_false", |b| {
        b.iter(|| rt.block_on(drain(&on, "{ hello ... @defer(if: false) { slow } }")));
    });
    group.finish();

    let deferred = "{ hello ... @defer { slow } }";
    let mut group = c.benchmark_group("server_defer");
    group.bench_function("merged", |b| {
        b.iter(|| rt.block_on(on.execute(Request::new(deferred))));
    });
    group.bench_function("payloads", |b| {
        b.iter(|| rt.block_on(drain(&on, deferred)));
    });
    group.finish();

    let mut group = c.benchmark_group("server_stream");
    for n in [10_u64, 100, 1_000, 10_000] {
        group.throughput(Throughput::Elements(n));
        let query = format!("{{ numbers(n: {n}) @stream(initialCount: 0) }}");
        group.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, _| {
            b.iter(|| rt.block_on(drain(&on, &query)));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_incremental);
criterion_main!(benches);
