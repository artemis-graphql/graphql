//! Tail-latency distribution report (`p50`, `p95`, `p99`, `p99.9`, `max`) for
//! `artemis-test` using `artemis-bench`'s `hdrhistogram` recorder.
//!
//! Run with:
//! `cargo bench -p artemis-test --features ws --bench tail_latency`

mod support;
mod transports_support;

use std::hint::black_box;

use artemis_bench::latency::{LatencyRecorder, print_latency_table};
use artemis_server::Request;
use artemis_test::http::HttpTester;
use artemis_test::{Tester, block_on, merge_incremental};
use transports_support::{
    ChunkedService, helper_sse_stream, helper_ws_many_ops, helper_ws_single, multipart_body,
    sse_body, ws_server,
};

fn record_n<F, R>(iters: usize, mut f: F) -> artemis_bench::latency::LatencySummary
where
    F: FnMut() -> R,
{
    let mut rec = LatencyRecorder::new();
    for _ in 0..iters {
        black_box(rec.time(&mut f));
    }
    rec.summary()
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = support::server();
    let tester = Tester::new(server.clone());
    let deferred = support::deferred_payloads(100);
    let streamed = support::stream_payloads(500);
    let responder = support::CrossThreadWaker::spawn();

    let sse_svc = ChunkedService::new("text/event-stream", sse_body(200), 7);
    let sse_http = HttpTester::new(sse_svc);
    let (mp_ct, mp_raw) = multipart_body(100);
    let mp_http = HttpTester::new(ChunkedService::new(mp_ct, mp_raw, 13));
    let ws = ws_server();

    // Warm up.
    for _ in 0..5 {
        black_box(block_on(
            server.execute(Request::new(support::QUERY).variable("n", 10)),
        ));
        black_box(block_on(
            tester.query(support::QUERY).variable("n", 10).execute(),
        ));
        black_box(merge_incremental(&deferred).unwrap());
        black_box(rt.block_on(helper_ws_single(&ws, 10)));
    }

    let rows = vec![
        (
            "Server::execute (10 products)",
            record_n(500, || {
                block_on(server.execute(Request::new(support::QUERY).variable("n", 10)))
            }),
        ),
        (
            "Tester::execute+ok+get (10 products)",
            record_n(500, || {
                let r = block_on(tester.query(support::QUERY).variable("n", 10).execute());
                r.assert_ok();
                r.get::<i64>("products.9.stock")
            }),
        ),
        (
            "TestStream::collect (100 events)",
            record_n(200, || {
                block_on(async {
                    tester
                        .query(support::SUBSCRIPTION_QUERY)
                        .variable("to", 100_i64)
                        .subscribe()
                        .await
                        .unwrap()
                        .collect()
                        .await
                })
            }),
        ),
        (
            "merge_incremental (deferred x100)",
            record_n(200, || merge_incremental(&deferred).unwrap()),
        ),
        (
            "merge_incremental (stream x500)",
            record_n(200, || merge_incremental(&streamed).unwrap()),
        ),
        (
            "block_on (ready)",
            record_n(2000, || block_on(std::future::ready(42usize))),
        ),
        (
            "block_on (cross-thread wake)",
            record_n(500, || block_on(responder.future())),
        ),
        (
            "block_on (nested d16)",
            record_n(500, || support::nested_block_on(16)),
        ),
        (
            "SseStream::next_response (200, 7B)",
            record_n(50, || rt.block_on(helper_sse_stream(&sse_http))),
        ),
        (
            "HttpRequest::multipart (100, 13B)",
            record_n(50, || {
                rt.block_on(mp_http.post("{ products @stream { sku } }").multipart())
            }),
        ),
        (
            "WsClient single op (200 msgs)",
            record_n(50, || rt.block_on(helper_ws_single(&ws, 200))),
        ),
        (
            "WsClient 25 ops x20 msgs",
            record_n(30, || rt.block_on(helper_ws_many_ops(&ws, 25, 20))),
        ),
    ];

    println!("\n=== artemis-test tail latency report ===");
    print_latency_table(&rows);
}
