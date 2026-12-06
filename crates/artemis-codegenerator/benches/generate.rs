#![allow(missing_docs)]

//! Generation latency: SDL to Rust source (`Generator::render`: parse,
//! build the model, plan and emit) for the benchmark corpora.
//!
//! - `small`: `SMALL_SDL` (~2 KB, 15 types)
//! - `medium`: `medium_sdl()` (~35 KB, 25 domain modules, ~150 types)
//! - `large`: `large_sdl()` (~215 KB, 150 domain modules, ~900 types)
//!
//! Run with: `cargo bench -p artemis-codegenerator --bench generate`
//! (deterministic allocation counts: `--bench generate_allocs`).

mod corpus;

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};

fn bench_generate(c: &mut Criterion) {
    let mut group = c.benchmark_group("generate");
    for (name, generator) in corpus::all() {
        group.bench_function(name, |b| {
            b.iter(|| black_box(generator.render().unwrap()));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_generate);
criterion_main!(benches);
