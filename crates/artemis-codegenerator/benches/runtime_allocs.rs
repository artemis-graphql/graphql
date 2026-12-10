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
    let mut typed_deltas: Vec<(String, AllocReport, AllocReport)> = Vec::new();

    // Warm up lazily initialised state outside the measurement.
    black_box(support::dynamic(&store));
    black_box(support::hand_typed(&store));
    black_box(support::generated(&store));
    let (_, dynamic) = measure_allocs(|| black_box(support::dynamic(&store)));
    let (_, hand_typed) = measure_allocs(|| black_box(support::hand_typed(&store)));
    let (_, generated) = measure_allocs(|| black_box(support::generated(&store)));
    rows.push(("startup (dynamic)".into(), 1, dynamic));
    rows.push(("startup (hand_typed)".into(), 1, hand_typed));
    rows.push(("startup (generated)".into(), 1, generated));
    deltas.push(("startup".into(), generated, dynamic));
    typed_deltas.push(("startup".into(), generated, hand_typed));

    let dynamic_server = support::dynamic(&store);
    let hand_typed_server = support::hand_typed(&store);
    let generated_server = support::generated(&store);
    for w in Workload::all() {
        w.assert_equivalent(&rt, &dynamic_server, &generated_server);
        w.assert_equivalent(&rt, &dynamic_server, &hand_typed_server);
        for _ in 0..3 {
            black_box(rt.block_on(w.run(&dynamic_server)));
            black_box(rt.block_on(w.run(&hand_typed_server)));
            black_box(rt.block_on(w.run(&generated_server)));
        }
        let (_, dynamic) = measure_allocs(|| black_box(rt.block_on(w.run(&dynamic_server))));
        let (_, hand_typed) = measure_allocs(|| black_box(rt.block_on(w.run(&hand_typed_server))));
        let (_, generated) = measure_allocs(|| black_box(rt.block_on(w.run(&generated_server))));
        rows.push((format!("{} (dynamic)", w.name), 1, dynamic));
        rows.push((format!("{} (hand_typed)", w.name), 1, hand_typed));
        rows.push((format!("{} (generated)", w.name), 1, generated));
        deltas.push((w.name.to_owned(), generated, dynamic));
        typed_deltas.push((w.name.to_owned(), generated, hand_typed));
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

    println!("\n=== generated minus hand_typed, per operation ===");
    println!(
        "{:<42} {:>12} {:>14} {:>12}",
        "Workload", "Δ allocs", "Δ bytes", "Δ peak live"
    );
    println!("{}", "-".repeat(84));
    for (name, generated, hand_typed) in &typed_deltas {
        println!(
            "{:<42} {:>12} {:>14} {:>12}",
            name,
            delta(generated.allocs, hand_typed.allocs),
            delta(generated.bytes_allocated, hand_typed.bytes_allocated),
            delta(generated.peak_live_bytes, hand_typed.peak_live_bytes),
        );
    }
}
