#![allow(missing_docs)]

//! Deterministic allocation counts for the generated resolver traits
//! against the same resolvers registered by hand (`benches/support`):
//! startup and one request per workload, then the per-operation delta
//! (generated minus dynamic).
//!
//! Run with: `cargo bench -p artemis-codegenerator --bench runtime_allocs`

mod support;

use std::hint::black_box;

use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};
use support::{Store, Workload};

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
    let store = Store::new(200);

    let mut rows: Vec<(String, u64, AllocReport)> = Vec::new();
    let mut deltas: Vec<(String, AllocReport, AllocReport)> = Vec::new();

    // Warm up lazily initialised state outside the measurement.
    black_box(support::dynamic(&store));
    black_box(support::generated(&store));
    let (_, dynamic) = measure_allocs(|| black_box(support::dynamic(&store)));
    let (_, generated) = measure_allocs(|| black_box(support::generated(&store)));
    rows.push(("startup (dynamic)".into(), 1, dynamic));
    rows.push(("startup (generated)".into(), 1, generated));
    deltas.push(("startup".into(), generated, dynamic));

    let dynamic_server = support::dynamic(&store);
    let generated_server = support::generated(&store);
    for w in Workload::all() {
        w.assert_equivalent(&rt, &dynamic_server, &generated_server);
        for _ in 0..3 {
            black_box(rt.block_on(dynamic_server.execute(w.request())));
            black_box(rt.block_on(generated_server.execute(w.request())));
        }
        let (_, dynamic) =
            measure_allocs(|| black_box(rt.block_on(dynamic_server.execute(w.request()))));
        let (_, generated) =
            measure_allocs(|| black_box(rt.block_on(generated_server.execute(w.request()))));
        rows.push((format!("{} (dynamic)", w.name), 1, dynamic));
        rows.push((format!("{} (generated)", w.name), 1, generated));
        deltas.push((w.name.to_owned(), generated, dynamic));
    }

    println!("\n=== artemis-codegenerator runtime allocation report ===");
    let table: Vec<(&str, u64, AllocReport)> =
        rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);

    println!("\n=== generated minus dynamic, per operation ===");
    println!(
        "{:<42} {:>12} {:>14} {:>12}",
        "Workload", "Δ allocs", "Δ bytes", "Δ peak live"
    );
    println!("{}", "-".repeat(84));
    for (name, generated, dynamic) in &deltas {
        println!(
            "{:<42} {:>12} {:>14} {:>12}",
            name,
            delta(generated.allocs, dynamic.allocs),
            delta(generated.bytes_allocated, dynamic.bytes_allocated),
            delta(generated.peak_live_bytes, dynamic.peak_live_bytes),
        );
    }
}
