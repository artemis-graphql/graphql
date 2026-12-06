//! Deterministic allocation counts for the JSON decoder
//! (`artemis_core::json`) over the same corpora as `benches/json.rs`.
//!
//! Run with:
//! `cargo bench -p artemis-core --bench json_allocs`

use std::hint::black_box;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_bench::corpora::json as corpus;
use artemis_core::json;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn main() {
    let workloads = [
        ("small_request", corpus::SMALL_REQUEST.to_owned()),
        ("large_variables_1k", corpus::large_variables(1000)),
        ("string_heavy_1k", corpus::string_heavy(1000)),
        ("number_heavy_10k", corpus::number_heavy(10_000)),
        ("deeply_nested_100x100", corpus::deeply_nested(100, 100)),
    ];
    let mut rows = Vec::new();
    for (name, text) in &workloads {
        json::parse(text).expect("valid corpus");
        let (_, report) =
            measure_allocs(|| black_box(json::parse_slice(black_box(text.as_bytes())).unwrap()));
        rows.push((format!("{name} ({} bytes)", text.len()), report));
    }
    let small = corpus::SMALL_REQUEST.as_bytes();
    let (_, report) = measure_allocs(|| {
        let mut kept = Vec::with_capacity(4);
        json::parse_object_members(black_box(small), |_, v| kept.push(v)).unwrap();
        black_box(kept)
    });
    rows.push((
        format!("small_request, members ({} bytes)", small.len()),
        report,
    ));
    println!("\n=== artemis-core JSON decoder: allocations per document ===");
    let table: Vec<_> = rows.iter().map(|(n, r)| (n.as_str(), 1, *r)).collect();
    print_alloc_table(&table);
}
