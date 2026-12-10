#![allow(missing_docs)]

//! Criterion latency benchmarks for `artemis-test`: the in-process helpers'
//! overhead over calling `artemis-server` directly.
//!
//! Covers:
//! - `execute`: `Server::execute` vs `Tester::execute`, assertions and typed
//!   extraction on small (10 products) and large (500 products) responses.
//! - `assertions`: standalone assertion & extraction delta on pre-built small
//!   and large responses.
//! - `federation`: `_entities` across 1–1k representations (`SingleType` and
//!   `MixedTypes` from `artemis-bench`).
//! - `stream`: collecting 1 / 100 / 10k subscription events vs draining
//!   `Server::subscribe`.
//! - `incremental`: `TestStream::collect_incremental` vs draining
//!   `Server::execute_incremental`, plus `merge_incremental` directly on
//!   deferred groups, long `@stream` lists and nested paths.
//! - `block_on`: ready, briefly-pending (self-wake & cross-thread), deeply
//!   nested async and nested `block_on` futures.
//! - `decode`: `decode::response_from_json`.
//!
//! Run with:
//! `cargo bench -p artemis-test --bench overhead`

mod support;

use std::hint::black_box;

use artemis_bench::corpora::federation::{BATCH_SIZES, EntityMix};
use artemis_server::Request;
use artemis_test::{ExpectedError, Tester, block_on, merge_incremental, poll_once};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};

fn bench_execute(c: &mut Criterion) {
    let server = support::server();
    let tester = Tester::new(server.clone());
    let mut group = c.benchmark_group("execute");

    for (label, n, path) in [
        ("small_10", 10_i64, "products.9.stock"),
        ("large_500", 500_i64, "products.499.stock"),
    ] {
        group.bench_with_input(BenchmarkId::new("Server::execute", label), &n, |b, &n| {
            b.iter(|| {
                let r = block_on(server.execute(Request::new(support::QUERY).variable("n", n)));
                black_box(r)
            });
        });
        group.bench_with_input(BenchmarkId::new("Tester::execute", label), &n, |b, &n| {
            b.iter(|| {
                let r = block_on(tester.query(support::QUERY).variable("n", n).execute());
                black_box(r)
            });
        });
        group.bench_with_input(
            BenchmarkId::new("Tester::execute + assert_ok + get", label),
            &n,
            |b, &n| {
                b.iter(|| {
                    let r = block_on(tester.query(support::QUERY).variable("n", n).execute());
                    r.assert_ok();
                    black_box(r.get::<i64>(path))
                });
            },
        );
    }
    group.finish();
}

fn bench_assertions(c: &mut Criterion) {
    let tester = Tester::new(support::server());
    let small = tester
        .query(support::QUERY)
        .variable("n", 10)
        .execute_blocking();
    let large = tester
        .query(support::QUERY)
        .variable("n", 500)
        .execute_blocking();
    let small_data_json = small.data().to_json_string();
    let large_data_json = large.data().to_json_string();
    let small_json = small.to_json_string();
    let large_json = large.to_json_string();
    let err_resp = tester.execute_blocking(support::ERROR_QUERY);

    let mut group = c.benchmark_group("assertions");
    for (label, resp, idx, path, data_json, whole_json) in [
        (
            "small_10",
            &small,
            9usize,
            "products.9.stock",
            &small_data_json,
            &small_json,
        ),
        (
            "large_500",
            &large,
            499usize,
            "products.499.stock",
            &large_data_json,
            &large_json,
        ),
    ] {
        group.bench_function(BenchmarkId::new("direct_extract", label), |b| {
            b.iter(|| black_box(support::manual_extract_stock(resp.response(), idx)));
        });
        group.bench_function(BenchmarkId::new("TestResponse::get", label), |b| {
            b.iter(|| black_box(resp.get::<i64>(path)));
        });
        group.bench_function(BenchmarkId::new("TestResponse::get_ref", label), |b| {
            let sku_path = format!("products.{idx}.sku");
            b.iter(|| black_box(resp.get_ref::<&str>(&sku_path)));
        });
        group.bench_function(BenchmarkId::new("TestResponse::assert_ok", label), |b| {
            b.iter(|| black_box(resp.assert_ok()));
        });
        group.bench_function(BenchmarkId::new("TestResponse::assert_data", label), |b| {
            b.iter(|| black_box(resp.assert_data(data_json)));
        });
        group.bench_function(BenchmarkId::new("TestResponse::assert_json", label), |b| {
            b.iter(|| black_box(resp.assert_json(whole_json)));
        });
    }
    group.bench_function("TestResponse::assert_error", |b| {
        b.iter(|| {
            black_box(
                err_resp.assert_error(
                    ExpectedError::message("product missing")
                        .path("fail")
                        .code("NOT_FOUND"),
                ),
            )
        });
    });
    group.finish();
}

fn bench_federation(c: &mut Criterion) {
    let server = support::federation_server();
    let tester = Tester::new(server.clone());
    let mut group = c.benchmark_group("federation");

    for mix in [EntityMix::SingleType, EntityMix::MixedTypes] {
        for n in BATCH_SIZES {
            let id = format!("{}_{n}", mix.label());
            group.bench_function(BenchmarkId::new("direct_entities", &id), |b| {
                b.iter(|| {
                    let req = support::direct_entities_request(support::build_rep_values(n, mix));
                    let resp = block_on(server.execute(req));
                    assert_eq!(resp.errors.len(), 0);
                    black_box(resp)
                });
            });
            group.bench_function(BenchmarkId::new("Tester::entities", &id), |b| {
                b.iter(|| {
                    let reps = support::build_reps(n, mix);
                    let resp =
                        block_on(tester.entities(reps, support::ENTITIES_SELECTION).execute());
                    resp.assert_ok();
                    black_box(resp.entities().len())
                });
            });
        }
    }
    group.finish();
}

fn bench_stream(c: &mut Criterion) {
    let server = support::server();
    let tester = Tester::new(server.clone());
    let mut group = c.benchmark_group("stream");

    for n in [1_i64, 100, 10_000] {
        group.bench_with_input(
            BenchmarkId::new("Server::subscribe_drain", n),
            &n,
            |b, &n| {
                b.iter(|| {
                    block_on(async {
                        let mut s = server
                            .subscribe(Request::new(support::SUBSCRIPTION_QUERY).variable("to", n))
                            .await
                            .unwrap();
                        let mut out = Vec::new();
                        while let Some(r) = s.next().await {
                            out.push(r);
                        }
                        black_box(out)
                    })
                });
            },
        );
        group.bench_with_input(BenchmarkId::new("TestStream::collect", n), &n, |b, &n| {
            b.iter(|| {
                block_on(async {
                    let s = tester
                        .query(support::SUBSCRIPTION_QUERY)
                        .variable("to", n)
                        .subscribe()
                        .await
                        .unwrap();
                    black_box(s.collect().await)
                })
            });
        });
    }
    group.finish();
}

fn bench_incremental(c: &mut Criterion) {
    let server = support::server();
    let tester = Tester::new(server.clone());
    let mut group = c.benchmark_group("incremental");

    for (label, query) in [
        ("small_10", support::INCREMENTAL),
        ("large_200", support::INCREMENTAL_LARGE),
    ] {
        group.bench_function(
            BenchmarkId::new("Server::execute_incremental_drain", label),
            |b| {
                b.iter(|| {
                    block_on(async {
                        let mut s = server
                            .execute_incremental(Request::new(query))
                            .await
                            .unwrap();
                        let mut n = 0;
                        while let Some(r) = s.next().await {
                            n += black_box(r).errors.len() + 1;
                        }
                        n
                    })
                });
            },
        );
        group.bench_function(
            BenchmarkId::new("TestStream::collect_incremental", label),
            |b| {
                b.iter(|| {
                    block_on(async {
                        let s = tester.query(query).execute_incremental().await.unwrap();
                        black_box(s.collect_incremental().await)
                    })
                });
            },
        );
    }

    let deferred = support::deferred_payloads(100);
    let streamed = support::stream_payloads(500);
    let nested = support::nested_payloads(6, 16);

    group.bench_function("merge_incremental/deferred_100", |b| {
        b.iter(|| black_box(merge_incremental(black_box(&deferred)).unwrap()));
    });
    group.bench_function("merge_incremental/stream_500", |b| {
        b.iter(|| black_box(merge_incremental(black_box(&streamed)).unwrap()));
    });
    group.bench_function("merge_incremental/nested_d6_b16", |b| {
        b.iter(|| black_box(merge_incremental(black_box(&nested)).unwrap()));
    });
    group.finish();
}

fn bench_block_on(c: &mut Criterion) {
    let responder = support::CrossThreadWaker::spawn();
    let mut group = c.benchmark_group("block_on");

    group.bench_function("direct/poll_once_ready", |b| {
        b.iter(|| black_box(poll_once(std::future::ready(black_box(42usize)))));
    });
    group.bench_function("block_on/ready", |b| {
        b.iter(|| black_box(block_on(std::future::ready(black_box(42usize)))));
    });
    group.bench_function("direct/manual_self_wake_x5", |b| {
        b.iter(|| {
            black_box(support::manual_poll_loop(support::SelfWake {
                remaining: 5,
            }))
        });
    });
    group.bench_function("block_on/self_wake_x5", |b| {
        b.iter(|| black_box(block_on(support::SelfWake { remaining: 5 })));
    });
    group.bench_function("block_on/cross_thread_wake", |b| {
        b.iter(|| black_box(block_on(responder.future())));
    });
    group.bench_function("direct/manual_nested_async_32", |b| {
        b.iter(|| black_box(support::manual_poll_loop(support::nested_async(32))));
    });
    group.bench_function("block_on/nested_async_32", |b| {
        b.iter(|| black_box(block_on(support::nested_async(32))));
    });
    group.bench_function("block_on/nested_block_on_16", |b| {
        b.iter(|| black_box(support::nested_block_on(16)));
    });
    group.finish();
}

fn bench_decode(c: &mut Criterion) {
    let tester = Tester::new(support::server());
    let json = tester
        .query(support::QUERY)
        .variable("n", 100)
        .execute_blocking()
        .to_json_string();
    c.bench_function("decode/response_from_json (100 products)", |b| {
        b.iter(|| black_box(artemis_test::decode::response_from_json(black_box(&json)).unwrap()));
    });
}

criterion_group!(
    benches,
    bench_execute,
    bench_assertions,
    bench_federation,
    bench_stream,
    bench_incremental,
    bench_block_on,
    bench_decode
);
criterion_main!(benches);
