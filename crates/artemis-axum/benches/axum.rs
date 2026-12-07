#![allow(missing_docs)]

//! Criterion latency benchmarks for `artemis-axum`: in-process
//! `tower::Service` calls versus calling `artemis-server` directly on the
//! same request (see `benches/support`). Per workload:
//!
//! - `direct`: `Server::execute` on the equivalent request
//! - `direct_encoded`: the same plus JSON encoding of the response
//! - `service`: the whole HTTP request through the `GraphQL` service
//!
//! - `harness`: only the bench's own share of `service` (building the HTTP
//!   request and collecting a response body), which a real server's HTTP
//!   stack pays too
//!
//! `service - direct` is the transport/JSON tax; `service - direct_encoded`
//! isolates HTTP decoding, negotiation and response building, and
//! `service - direct_encoded - harness` the transport's own part of it.
//!
//! Run with:
//! `cargo bench -p artemis-axum --bench axum`
//! (compare runs with `--save-baseline <name>` / `--baseline <name>`).

mod support;

use std::hint::black_box;

use artemis_axum::GraphQL;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use support::{PersistedHttpWorkload, Workload};

fn bench_requests(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let service = GraphQL::new(support::server());
    let server = service.server().clone();
    let mut group = c.benchmark_group("request");
    for w in Workload::all() {
        w.assert_equivalent(&rt, &service);
        group.throughput(Throughput::Elements(1));
        if !w.rejected_before_execution() {
            group.bench_with_input(BenchmarkId::new("direct", w.name), &w, |b, w| {
                b.iter(|| rt.block_on(async { black_box(w.run_direct(&server).await) }));
            });
            group.bench_with_input(BenchmarkId::new("direct_encoded", w.name), &w, |b, w| {
                b.iter(|| rt.block_on(async { black_box(w.run_direct_encoded(&server).await) }));
            });
        }
        group.bench_with_input(BenchmarkId::new("service", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run_service(&service).await) }));
        });
        group.bench_with_input(BenchmarkId::new("harness", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run_harness_only().await) }));
        });
    }
    group.finish();
}

fn bench_persisted(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut group = c.benchmark_group("persisted");
    for w in PersistedHttpWorkload::all(&rt) {
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(BenchmarkId::new("service", w.name), &w, |b, w| {
            b.iter(|| rt.block_on(async { black_box(w.run_service().await) }));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_requests, bench_persisted);
criterion_main!(benches);
