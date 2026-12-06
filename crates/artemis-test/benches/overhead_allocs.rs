//! Deterministic allocation-counting harness for `artemis-test`: what the
//! helpers allocate on top of calling `artemis-server` directly.
//!
//! Run with:
//! `cargo bench -p artemis-test --bench overhead_allocs`

mod support;

use std::hint::black_box;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_server::Request;
use artemis_test::{Tester, block_on};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn main() {
    let server = support::server();
    let tester = Tester::new(server.clone());
    // Warm up (lazy statics, first-use caches).
    for _ in 0..2 {
        block_on(server.execute(Request::new(support::QUERY).variable("n", 10)));
        block_on(tester.query(support::QUERY).variable("n", 10).execute());
    }

    let mut rows = Vec::new();
    let (_, r) = measure_allocs(|| {
        black_box(block_on(
            server.execute(Request::new(support::QUERY).variable("n", 10)),
        ))
    });
    rows.push(("Server::execute", 1, r));
    let (_, r) = measure_allocs(|| {
        black_box(block_on(
            tester.query(support::QUERY).variable("n", 10).execute(),
        ))
    });
    rows.push(("Tester::execute", 1, r));
    let (_, r) = measure_allocs(|| {
        let response = block_on(tester.query(support::QUERY).variable("n", 10).execute());
        response.assert_ok();
        black_box(response.get::<i64>("products.9.stock"))
    });
    rows.push(("Tester::execute + assert_ok + get", 1, r));

    let ((), r) = measure_allocs(|| {
        block_on(async {
            let mut s = server
                .execute_incremental(Request::new(support::INCREMENTAL))
                .await
                .unwrap();
            while let Some(p) = s.next().await {
                black_box(p);
            }
        });
    });
    rows.push(("Server::execute_incremental (drain)", 1, r));
    let (_, r) = measure_allocs(|| {
        block_on(async {
            let s = tester
                .query(support::INCREMENTAL)
                .execute_incremental()
                .await
                .unwrap();
            black_box(s.collect_incremental().await)
        })
    });
    rows.push(("TestStream::collect_incremental", 1, r));

    let json = tester
        .query(support::QUERY)
        .variable("n", 100)
        .execute_blocking()
        .json();
    let (_, r) =
        measure_allocs(|| black_box(artemis_test::decode::response_from_json(&json).unwrap()));
    rows.push(("decode::response_from_json (100 products)", 1, r));

    println!("\n=== artemis-test deterministic allocation report ===");
    print_alloc_table(&rows);
}
