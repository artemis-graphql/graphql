#![allow(missing_docs)]

//! Criterion latency benchmarks for `artemis-server`.
//!
//! Workloads follow `plan.md` and are each measured twice — through the
//! server and through hand-wired `artemis-core` / `artemis-federation` on
//! the same SDL and resolver logic — so the difference is the framework's
//! abstraction tax:
//!
//! - `startup/{server,core}`: SDL load, resolver registration and (server
//!   only) verification, for a plain schema, the compatibility `products`
//!   subgraph, and the generated medium SDL
//! - `request/{server,core}`: per-request execution with context and DI,
//!   dynamic resolver dispatch, per-request dataloaders, custom scalars,
//!   error mapping, and `_entities`
//!
//! Run with:
//! `cargo bench -p artemis-server --bench server`
//! (compare runs with `--save-baseline <name>` / `--baseline <name>`).

mod support;

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use support::{Startup, Workload};

fn bench_startup(c: &mut Criterion) {
    let mut group = c.benchmark_group("startup");
    group.sample_size(20);
    for w in Startup::all() {
        group.throughput(Throughput::Bytes(w.sdl.len() as u64));
        group.bench_with_input(BenchmarkId::new("server", w.name), &w, |b, w| {
            b.iter(|| black_box(w.server()));
        });
        group.bench_with_input(BenchmarkId::new("core", w.name), &w, |b, w| {
            b.iter(|| black_box(w.core()));
        });
    }
    group.finish();
}

fn bench_requests(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut group = c.benchmark_group("request");
    for w in Workload::all() {
        w.assert_equivalent(&rt);
        group.throughput(Throughput::Elements(w.fields));
        group.bench_with_input(BenchmarkId::new("server", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run_server().await) }));
        });
        group.bench_with_input(BenchmarkId::new("core", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run_core().await) }));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_startup, bench_requests);
criterion_main!(benches);
