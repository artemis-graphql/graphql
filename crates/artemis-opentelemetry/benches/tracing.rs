#![allow(missing_docs)]

//! Criterion latency benchmarks for `artemis-opentelemetry`.
//!
//! Compares an uninstrumented list query (100 items, 401 resolved fields)
//! against `OpenTelemetryInstrumentation` with `FieldSpans::Off`
//! (default), `FieldSpans::Resolvers`, and `FieldSpans::All`, backed by a
//! no-op exporter SDK provider so exporter I/O is excluded.

use std::hint::black_box;
use std::sync::Arc;

use artemis_opentelemetry::{FieldSpans, OpenTelemetryInstrumentation};
use artemis_server::{Request, Server, Value};
use criterion::{Criterion, criterion_group, criterion_main};
use opentelemetry::trace::TracerProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;

const SDL: &str = r"
type Query { items: [Item!]! }
type Item { id: Int! title: String! score: Int! active: Boolean! }
";
const QUERY: &str = "query ListItems { items { id title score active } }";

fn build_server(
    inst: Option<OpenTelemetryInstrumentation<opentelemetry_sdk::trace::Tracer>>,
) -> Server {
    let items: Arc<Vec<Value>> = Arc::new(
        (0..100_i64)
            .map(|i| {
                Value::object([
                    ("id", Value::Int(i)),
                    ("title", Value::String(format!("Item {i}"))),
                    ("score", Value::Int(i * 10)),
                    ("active", Value::Boolean(i % 2 == 0)),
                ])
            })
            .collect(),
    );
    let mut b = Server::builder()
        .sdl(SDL)
        .query("items", move |_| Ok((*items).clone()));
    if let Some(inst) = inst {
        b = b.instrumentation(inst);
    }
    b.build().expect("valid bench server")
}

fn bench_otel(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let provider = SdkTracerProvider::builder().build();

    let plain = build_server(None);
    let off = build_server(Some(
        OpenTelemetryInstrumentation::new(provider.tracer("bench")).field_spans(FieldSpans::Off),
    ));
    let resolvers = build_server(Some(
        OpenTelemetryInstrumentation::new(provider.tracer("bench"))
            .field_spans(FieldSpans::Resolvers),
    ));
    let all_fields = build_server(Some(
        OpenTelemetryInstrumentation::new(provider.tracer("bench")).field_spans(FieldSpans::All),
    ));

    let mut group = c.benchmark_group("otel/list_100");
    group.bench_function("uninstrumented", |b| {
        b.iter(|| rt.block_on(async { black_box(plain.execute(Request::new(QUERY)).await) }));
    });
    group.bench_function("field_spans_off", |b| {
        b.iter(|| rt.block_on(async { black_box(off.execute(Request::new(QUERY)).await) }));
    });
    group.bench_function("field_spans_resolvers", |b| {
        b.iter(|| rt.block_on(async { black_box(resolvers.execute(Request::new(QUERY)).await) }));
    });
    group.bench_function("field_spans_all", |b| {
        b.iter(|| rt.block_on(async { black_box(all_fields.execute(Request::new(QUERY)).await) }));
    });
    group.finish();
}

criterion_group!(benches, bench_otel);
criterion_main!(benches);
