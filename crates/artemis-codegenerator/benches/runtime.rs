#![allow(missing_docs)]

//! Runtime cost of the generated resolver traits against the same
//! resolvers registered by hand with `artemis-server`'s dynamic API
//! (`benches/support`): one schema, one store, identical logic and the
//! same builder calls.
//!
//! - `startup/{dynamic,generated}`: SDL load, registration and
//!   verification
//! - `request/{dynamic,generated}`: per-request execution of each
//!   workload
//!
//! Run with: `cargo bench -p artemis-codegenerator --bench runtime`
//! (deterministic allocation counts: `--bench runtime_allocs`).

mod support;

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use support::{Store, Workload};

fn bench_startup(c: &mut Criterion) {
    let store = Store::new(200);
    let mut group = c.benchmark_group("startup");
    group.bench_function("dynamic", |b| {
        b.iter(|| black_box(support::dynamic(&store)));
    });
    group.bench_function("hand_typed", |b| {
        b.iter(|| black_box(support::hand_typed(&store)));
    });
    group.bench_function("generated", |b| {
        b.iter(|| black_box(support::generated(&store)));
    });
    group.finish();
}

fn bench_requests(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let store = Store::new(200);
    let dynamic = support::dynamic(&store);
    let hand_typed = support::hand_typed(&store);
    let generated = support::generated(&store);
    let mut group = c.benchmark_group("request");
    for w in Workload::all() {
        w.assert_equivalent(&rt, &dynamic, &generated);
        w.assert_equivalent(&rt, &dynamic, &hand_typed);
        group.bench_with_input(BenchmarkId::new("dynamic", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run(&dynamic).await) }));
        });
        group.bench_with_input(BenchmarkId::new("hand_typed", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run(&hand_typed).await) }));
        });
        group.bench_with_input(BenchmarkId::new("generated", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run(&generated).await) }));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_startup, bench_requests);
criterion_main!(benches);
