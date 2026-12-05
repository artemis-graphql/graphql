#![allow(missing_docs)]

//! Deterministic allocation counts and peak live heap of generation
//! (`Generator::render`) for the benchmark corpora, with the output size.
//!
//! Run with: `cargo bench -p artemis-codegenerator --bench generate_allocs`

mod corpus;

use std::hint::black_box;

use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn main() {
    let mut rows: Vec<(String, u64, AllocReport)> = Vec::new();
    let mut sizes = Vec::new();
    for (name, generator) in corpus::all() {
        // Warm up lazily initialised state outside the measurement.
        black_box(generator.render().unwrap());
        let (code, report) = measure_allocs(|| black_box(generator.render().unwrap()));
        sizes.push((name, code.len(), code.lines().count()));
        rows.push((name.to_owned(), 1, report));
    }
    println!("\n=== artemis-codegenerator generation allocation report ===");
    let table: Vec<(&str, u64, AllocReport)> =
        rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);
    println!("\n{:<12} {:>12} {:>10}", "Corpus", "Output bytes", "Lines");
    for (name, bytes, lines) in sizes {
        println!("{name:<12} {bytes:>12} {lines:>10}");
    }
}
