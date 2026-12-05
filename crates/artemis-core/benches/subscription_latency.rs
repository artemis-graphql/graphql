//! `hdrhistogram`-backed emit-to-response event latency harness for `artemis-core`.
//!
//! Reports p50 / p95 / p99 / p99.9 / max latency from source publish (or poll
//! start) to `ResponseStream::next` yielding the `ExecutionResponse`:
//! - `direct small` / `direct list_100` / `direct vars_frags`: single-event
//!   latency on an always-ready source.
//! - `fanout 1` / `fanout 100` / `fanout 1000`: source `publish(&event)` to
//!   all `N` subscribers receiving their responses (and per-subscriber
//!   end-to-end emit-to-yield latency).
//!
//! Run with:
//! `cargo bench -p artemis-core --bench subscription_latency`

mod support;

use std::hint::black_box;
use std::time::Instant;

use artemis_bench::latency::{LatencyRecorder, print_latency_table};
use artemis_core::{ExecutionRequest, ResponseStream, subscribe};
use support::{
    Broadcast, LIST_SELECTION, SMALL_SELECTION, VARS_FRAG_SUBSCRIPTION, vars_frag_variables,
};

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let broadcast = Broadcast::default();
    let schema = support::schema(&broadcast);
    let mut rows = Vec::new();

    // 1. Direct event execution latencies (single subscription).
    for (label, make_req, warmup, samples) in [
        (
            "event small (10k samples)",
            Box::new(|| {
                ExecutionRequest::new(format!("subscription {{ small {SMALL_SELECTION} }}"))
            }) as Box<dyn Fn() -> ExecutionRequest>,
            500usize,
            10_000usize,
        ),
        (
            "event vars_frags (10k samples)",
            Box::new(|| {
                ExecutionRequest::new(VARS_FRAG_SUBSCRIPTION)
                    .operation_name("Watch")
                    .variables(vars_frag_variables())
            }),
            500,
            10_000,
        ),
        (
            "event list_100 (1k samples)",
            Box::new(|| ExecutionRequest::new(format!("subscription {{ list {LIST_SELECTION} }}"))),
            100,
            1_000,
        ),
    ] {
        let mut stream: ResponseStream<'_> = rt.block_on(subscribe(&schema, make_req())).unwrap();
        for _ in 0..warmup {
            rt.block_on(async { black_box(stream.next().await) });
        }
        let mut rec = LatencyRecorder::new();
        for _ in 0..samples {
            let start = Instant::now();
            let resp = rt.block_on(stream.next()).expect("event");
            rec.record(start.elapsed());
            black_box(resp);
        }
        rows.push((label, rec.summary()));
    }

    // 2. Fan-out: publish -> yield latency for N subscribers.
    let event = support::event(0);
    for (label, n, warmup, rounds) in [
        ("fanout 1 (emit -> yield)", 1usize, 200usize, 5_000usize),
        ("fanout 100 (emit -> all yielded)", 100, 20, 500),
        ("fanout 1000 (emit -> all yielded)", 1000, 5, 100),
    ] {
        let mut streams: Vec<ResponseStream<'_>> = (0..n)
            .map(|_| {
                rt.block_on(subscribe(
                    &schema,
                    ExecutionRequest::new(format!("subscription {{ fanout {SMALL_SELECTION} }}")),
                ))
                .unwrap()
            })
            .collect();
        for _ in 0..warmup {
            broadcast.publish(&event);
            rt.block_on(async {
                for s in &mut streams {
                    black_box(s.next().await);
                }
            });
        }
        let mut rec = LatencyRecorder::new();
        for _ in 0..rounds {
            let start = Instant::now();
            broadcast.publish(&event);
            rt.block_on(async {
                for s in &mut streams {
                    black_box(s.next().await);
                }
            });
            rec.record(start.elapsed());
        }
        rows.push((label, rec.summary()));
    }

    println!("\n=== artemis-core subscription emit-to-response latency ===");
    print_latency_table(&rows);
}
