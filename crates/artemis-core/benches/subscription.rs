#![allow(missing_docs)]

//! Criterion benchmarks for subscriptions in `artemis-core`:
//!
//! - `subscribe/first_event`: subscribe (parse, validate, create the source
//!   stream) and execute the first event.
//! - `subscription_event/*` vs `query/*`: one event of an established
//!   subscription vs a pre-parsed, unvalidated query executing the same
//!   selection (`small`: 3 fields; `list_100`: 403 fields), reported as
//!   events (or queries) per second.
//! - `fanout/N`: one event published to N subscriptions of one source,
//!   every response stream polled once (N events per iteration).
//!
//! Run with:
//! `cargo bench -p artemis-core --bench subscription`

mod support;

use std::hint::black_box;

use artemis_core::{ExecutionRequest, ResponseStream, execute_document, subscribe};
use artemis_parser::parse;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use support::{Broadcast, LIST_SELECTION, SMALL_SELECTION};

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn bench_subscriptions(c: &mut Criterion) {
    let rt = rt();
    let broadcast = Broadcast::default();
    let schema = support::schema(&broadcast);
    let workloads = [("small", SMALL_SELECTION), ("list_100", LIST_SELECTION)];

    let mut group = c.benchmark_group("subscribe");
    for (name, selection) in workloads {
        let query = format!(
            "subscription {{ {name_field} {selection} }}",
            name_field = field(name)
        );
        group.bench_function(BenchmarkId::new("first_event", name), |b| {
            b.iter(|| {
                rt.block_on(async {
                    let mut s = subscribe(&schema, ExecutionRequest::new(query.as_str()))
                        .await
                        .unwrap();
                    black_box(s.next().await)
                })
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("subscription_event");
    group.throughput(Throughput::Elements(1));
    for (name, selection) in workloads {
        let query = format!("subscription {{ {} {selection} }}", field(name));
        let mut stream: ResponseStream<'_> = rt
            .block_on(subscribe(&schema, ExecutionRequest::new(query.as_str())))
            .unwrap();
        group.bench_function(name, |b| {
            b.iter(|| rt.block_on(async { black_box(stream.next().await) }));
        });
    }
    group.finish();

    let mut group = c.benchmark_group("query");
    group.throughput(Throughput::Elements(1));
    let req = ExecutionRequest::new("").validate(false);
    for (name, selection) in workloads {
        let doc = parse(&format!("{{ {} {selection} }}", field(name)))
            .into_result()
            .unwrap();
        group.bench_function(name, |b| {
            b.iter(|| {
                rt.block_on(async { black_box(execute_document(&schema, &doc, &req).await) })
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("fanout");
    let event = support::event(0);
    for n in [1_usize, 10, 100] {
        let mut streams: Vec<ResponseStream<'_>> = (0..n)
            .map(|_| {
                rt.block_on(subscribe(
                    &schema,
                    ExecutionRequest::new(format!("subscription {{ fanout {SMALL_SELECTION} }}")),
                ))
                .unwrap()
            })
            .collect();
        group.throughput(Throughput::Elements(n as u64));
        group.bench_function(BenchmarkId::from_parameter(n), |b| {
            b.iter(|| {
                broadcast.publish(&event);
                rt.block_on(async {
                    for s in &mut streams {
                        black_box(s.next().await);
                    }
                });
            });
        });
    }
    group.finish();
}

fn field(workload: &str) -> &'static str {
    if workload == "small" { "small" } else { "list" }
}

criterion_group!(benches, bench_subscriptions);
criterion_main!(benches);
