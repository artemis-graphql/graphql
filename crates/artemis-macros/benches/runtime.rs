#![allow(missing_docs)]

//! Runtime cost of macro-generated registrations against the same
//! registrations written by hand (`benches/support`): one schema, one
//! store, identical resolver logic. The macros only generate the builder
//! calls a user would write, so both sides should measure the same.
//!
//! - `startup/{hand,macros}`: SDL load, registration and verification
//! - `request/{hand,macros}`: per-request execution of each workload
//!
//! Run with: `cargo bench -p artemis-macros --bench runtime`
//! (deterministic allocation counts: `--bench runtime_allocs`).

mod support;

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use support::{Store, Workload};

fn bench_startup(c: &mut Criterion) {
    let store = Store::new(200);
    let mut group = c.benchmark_group("startup");
    group.bench_function("hand", |b| {
        b.iter(|| black_box(support::hand_written(&store)));
    });
    group.bench_function("macros", |b| {
        b.iter(|| black_box(support::macros(&store)));
    });
    group.finish();
}

fn bench_requests(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let store = Store::new(200);
    let hand = support::hand_written(&store);
    let macros = support::macros(&store);
    let mut group = c.benchmark_group("request");
    for w in Workload::all() {
        w.assert_equivalent(&rt, &hand, &macros);
        group.bench_with_input(BenchmarkId::new("hand", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(hand.execute(w.request()).await) }));
        });
        group.bench_with_input(BenchmarkId::new("macros", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(macros.execute(w.request()).await) }));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_startup, bench_requests);
criterion_main!(benches);
