#![allow(missing_docs)]

//! Criterion latency benchmarks for `artemis-test`: the helpers' overhead
//! over calling `artemis-server` directly.
//!
//! - `execute`: `Server::execute(Request)` vs `Tester::query(..).execute()`
//!   (request building through the wrapper), then with `assert_ok` and a
//!   typed `get` on the result.
//! - `incremental`: draining `Server::execute_incremental` vs
//!   `TestStream::collect_incremental` (collect, decode-free merge).
//! - `decode`: `decode::response_from_json` of a response's JSON (what the
//!   HTTP helpers add per response).
//!
//! Run with:
//! `cargo bench -p artemis-test --bench overhead`

mod support;

use std::hint::black_box;

use artemis_server::Request;
use artemis_test::{Tester, block_on};
use criterion::{Criterion, criterion_group, criterion_main};

fn bench_execute(c: &mut Criterion) {
    let server = support::server();
    let tester = Tester::new(server.clone());
    let mut group = c.benchmark_group("execute");
    group.bench_function("Server::execute", |b| {
        b.iter(|| {
            let r = block_on(server.execute(Request::new(support::QUERY).variable("n", 10)));
            black_box(r)
        });
    });
    group.bench_function("Tester::execute", |b| {
        b.iter(|| {
            let r = block_on(tester.query(support::QUERY).variable("n", 10).execute());
            black_box(r)
        });
    });
    group.bench_function("Tester::execute + assert_ok + get", |b| {
        b.iter(|| {
            let r = block_on(tester.query(support::QUERY).variable("n", 10).execute());
            r.assert_ok();
            black_box(r.get::<i64>("products.9.stock"))
        });
    });
    group.finish();
}

fn bench_incremental(c: &mut Criterion) {
    let server = support::server();
    let tester = Tester::new(server.clone());
    let mut group = c.benchmark_group("incremental");
    group.bench_function("Server::execute_incremental (drain)", |b| {
        b.iter(|| {
            block_on(async {
                let mut s = server
                    .execute_incremental(Request::new(support::INCREMENTAL))
                    .await
                    .unwrap();
                let mut n = 0;
                while let Some(r) = s.next().await {
                    n += black_box(r).errors.len() + 1;
                }
                n
            })
        });
    });
    group.bench_function("TestStream::collect_incremental", |b| {
        b.iter(|| {
            block_on(async {
                let s = tester
                    .query(support::INCREMENTAL)
                    .execute_incremental()
                    .await
                    .unwrap();
                black_box(s.collect_incremental().await)
            })
        });
    });
    group.finish();
}

fn bench_decode(c: &mut Criterion) {
    let tester = Tester::new(support::server());
    let json = tester
        .query(support::QUERY)
        .variable("n", 100)
        .execute_blocking()
        .json();
    c.bench_function("decode/response_from_json (100 products)", |b| {
        b.iter(|| black_box(artemis_test::decode::response_from_json(black_box(&json)).unwrap()));
    });
}

criterion_group!(benches, bench_execute, bench_incremental, bench_decode);
criterion_main!(benches);
