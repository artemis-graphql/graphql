#![allow(missing_docs)]

//! Criterion throughput benchmarks for `artemis_core::sha256` and
//! `parse_sha256_hex` / `encode_sha256_hex`.
//!
//! Run with:
//! `cargo bench -p artemis-core --bench sha256`

use std::hint::black_box;

use artemis_core::{encode_sha256_hex, parse_sha256_hex, sha256, sha256_hex};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

fn make_input(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i.wrapping_mul(31).wrapping_add(7)) & 0xff).expect("masked to u8"))
        .collect()
}

fn bench_sha256(c: &mut Criterion) {
    let mut group = c.benchmark_group("sha256");
    for (name, len) in [
        ("64B", 64usize),
        ("256B", 256),
        ("1KiB", 1024),
        ("4KiB", 4 * 1024),
        ("64KiB", 64 * 1024),
    ] {
        let input = make_input(len);
        group.throughput(Throughput::Bytes(len as u64));
        group.bench_with_input(BenchmarkId::from_parameter(name), &input, |b, data| {
            b.iter(|| black_box(sha256(black_box(data))));
        });
    }
    group.finish();

    let mut hex_group = c.benchmark_group("sha256_hex");
    let query = make_input(256);
    let digest = sha256(&query);
    let hex = encode_sha256_hex(&digest);

    hex_group.throughput(Throughput::Bytes(query.len() as u64));
    hex_group.bench_function("sha256_hex_256B", |b| {
        b.iter(|| black_box(sha256_hex(black_box(&query))));
    });

    hex_group.throughput(Throughput::Bytes(32));
    hex_group.bench_function("encode_sha256_hex", |b| {
        b.iter(|| black_box(encode_sha256_hex(black_box(&digest))));
    });

    hex_group.throughput(Throughput::Bytes(64));
    hex_group.bench_function("parse_sha256_hex", |b| {
        b.iter(|| black_box(parse_sha256_hex(black_box(&hex))));
    });
    hex_group.finish();
}

criterion_group!(benches, bench_sha256);
criterion_main!(benches);
