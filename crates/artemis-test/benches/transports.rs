#![allow(missing_docs)]

//! Criterion latency benchmarks for `artemis-test`'s transport helpers
//! (features `axum`, `ws`): SSE reader, multipart reader, and in-memory
//! WebSocket client.
//!
//! Run with:
//! `cargo bench -p artemis-test --features ws --bench transports`

mod transports_support;

use std::hint::black_box;

use artemis_test::http::HttpTester;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use transports_support::{
    ChunkedService, bare_ws_many_ops, bare_ws_single, direct_multipart_collect, direct_sse_drain,
    helper_sse_stream, helper_ws_many_ops, helper_ws_single, multipart_body, sse_body, ws_server,
};

fn bench_sse(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let body = sse_body(500);
    let mut group = c.benchmark_group("sse");

    for chunk_size in [7usize, 61, 1024] {
        let svc = ChunkedService::new("text/event-stream", body.clone(), chunk_size);
        let http = HttpTester::new(svc.clone());
        group.bench_with_input(
            BenchmarkId::new("direct/drain_and_decode", chunk_size),
            &chunk_size,
            |b, _| b.iter(|| black_box(rt.block_on(direct_sse_drain(&svc)))),
        );
        group.bench_with_input(
            BenchmarkId::new("SseStream::next_response", chunk_size),
            &chunk_size,
            |b, _| b.iter(|| black_box(rt.block_on(helper_sse_stream(&http)))),
        );
    }

    let svc = ChunkedService::new("text/event-stream", body, 1024);
    let http = HttpTester::new(svc);
    let response = rt.block_on(http.post("subscription { count }").send());
    group.bench_function("HttpResponse::sse_events (500)", |b| {
        b.iter(|| black_box(response.sse_events().len()));
    });
    group.bench_function("HttpResponse::sse_responses (500)", |b| {
        b.iter(|| black_box(response.sse_responses().len()));
    });
    group.finish();
}

fn bench_multipart(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (ct, body) = multipart_body(200);
    let mut group = c.benchmark_group("multipart");

    for chunk_size in [13usize, 61] {
        let svc = ChunkedService::new(ct, body.clone(), chunk_size);
        let http = HttpTester::new(svc.clone());
        group.bench_with_input(
            BenchmarkId::new("direct/collect_bytes", chunk_size),
            &chunk_size,
            |b, _| b.iter(|| black_box(rt.block_on(direct_multipart_collect(&svc)))),
        );
        group.bench_with_input(
            BenchmarkId::new("HttpRequest::multipart (200 parts)", chunk_size),
            &chunk_size,
            |b, _| {
                b.iter(|| {
                    black_box(rt.block_on(http.post("{ products @stream { sku } }").multipart()))
                });
            },
        );
    }

    let svc = ChunkedService::new(ct, body, 61);
    let http = HttpTester::new(svc);
    let response = rt.block_on(http.post("{ products @stream { sku } }").send());
    group.bench_function("HttpResponse::multipart_parts (200)", |b| {
        b.iter(|| black_box(response.multipart_parts().len()));
    });
    group.finish();
}

fn bench_ws(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ws = ws_server();
    let mut group = c.benchmark_group("ws");

    group.bench_function("direct/single_op_500", |b| {
        b.iter(|| black_box(rt.block_on(bare_ws_single(&ws, 500))));
    });
    group.bench_function("WsClient/single_op_500", |b| {
        b.iter(|| black_box(rt.block_on(helper_ws_single(&ws, 500))));
    });
    group.bench_function("direct/50_ops_x20", |b| {
        b.iter(|| black_box(rt.block_on(bare_ws_many_ops(&ws, 50, 20))));
    });
    group.bench_function("WsClient/50_ops_x20", |b| {
        b.iter(|| black_box(rt.block_on(helper_ws_many_ops(&ws, 50, 20))));
    });
    group.finish();
}

criterion_group!(benches, bench_sse, bench_multipart, bench_ws);
criterion_main!(benches);
