//! Deterministic allocation-counting harness for `artemis-test`'s transport
//! helpers (`http` SSE/multipart readers and `ws::WsClient`).
//!
//! Run with:
//! `cargo bench -p artemis-test --features ws --bench transports_allocs`

mod transports_support;

use std::hint::black_box;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_test::http::HttpTester;
use transports_support::{
    ChunkedService, bare_ws_many_ops, bare_ws_single, direct_multipart_collect, direct_sse_drain,
    helper_sse_stream, helper_ws_many_ops, helper_ws_single, multipart_body, sse_body, ws_server,
};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let sse_raw = sse_body(500);
    let (mp_ct, mp_raw) = multipart_body(200);
    let ws = ws_server();

    // Warm up (lazy statics, tokio task slabs, plan caches).
    rt.block_on(bare_ws_single(&ws, 5));
    rt.block_on(helper_ws_single(&ws, 5));

    let mut rows: Vec<(String, u64, _)> = Vec::new();

    // --- 1. SSE readers ---
    for chunk_size in [7usize, 61, 1024] {
        let svc = ChunkedService::new("text/event-stream", sse_raw.clone(), chunk_size);
        let http = HttpTester::new(svc.clone());
        let (n, r) = measure_allocs(|| black_box(rt.block_on(direct_sse_drain(&svc))));
        assert_eq!(n, 500);
        rows.push((
            format!("direct SSE drain+decode (chunk {chunk_size})"),
            500,
            r,
        ));

        let (n, r) = measure_allocs(|| black_box(rt.block_on(helper_sse_stream(&http))));
        assert_eq!(n, 500);
        rows.push((
            format!("SseStream::next_response (chunk {chunk_size})"),
            500,
            r,
        ));
    }

    let svc = ChunkedService::new("text/event-stream", sse_raw, 1024);
    let http = HttpTester::new(svc);
    let sse_resp = rt.block_on(http.post("subscription { count }").send());
    let (n, r) = measure_allocs(|| black_box(sse_resp.sse_events().len()));
    assert_eq!(n, 501);
    rows.push(("HttpResponse::sse_events (500)".to_owned(), 500, r));
    let (n, r) = measure_allocs(|| black_box(sse_resp.sse_responses().len()));
    assert_eq!(n, 500);
    rows.push(("HttpResponse::sse_responses (500)".to_owned(), 500, r));

    // --- 2. Multipart readers ---
    for chunk_size in [13usize, 61] {
        let svc = ChunkedService::new(mp_ct, mp_raw.clone(), chunk_size);
        let http = HttpTester::new(svc.clone());
        let (_, r) = measure_allocs(|| black_box(rt.block_on(direct_multipart_collect(&svc))));
        rows.push((
            format!("direct multipart collect (chunk {chunk_size})"),
            201,
            r,
        ));

        let (inc, r) = measure_allocs(|| {
            black_box(rt.block_on(http.post("{ products @stream { sku } }").multipart()))
        });
        assert_eq!(inc.payloads().len(), 201);
        rows.push((
            format!("HttpRequest::multipart (chunk {chunk_size})"),
            201,
            r,
        ));
    }

    let svc = ChunkedService::new(mp_ct, mp_raw, 61);
    let http = HttpTester::new(svc);
    let mp_resp = rt.block_on(http.post("{ products @stream { sku } }").send());
    let (n, r) = measure_allocs(|| black_box(mp_resp.multipart_parts().len()));
    assert_eq!(n, 201);
    rows.push(("HttpResponse::multipart_parts (200)".to_owned(), 201, r));

    // --- 3. WebSocket client ---
    let (n, r) = measure_allocs(|| black_box(rt.block_on(bare_ws_single(&ws, 500))));
    assert_eq!(n, 500);
    rows.push(("direct WS single op x500".to_owned(), 500, r));

    let (n, r) = measure_allocs(|| black_box(rt.block_on(helper_ws_single(&ws, 500))));
    assert_eq!(n, 500);
    rows.push(("WsClient single op x500".to_owned(), 500, r));

    let (n, r) = measure_allocs(|| black_box(rt.block_on(bare_ws_many_ops(&ws, 50, 20))));
    assert_eq!(n, 1000);
    rows.push(("direct WS 50 ops x20 (per msg)".to_owned(), 1000, r));

    let (n, r) = measure_allocs(|| black_box(rt.block_on(helper_ws_many_ops(&ws, 50, 20))));
    assert_eq!(n, 1000);
    rows.push(("WsClient 50 ops x20 (per msg)".to_owned(), 1000, r));

    println!("\n=== artemis-test transport deterministic allocation report ===");
    let table: Vec<_> = rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);
}
