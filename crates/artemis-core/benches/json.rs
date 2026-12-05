#![allow(missing_docs)]

//! Criterion throughput benchmarks for the JSON decoder
//! (`artemis_core::json`), in MB/s of input, over the shared
//! `artemis_bench::corpora::json` texts: a small GraphQL-over-HTTP request
//! body, a large `variables` payload, string-heavy, number-heavy and deeply
//! nested input.
//!
//! Run with:
//! `cargo bench -p artemis-core --bench json`
//! (allocation counts: `cargo bench -p artemis-core --bench json_allocs`).

use std::hint::black_box;

use artemis_bench::corpora::json as corpus;
use artemis_core::json;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

/// The decoder workloads, shared with `json_allocs`.
fn workloads() -> Vec<(&'static str, String)> {
    vec![
        ("small_request", corpus::SMALL_REQUEST.to_owned()),
        ("large_variables_1k", corpus::large_variables(1000)),
        ("string_heavy_1k", corpus::string_heavy(1000)),
        ("number_heavy_10k", corpus::number_heavy(10_000)),
        ("deeply_nested_100x100", corpus::deeply_nested(100, 100)),
    ]
}

fn bench_decode(c: &mut Criterion) {
    let mut group = c.benchmark_group("json_decode");
    for (name, text) in workloads() {
        json::parse(&text).expect("valid corpus");
        group.throughput(Throughput::Bytes(text.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(name), &text, |b, text| {
            b.iter(|| black_box(json::parse_slice(black_box(text.as_bytes())).unwrap()));
        });
    }
    // The same small body read member by member, as a transport does:
    // no top-level object, no copies of the keys.
    let small = corpus::SMALL_REQUEST.as_bytes();
    group.throughput(Throughput::Bytes(small.len() as u64));
    group.bench_function("small_request_members", |b| {
        b.iter(|| {
            let mut kept = Vec::with_capacity(4);
            json::parse_object_members(black_box(small), |_, v| kept.push(v)).unwrap();
            black_box(kept)
        });
    });
    group.finish();
}

criterion_group!(benches, bench_decode);
criterion_main!(benches);
