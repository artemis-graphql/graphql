//! Deterministic allocation-counting harness for `artemis-axum`.
//!
//! For each workload (see `benches/support`), reports allocation counts and
//! bytes for one request through the in-process `GraphQL` service, through
//! `artemis-server` directly, and directly plus JSON encoding, then the
//! per-request transport/JSON delta, also net of the harness's own share
//! (building the HTTP request and collecting the response body, which a
//! real server's HTTP stack pays too).
//!
//! Run with:
//! `cargo bench -p artemis-axum --bench allocs`

mod support;

use std::hint::black_box;

use artemis_axum::GraphQL;
use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};
use support::{PersistedHttpWorkload, Workload};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

#[allow(clippy::cast_possible_wrap)]
fn delta(a: u64, b: u64) -> i64 {
    a as i64 - b as i64
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let service = GraphQL::new(support::server());
    let server = service.server().clone();

    let mut rows: Vec<(String, AllocReport)> = Vec::new();
    let mut deltas: Vec<(String, AllocReport, Option<AllocReport>, AllocReport)> = Vec::new();

    for w in Workload::all() {
        w.assert_equivalent(&rt, &service);
        for _ in 0..3 {
            rt.block_on(w.run_service(&service));
            rt.block_on(w.run_direct(&server));
        }
        let (_, via_service) =
            measure_allocs(|| rt.block_on(async { black_box(w.run_service(&service).await) }));
        let (_, harness) =
            measure_allocs(|| rt.block_on(async { black_box(w.run_harness_only().await) }));
        let direct = if w.rejected_before_execution() {
            None
        } else {
            let (_, direct) =
                measure_allocs(|| rt.block_on(async { black_box(w.run_direct(&server).await) }));
            let (_, encoded) = measure_allocs(|| {
                rt.block_on(async { black_box(w.run_direct_encoded(&server).await) })
            });
            rows.push((format!("{} (direct)", w.name), direct));
            rows.push((format!("{} (direct+encode)", w.name), encoded));
            Some(direct)
        };
        rows.push((format!("{} (service)", w.name), via_service));
        deltas.push((w.name.to_owned(), via_service, direct, harness));
    }

    println!("\n=== artemis-axum deterministic allocation report ===");
    let table: Vec<(&str, u64, AllocReport)> =
        rows.iter().map(|(n, r)| (n.as_str(), 1, *r)).collect();
    print_alloc_table(&table);

    println!("\n=== transport/JSON tax: service minus direct, per request ===");
    println!(
        "{:<42} {:>10} {:>12} {:>12} {:>14} {:>14}",
        "Workload", "Δ allocs", "Δ bytes", "Δ peak live", "net Δ allocs", "net Δ bytes"
    );
    println!("{}", "-".repeat(110));
    for (name, via_service, direct, harness) in &deltas {
        match direct {
            Some(direct) => println!(
                "{:<42} {:>10} {:>12} {:>12} {:>14} {:>14}",
                name,
                delta(via_service.allocs, direct.allocs),
                delta(via_service.bytes_allocated, direct.bytes_allocated),
                delta(via_service.peak_live_bytes, direct.peak_live_bytes),
                delta(via_service.allocs, direct.allocs + harness.allocs),
                delta(
                    via_service.bytes_allocated,
                    direct.bytes_allocated + harness.bytes_allocated
                ),
            ),
            None => println!(
                "{:<42} {:>10} {:>12} {:>12} {:>14} {:>14}   (rejected before execution: absolute)",
                name,
                via_service.allocs,
                via_service.bytes_allocated,
                via_service.peak_live_bytes,
                delta(via_service.allocs, harness.allocs),
                delta(via_service.bytes_allocated, harness.bytes_allocated),
            ),
        }
    }
    println!(
        "\n(net = minus the harness's own request building and body collection: {} allocs for a POST)",
        deltas
            .first()
            .map_or(0, |(_, _, _, harness)| harness.allocs)
    );

    let mut persisted_rows: Vec<(String, AllocReport)> = Vec::new();
    for w in PersistedHttpWorkload::all(&rt) {
        for _ in 0..3 {
            rt.block_on(w.run_service());
        }
        let (_, rep) = measure_allocs(|| rt.block_on(async { black_box(w.run_service().await) }));
        persisted_rows.push((format!("{} (service)", w.name), rep));
    }
    println!("\n=== persisted operations HTTP allocation report ===");
    let persisted_table: Vec<(&str, u64, AllocReport)> = persisted_rows
        .iter()
        .map(|(n, r)| (n.as_str(), 1, *r))
        .collect();
    print_alloc_table(&persisted_table);
}
