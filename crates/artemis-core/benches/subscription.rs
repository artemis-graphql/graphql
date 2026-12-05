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

use artemis_core::{ExecutionRequest, ResponseStream, execute_document, subscribe, validate};
use artemis_parser::parse;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use support::{
    Broadcast, LIST_SELECTION, SMALL_SELECTION, VARS_FRAG_QUERY, VARS_FRAG_SUBSCRIPTION,
    vars_frag_variables,
};

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[allow(clippy::too_many_lines)]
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

    let small_sub_query = format!("subscription {{ small {SMALL_SELECTION} }}");
    let small_sub_doc = parse(&small_sub_query).into_result().unwrap();
    let mut group = c.benchmark_group("subscribe_phases");
    group.bench_function("parse_small", |b| {
        b.iter(|| black_box(parse(black_box(&small_sub_query)).into_result().unwrap()));
    });
    group.bench_function("validate_small", |b| {
        b.iter(|| black_box(validate(&schema, black_box(&small_sub_doc))));
    });
    group.bench_function("subscribe_only_small", |b| {
        b.iter(|| {
            rt.block_on(async {
                black_box(
                    subscribe(&schema, ExecutionRequest::new(small_sub_query.as_str()))
                        .await
                        .unwrap(),
                )
            })
        });
    });
    group.bench_function("subscribe_no_validate_small", |b| {
        b.iter(|| {
            rt.block_on(async {
                black_box(
                    subscribe(
                        &schema,
                        ExecutionRequest::new(small_sub_query.as_str()).validate(false),
                    )
                    .await
                    .unwrap(),
                )
            })
        });
    });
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
    {
        let mut stream: ResponseStream<'_> = rt
            .block_on(subscribe(
                &schema,
                ExecutionRequest::new(VARS_FRAG_SUBSCRIPTION)
                    .operation_name("Watch")
                    .variables(vars_frag_variables()),
            ))
            .unwrap();
        group.bench_function("vars_and_frags", |b| {
            b.iter(|| rt.block_on(async { black_box(stream.next().await) }));
        });
    }
    group.finish();

    let mut group = c.benchmark_group("subscription_long_run");
    group.sample_size(20);
    group.throughput(Throughput::Elements(10_000));
    {
        let mut stream: ResponseStream<'_> = rt
            .block_on(subscribe(
                &schema,
                ExecutionRequest::new(small_sub_query.as_str()),
            ))
            .unwrap();
        group.bench_function("10k_small", |b| {
            b.iter(|| {
                rt.block_on(async {
                    for _ in 0..10_000 {
                        black_box(stream.next().await);
                    }
                });
            });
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
    {
        let doc = parse(VARS_FRAG_QUERY).into_result().unwrap();
        let vreq = ExecutionRequest::new("")
            .operation_name("Watch")
            .variables(vars_frag_variables())
            .validate(false);
        group.bench_function("vars_and_frags", |b| {
            b.iter(|| {
                rt.block_on(async { black_box(execute_document(&schema, &doc, &vreq).await) })
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("fanout");
    let event = support::event(0);
    for n in [1_usize, 10, 100, 1000] {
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
