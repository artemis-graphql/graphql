#![allow(missing_docs)]

//! Deterministic allocation-counting harness for `artemis-opentelemetry`.

use std::hint::black_box;
use std::sync::Arc;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_opentelemetry::{FieldSpans, OpenTelemetryInstrumentation};
use artemis_server::{Request, Server, Value};
use opentelemetry::trace::TracerProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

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

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let provider = SdkTracerProvider::builder().build();

    let cases = [
        ("list_100 uninstrumented", build_server(None)),
        (
            "list_100 otel (field_spans: Disabled)",
            build_server(Some(
                OpenTelemetryInstrumentation::new(provider.tracer("bench"))
                    .field_spans(FieldSpans::Disabled),
            )),
        ),
        (
            "list_100 otel (field_spans: NonTrivial)",
            build_server(Some(
                OpenTelemetryInstrumentation::new(provider.tracer("bench"))
                    .field_spans(FieldSpans::NonTrivial),
            )),
        ),
        (
            "list_100 otel (field_spans: All)",
            build_server(Some(
                OpenTelemetryInstrumentation::new(provider.tracer("bench"))
                    .field_spans(FieldSpans::All),
            )),
        ),
    ];

    let mut rows = Vec::new();
    for (name, server) in &cases {
        // Warm up lazily initialized state (e.g. thread-local rng / OTel context).
        for _ in 0..3 {
            let _ = rt.block_on(server.execute(Request::new(QUERY)));
        }
        let (resp, report) = measure_allocs(|| {
            rt.block_on(async { black_box(server.execute(Request::new(QUERY)).await) })
        });
        assert!(resp.is_ok());
        rows.push((*name, 401_u64, report));
    }

    println!("\n=== artemis-opentelemetry deterministic allocation report ===");
    print_alloc_table(&rows);
}
