#![allow(missing_docs)]

//! Deterministic allocation-counting harness for `artemis-opentelemetry`.

use std::hint::black_box;
use std::sync::Arc;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_opentelemetry::{FieldSpans, OpenTelemetryInstrumentation};
use artemis_server::{Request, Server, Value};
use opentelemetry::trace::noop::NoopTracerProvider;
use opentelemetry::trace::{Tracer, TracerProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

const SDL: &str = r"
type Query { items: [Item!]! }
type Item { id: Int! title: String! score: Int! active: Boolean! }
";
const QUERY: &str = "query ListItems { items { id title score active } }";

fn build_server<T>(inst: Option<OpenTelemetryInstrumentation<T>>) -> Server
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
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

fn push_provider_cases<P>(
    cases: &mut Vec<(String, Server, bool)>,
    label: &str,
    provider: &P,
    resets_exporter: bool,
) where
    P: TracerProvider,
    P::Tracer: Send + Sync + 'static,
    <P::Tracer as Tracer>::Span: Send + Sync + 'static,
{
    for (mode_label, mode) in [
        ("Disabled", FieldSpans::Disabled),
        ("NonTrivial", FieldSpans::NonTrivial),
        ("All", FieldSpans::All),
    ] {
        cases.push((
            format!("list_100 {label} (field_spans: {mode_label})"),
            build_server(Some(
                OpenTelemetryInstrumentation::new(provider.tracer("bench")).field_spans(mode),
            )),
            resets_exporter,
        ));
    }
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let noop_provider = NoopTracerProvider::new();
    let sdk_provider = SdkTracerProvider::builder().build();
    let exporter = InMemorySpanExporter::default();
    let exporting_provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();

    let mut cases: Vec<(String, Server, bool)> = vec![(
        "list_100 uninstrumented".to_owned(),
        build_server::<opentelemetry::trace::noop::NoopTracer>(None),
        false,
    )];
    push_provider_cases(&mut cases, "noop-tracer", &noop_provider, false);
    push_provider_cases(&mut cases, "sdk-no-exporter", &sdk_provider, false);
    push_provider_cases(&mut cases, "sdk-in-memory", &exporting_provider, true);

    let mut rows = Vec::new();
    for (name, server, resets_exporter) in &cases {
        // Warm up lazily initialized state (e.g. thread-local rng / OTel context).
        for _ in 0..3 {
            let _ = rt.block_on(server.execute(Request::new(QUERY)));
            if *resets_exporter {
                exporter.reset();
            }
        }
        let (resp, report) = measure_allocs(|| {
            rt.block_on(async { black_box(server.execute(Request::new(QUERY)).await) })
        });
        assert!(resp.is_ok());
        if *resets_exporter {
            exporter.reset();
        }
        rows.push((name.as_str(), 401_u64, report));
    }

    println!("\n=== artemis-opentelemetry deterministic allocation report ===");
    print_alloc_table(&rows);
}
