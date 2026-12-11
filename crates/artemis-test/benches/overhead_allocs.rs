//! Deterministic allocation-counting harness for `artemis-test`: what the
//! in-process helpers allocate on top of calling `artemis-server` directly.
//!
//! Run with:
//! `cargo bench -p artemis-test --bench overhead_allocs`

mod support;

use std::hint::black_box;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_bench::corpora::federation::{BATCH_SIZES, EntityMix};
use artemis_server::Request;
use artemis_test::{ExpectedError, Tester, block_on, merge_incremental, poll_once};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

#[allow(clippy::too_many_lines)]
fn main() {
    let server = support::server();
    let tester = Tester::new(server.clone());
    let fed_server = support::federation_server();
    let fed_tester = Tester::new(fed_server.clone());

    // Warm up (lazy statics, plan caches).
    for _ in 0..2 {
        block_on(server.execute(Request::new(support::QUERY).variable("n", 10)));
        block_on(tester.query(support::QUERY).variable("n", 10).execute());
        block_on(server.execute(Request::new(support::QUERY).variable("n", 500)));
        let req =
            support::direct_entities_request(support::build_rep_values(1, EntityMix::SingleType));
        block_on(fed_server.execute(req));
        block_on(
            fed_tester
                .entities(
                    support::build_reps(1, EntityMix::SingleType),
                    support::ENTITIES_SELECTION,
                )
                .execute(),
        );
        let _ =
            block_on(server.subscribe(Request::new(support::SUBSCRIPTION_QUERY).variable("to", 1)));
    }

    let mut rows: Vec<(String, u64, _)> = Vec::new();

    // --- 1. Execute + assertions + typed extraction (small & large) ---
    for (label, n, path) in [
        ("small_10", 10_i64, "products.9.stock"),
        ("large_500", 500_i64, "products.499.stock"),
    ] {
        let (_, r) = measure_allocs(|| {
            black_box(block_on(
                server.execute(Request::new(support::QUERY).variable("n", n)),
            ))
        });
        rows.push((format!("Server::execute ({label})"), 1, r));
        let (_, r) = measure_allocs(|| {
            black_box(block_on(
                tester.query(support::QUERY).variable("n", n).execute(),
            ))
        });
        rows.push((format!("Tester::execute ({label})"), 1, r));
        let (_, r) = measure_allocs(|| {
            let response = block_on(tester.query(support::QUERY).variable("n", n).execute());
            response.assert_ok();
            black_box(response.get::<i64>(path))
        });
        rows.push((format!("Tester::execute+ok+get ({label})"), 1, r));
    }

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

    for (label, resp, idx, path, sku_path, data_json, whole_json) in [
        (
            "small_10",
            &small,
            9usize,
            "products.9.stock",
            "products.9.sku",
            &small_data_json,
            &small_json,
        ),
        (
            "large_500",
            &large,
            499usize,
            "products.499.stock",
            "products.499.sku",
            &large_data_json,
            &large_json,
        ),
    ] {
        let (_, r) =
            measure_allocs(|| black_box(support::manual_extract_stock(resp.response(), idx)));
        rows.push((format!("direct extract ({label})"), 1, r));
        let (_, r) = measure_allocs(|| black_box(resp.get::<i64>(path)));
        rows.push((format!("TestResponse::get ({label})"), 1, r));
        let (_, r) = measure_allocs(|| black_box(resp.get_ref::<&str>(sku_path)));
        rows.push((format!("TestResponse::get_ref ({label})"), 1, r));
        let (_, r) = measure_allocs(|| black_box(resp.assert_ok()));
        rows.push((format!("TestResponse::assert_ok ({label})"), 1, r));
        let (_, r) = measure_allocs(|| black_box(resp.assert_data(data_json)));
        rows.push((format!("TestResponse::assert_data ({label})"), 1, r));
        let (_, r) = measure_allocs(|| black_box(resp.assert_json(whole_json)));
        rows.push((format!("TestResponse::assert_json ({label})"), 1, r));
    }
    let (_, r) = measure_allocs(|| {
        black_box(
            err_resp.assert_error(
                ExpectedError::message("product missing")
                    .path("fail")
                    .code("NOT_FOUND"),
            ),
        )
    });
    rows.push(("TestResponse::assert_error".to_owned(), 1, r));

    // --- 2. Federation `_entities` helpers (1..1000) ---
    for mix in [EntityMix::SingleType, EntityMix::MixedTypes] {
        for n in BATCH_SIZES {
            let (_, r) = measure_allocs(|| {
                let req = support::direct_entities_request(support::build_rep_values(n, mix));
                let resp = block_on(fed_server.execute(req));
                assert_eq!(resp.errors.len(), 0);
                black_box(resp)
            });
            rows.push((
                format!("direct _entities {} x{n}", mix.label()),
                n as u64,
                r,
            ));

            let (_, r) = measure_allocs(|| {
                let reps = support::build_reps(n, mix);
                let resp = block_on(
                    fed_tester
                        .entities(reps, support::ENTITIES_SELECTION)
                        .execute(),
                );
                resp.assert_ok();
                black_box(resp.entities().len())
            });
            rows.push((
                format!("Tester::entities {} x{n}", mix.label()),
                n as u64,
                r,
            ));
        }
    }

    // --- 3. Subscription stream collection (1 / 100 / 10k) ---
    for n in [1_i64, 100, 10_000] {
        let (_, r) = measure_allocs(|| {
            block_on(async {
                let mut s = server
                    .subscribe(Request::new(support::SUBSCRIPTION_QUERY).variable("to", n))
                    .await
                    .unwrap();
                let mut out = Vec::new();
                while let Some(item) = s.next().await {
                    out.push(item);
                }
                black_box(out)
            })
        });
        rows.push((format!("Server::subscribe drain x{n}"), n.unsigned_abs(), r));

        let (_, r) = measure_allocs(|| {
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
        rows.push((format!("TestStream::collect x{n}"), n.unsigned_abs(), r));
    }

    // --- 4. Incremental delivery & merge_incremental ---
    for (label, query) in [
        ("small_10", support::INCREMENTAL),
        ("large_200", support::INCREMENTAL_LARGE),
    ] {
        let ((), r) = measure_allocs(|| {
            block_on(async {
                let mut s = server
                    .execute_incremental(Request::new(query))
                    .await
                    .unwrap();
                while let Some(p) = s.next().await {
                    black_box(p);
                }
            });
        });
        rows.push((format!("Server::execute_incremental ({label})"), 1, r));

        let (_, r) = measure_allocs(|| {
            block_on(async {
                let s = tester.query(query).execute_incremental().await.unwrap();
                black_box(s.collect_incremental().await)
            })
        });
        rows.push((format!("TestStream::collect_inc ({label})"), 1, r));
    }

    let deferred = support::deferred_payloads(100);
    let streamed = support::stream_payloads(500);
    let nested = support::nested_payloads(6, 16);

    let (_, r) = measure_allocs(|| black_box(merge_incremental(&deferred).unwrap()));
    rows.push(("merge_incremental deferred x100".to_owned(), 100, r));
    let (_, r) = measure_allocs(|| black_box(merge_incremental(&streamed).unwrap()));
    rows.push(("merge_incremental stream x500".to_owned(), 500, r));
    let (_, r) = measure_allocs(|| black_box(merge_incremental(&nested).unwrap()));
    rows.push((
        "merge_incremental nested d6 b16".to_owned(),
        nested.len() as u64,
        r,
    ));

    // --- 5. block_on ---
    let responder = support::CrossThreadWaker::spawn();
    let ((), r) = measure_allocs(|| {
        for _ in 0..100 {
            black_box(poll_once(std::future::ready(42usize)));
        }
    });
    rows.push(("direct poll_once ready".to_owned(), 100, r));
    let ((), r) = measure_allocs(|| {
        for _ in 0..100 {
            black_box(block_on(std::future::ready(42usize)));
        }
    });
    rows.push(("block_on ready".to_owned(), 100, r));
    let ((), r) = measure_allocs(|| {
        for _ in 0..100 {
            black_box(support::manual_poll_loop(support::SelfWake {
                remaining: 5,
            }));
        }
    });
    rows.push(("direct manual self_wake x5".to_owned(), 100, r));
    let ((), r) = measure_allocs(|| {
        for _ in 0..100 {
            black_box(block_on(support::SelfWake { remaining: 5 }));
        }
    });
    rows.push(("block_on self_wake x5".to_owned(), 100, r));
    let ((), r) = measure_allocs(|| {
        for _ in 0..100 {
            black_box(block_on(responder.future()));
        }
    });
    rows.push(("block_on cross_thread_wake".to_owned(), 100, r));
    let (_, r) = measure_allocs(|| black_box(support::manual_poll_loop(support::nested_async(32))));
    rows.push(("direct manual nested_async d32".to_owned(), 1, r));
    let (_, r) = measure_allocs(|| black_box(block_on(support::nested_async(32))));
    rows.push(("block_on nested_async d32".to_owned(), 1, r));
    let (_, r) = measure_allocs(|| black_box(support::nested_block_on(16)));
    rows.push(("block_on nested_block_on d16".to_owned(), 16, r));

    // --- 6. JSON response decode ---
    let json = tester
        .query(support::QUERY)
        .variable("n", 100)
        .execute_blocking()
        .to_json_string();
    let (_, r) =
        measure_allocs(|| black_box(artemis_test::decode::response_from_json(&json).unwrap()));
    rows.push(("decode::response_from_json (100)".to_owned(), 1, r));

    println!("\n=== artemis-test deterministic allocation report ===");
    let table: Vec<_> = rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);
}
