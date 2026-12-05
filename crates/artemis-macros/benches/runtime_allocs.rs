#![allow(missing_docs)]

//! Deterministic allocation counts for macro-generated registrations
//! against the same registrations written by hand (`benches/support`):
//! startup and one request per workload, then the per-operation delta.
//! The target is a zero delta everywhere.
//!
//! Run with: `cargo bench -p artemis-macros --bench runtime_allocs`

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
    black_box(support::hand_written(&store));
    black_box(support::macros(&store));
    let (_, hand) = measure_allocs(|| black_box(support::hand_written(&store)));
    let (_, macros) = measure_allocs(|| black_box(support::macros(&store)));
    rows.push(("startup (hand)".into(), 1, hand));
    rows.push(("startup (macros)".into(), 1, macros));
    deltas.push(("startup".into(), macros, hand));

    let hand_server = support::hand_written(&store);
    let macro_server = support::macros(&store);
    for w in Workload::all() {
        w.assert_equivalent(&rt, &hand_server, &macro_server);
        for _ in 0..3 {
            black_box(rt.block_on(hand_server.execute(w.request())));
            black_box(rt.block_on(macro_server.execute(w.request())));
        }
        let (_, hand) = measure_allocs(|| black_box(rt.block_on(hand_server.execute(w.request()))));
        let (_, macros) =
            measure_allocs(|| black_box(rt.block_on(macro_server.execute(w.request()))));
        rows.push((format!("{} (hand)", w.name), 1, hand));
        rows.push((format!("{} (macros)", w.name), 1, macros));
        deltas.push((w.name.to_owned(), macros, hand));
    }

    println!("\n=== artemis-macros deterministic allocation report ===");
    let table: Vec<(&str, u64, AllocReport)> =
        rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);

    println!("\n=== macro overhead: macros minus hand-written, per operation ===");
    println!(
        "{:<42} {:>12} {:>14} {:>12}",
        "Workload", "Δ allocs", "Δ bytes", "Δ peak live"
    );
    println!("{}", "-".repeat(84));
    for (name, macros, hand) in &deltas {
        println!(
            "{:<42} {:>12} {:>14} {:>12}",
            name,
            delta(macros.allocs, hand.allocs),
            delta(macros.bytes_allocated, hand.bytes_allocated),
            delta(macros.peak_live_bytes, hand.peak_live_bytes),
        );
    }
}
