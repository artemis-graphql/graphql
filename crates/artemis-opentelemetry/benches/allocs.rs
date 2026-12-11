#![allow(missing_docs)]

//! Deterministic allocation-counting harness for `artemis-opentelemetry`.
//!
//! Covers small queries, 100-item lists, 100-item lists with per-item custom
//! resolvers, 1,000-item lists (6 fields/item = 6,001 fields), and per-request
//! fixed work (header propagation, document recording/sanitization, errors)
//! across uninstrumented, no-op tracer, SDK (no exporter), and SDK in-memory
//! exporter configurations.

use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_opentelemetry::{
    DocumentRecording, FieldSpans, OpenTelemetryInstrumentation, ParentTraceContext,
    W3cTraceContextPropagator, sanitize_document,
};
use artemis_parser::parse;
use artemis_server::{Error, FieldError, Request, Server, Value};
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::noop::NoopTracerProvider;
use opentelemetry::trace::{Tracer, TracerProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

const SMALL_SDL: &str = r"
type Query { item(id: Int!): Item! fail: String }
type Item { id: Int! title: String! score: Int! active: Boolean! }
";
const SMALL_QUERY: &str = "query GetItem { item(id: 42) { id title score active } }";
const FAIL_QUERY: &str = "query FailQuery { fail }";

const LIST_100_SDL: &str = r"
type Query { items: [Item!]! }
type Item { id: Int! title: String! score: Int! active: Boolean! }
";
const LIST_100_QUERY: &str = "query ListItems { items { id title score active } }";

const LIST_100_RESOLVER_SDL: &str = r"
type Query { items: [Item!]! }
type Item { id: Int! title: String! score: Int! computed: Int! }
";
const LIST_100_RESOLVER_QUERY: &str = "query ListItems { items { id title score computed } }";

const LIST_1000_SDL: &str = r"
type Query { items: [Item!]! }
type Item { id: Int! title: String! score: Int! active: Boolean! category: String! rating: Int! }
";
const LIST_1000_QUERY: &str =
    "query ListItems1000 { items { id title score active category rating } }";

const MEDIUM_DOC: &str = r#"
query GetOrder($id: ID!, $limit: Int = 25, $filter: OrderFilter = { status: "OPEN", minTotal: 100.5 }) {
  order(id: $id, limit: $limit, filter: $filter, tags: ["vip", "rush"]) @include(if: true) {
    id
    total
    ...OrderMeta
    items(first: 10, secret: "tok_live_12345") {
      sku
      qty
      price
      ... on PhysicalItem { weight }
    }
  }
}
fragment OrderMeta on Order {
  createdAt
  customer(email: "user@example.com") { id name }
}
"#;

fn make_items_4(count: i64) -> Arc<Vec<Value>> {
    Arc::new(
        (0..count)
            .map(|i| {
                Value::object([
                    ("id", Value::Int(i)),
                    ("title", Value::String(format!("Item {i}"))),
                    ("score", Value::Int(i * 10)),
                    ("active", Value::Boolean(i % 2 == 0)),
                ])
            })
            .collect(),
    )
}

fn make_items_6(count: i64) -> Arc<Vec<Value>> {
    Arc::new(
        (0..count)
            .map(|i| {
                Value::object([
                    ("id", Value::Int(i)),
                    ("title", Value::String(format!("Item {i}"))),
                    ("score", Value::Int(i * 10)),
                    ("active", Value::Boolean(i % 2 == 0)),
                    ("category", Value::String(format!("cat-{}", i % 8))),
                    ("rating", Value::Int(i % 5)),
                ])
            })
            .collect(),
    )
}

fn build_small_server<T>(inst: Option<OpenTelemetryInstrumentation<T>>) -> Server
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    let item = Arc::new(Value::object([
        ("id", Value::Int(42)),
        ("title", Value::String("Item 42".to_owned())),
        ("score", Value::Int(420)),
        ("active", Value::Boolean(true)),
    ]));
    let mut b = Server::builder()
        .sdl(SMALL_SDL)
        .query("item", move |_| Ok((*item).clone()))
        .query("fail", |_| {
            Err::<Option<String>, _>(Error::public(
                FieldError::new("boom").with_extension("code", Value::from("EXPLODED")),
            ))
        });
    if let Some(inst) = inst {
        b = b.instrumentation(inst);
    }
    b.build().expect("valid small server")
}

fn build_list_100_server<T>(inst: Option<OpenTelemetryInstrumentation<T>>) -> Server
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    let items = make_items_4(100);
    let mut b = Server::builder()
        .sdl(LIST_100_SDL)
        .query("items", move |_| Ok((*items).clone()));
    if let Some(inst) = inst {
        b = b.instrumentation(inst);
    }
    b.build().expect("valid list_100 server")
}

fn build_list_100_resolver_server<T>(inst: Option<OpenTelemetryInstrumentation<T>>) -> Server
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    let items = make_items_4(100);
    let mut b = Server::builder()
        .sdl(LIST_100_RESOLVER_SDL)
        .query("items", move |_| Ok((*items).clone()))
        .resolver("Item", "computed", |ctx| {
            let score = ctx
                .parent_value()
                .as_object()
                .and_then(|o| o.get("score"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(score + 1)
        });
    if let Some(inst) = inst {
        b = b.instrumentation(inst);
    }
    b.build().expect("valid list_100_resolver server")
}

fn build_list_1000_server<T>(inst: Option<OpenTelemetryInstrumentation<T>>) -> Server
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    let items = make_items_6(1000);
    let mut b = Server::builder()
        .sdl(LIST_1000_SDL)
        .query("items", move |_| Ok((*items).clone()));
    if let Some(inst) = inst {
        b = b.instrumentation(inst);
    }
    b.build().expect("valid list_1000 server")
}

struct Case {
    name: String,
    ops: u64,
    query: &'static str,
    expect_ok: bool,
    server: Server,
    resets_exporter: bool,
}

#[allow(clippy::too_many_arguments)]
fn push_provider_matrix<P>(
    cases: &mut Vec<Case>,
    workload: &str,
    ops: u64,
    query: &'static str,
    build: fn(Option<OpenTelemetryInstrumentation<P::Tracer>>) -> Server,
    provider_label: &str,
    provider: &P,
    resets_exporter: bool,
) where
    P: TracerProvider,
    P::Tracer: Send + Sync + 'static,
    <P::Tracer as Tracer>::Span: Send + Sync + 'static,
{
    for (mode_label, mode) in [
        ("Off", FieldSpans::Off),
        ("Resolvers", FieldSpans::Resolvers),
        ("All", FieldSpans::All),
    ] {
        cases.push(Case {
            name: format!("{workload} {provider_label} ({mode_label})"),
            ops,
            query,
            expect_ok: true,
            server: build(Some(
                OpenTelemetryInstrumentation::new(provider.tracer("bench")).field_spans(mode),
            )),
            resets_exporter,
        });
    }
}

#[allow(clippy::too_many_lines)]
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

    let mut cases: Vec<Case> = Vec::new();

    // Small query (5 fields: 1 resolver + 4 default)
    cases.push(Case {
        name: "small uninstrumented".to_owned(),
        ops: 5,
        query: SMALL_QUERY,
        expect_ok: true,
        server: build_small_server::<opentelemetry::trace::noop::NoopTracer>(None),
        resets_exporter: false,
    });
    push_provider_matrix(
        &mut cases,
        "small",
        5,
        SMALL_QUERY,
        build_small_server,
        "noop",
        &noop_provider,
        false,
    );
    push_provider_matrix(
        &mut cases,
        "small",
        5,
        SMALL_QUERY,
        build_small_server,
        "sdk",
        &sdk_provider,
        false,
    );
    push_provider_matrix(
        &mut cases,
        "small",
        5,
        SMALL_QUERY,
        build_small_server,
        "inmem",
        &exporting_provider,
        true,
    );

    // Verify MaxDepth(0) matches Off
    cases.push(Case {
        name: "small sdk (MaxDepth(0))".to_owned(),
        ops: 5,
        query: SMALL_QUERY,
        expect_ok: true,
        server: build_small_server(Some(
            OpenTelemetryInstrumentation::new(sdk_provider.tracer("bench"))
                .field_spans(FieldSpans::MaxDepth(0)),
        )),
        resets_exporter: false,
    });

    // Document recording & span name options & error events
    cases.push(Case {
        name: "small sdk (Doc::Sanitized)".to_owned(),
        ops: 5,
        query: SMALL_QUERY,
        expect_ok: true,
        server: build_small_server(Some(
            OpenTelemetryInstrumentation::new(sdk_provider.tracer("bench"))
                .document_recording(DocumentRecording::Sanitized),
        )),
        resets_exporter: false,
    });
    cases.push(Case {
        name: "small sdk (Doc::Raw + OpName)".to_owned(),
        ops: 5,
        query: SMALL_QUERY,
        expect_ok: true,
        server: build_small_server(Some(
            OpenTelemetryInstrumentation::new(sdk_provider.tracer("bench"))
                .document_recording(DocumentRecording::Raw)
                .include_operation_name_in_span_name(true),
        )),
        resets_exporter: false,
    });
    cases.push(Case {
        name: "error inmem (Resolvers)".to_owned(),
        ops: 1,
        query: FAIL_QUERY,
        expect_ok: false,
        server: build_small_server(Some(
            OpenTelemetryInstrumentation::new(exporting_provider.tracer("bench"))
                .field_spans(FieldSpans::Resolvers),
        )),
        resets_exporter: true,
    });

    // list_100 (401 fields: 1 resolver + 400 default)
    cases.push(Case {
        name: "list_100 uninstrumented".to_owned(),
        ops: 401,
        query: LIST_100_QUERY,
        expect_ok: true,
        server: build_list_100_server::<opentelemetry::trace::noop::NoopTracer>(None),
        resets_exporter: false,
    });
    push_provider_matrix(
        &mut cases,
        "list_100",
        401,
        LIST_100_QUERY,
        build_list_100_server,
        "noop",
        &noop_provider,
        false,
    );
    push_provider_matrix(
        &mut cases,
        "list_100",
        401,
        LIST_100_QUERY,
        build_list_100_server,
        "sdk",
        &sdk_provider,
        false,
    );
    push_provider_matrix(
        &mut cases,
        "list_100",
        401,
        LIST_100_QUERY,
        build_list_100_server,
        "inmem",
        &exporting_provider,
        true,
    );

    // list_100_resolvers (401 fields: 101 resolvers + 300 default)
    cases.push(Case {
        name: "list_100_res uninstrumented".to_owned(),
        ops: 401,
        query: LIST_100_RESOLVER_QUERY,
        expect_ok: true,
        server: build_list_100_resolver_server::<opentelemetry::trace::noop::NoopTracer>(None),
        resets_exporter: false,
    });
    push_provider_matrix(
        &mut cases,
        "list_100_res",
        401,
        LIST_100_RESOLVER_QUERY,
        build_list_100_resolver_server,
        "inmem",
        &exporting_provider,
        true,
    );

    // list_1000 (6,001 fields: 1 resolver + 6,000 default)
    cases.push(Case {
        name: "list_1000 uninstrumented".to_owned(),
        ops: 6001,
        query: LIST_1000_QUERY,
        expect_ok: true,
        server: build_list_1000_server::<opentelemetry::trace::noop::NoopTracer>(None),
        resets_exporter: false,
    });
    push_provider_matrix(
        &mut cases,
        "list_1000",
        6001,
        LIST_1000_QUERY,
        build_list_1000_server,
        "noop",
        &noop_provider,
        false,
    );
    push_provider_matrix(
        &mut cases,
        "list_1000",
        6001,
        LIST_1000_QUERY,
        build_list_1000_server,
        "sdk",
        &sdk_provider,
        false,
    );
    push_provider_matrix(
        &mut cases,
        "list_1000",
        6001,
        LIST_1000_QUERY,
        build_list_1000_server,
        "inmem",
        &exporting_provider,
        true,
    );

    let mut rows = Vec::new();
    for case in &cases {
        for _ in 0..3 {
            let _ = rt.block_on(case.server.execute(Request::new(case.query)));
            if case.resets_exporter {
                exporter.reset();
            }
        }
        let (resp, report) = measure_allocs(|| {
            rt.block_on(async { black_box(case.server.execute(Request::new(case.query)).await) })
        });
        assert_eq!(resp.is_ok(), case.expect_ok, "case {}", case.name);
        if case.resets_exporter {
            exporter.reset();
        }
        rows.push((case.name.as_str(), case.ops, report));
    }

    // Micro-benchmarks for per-request fixed work
    let mut valid_headers = http::HeaderMap::new();
    valid_headers.insert(
        "traceparent",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
            .parse()
            .unwrap(),
    );
    let mut valid_with_state = valid_headers.clone();
    valid_with_state.insert(
        "tracestate",
        "congo=t61rcWkgMzE,rojo=00f067aa0ba902b7".parse().unwrap(),
    );
    let empty_headers = http::HeaderMap::new();
    let small_doc = parse(SMALL_QUERY).into_result().unwrap();
    let medium_doc = parse(MEDIUM_DOC).into_result().unwrap();

    // Warm up global propagator/TLS
    let _ = ParentTraceContext::from_headers(&valid_headers);
    let parent_cx = ParentTraceContext::from_headers(&valid_headers)
        .unwrap()
        .into_inner();
    let mut inject_carrier = HashMap::<String, String>::with_capacity(2);
    W3cTraceContextPropagator::new().inject_context(&parent_cx, &mut inject_carrier);
    inject_carrier.clear();

    let (_, r_tp_valid) =
        measure_allocs(|| black_box(ParentTraceContext::from_headers(black_box(&valid_headers))));
    let (_, r_tp_state) = measure_allocs(|| {
        black_box(ParentTraceContext::from_headers(black_box(
            &valid_with_state,
        )))
    });
    let (_, r_tp_empty) =
        measure_allocs(|| black_box(ParentTraceContext::from_headers(black_box(&empty_headers))));
    let (_, r_inject) = measure_allocs(|| {
        let mut carrier = HashMap::<String, String>::with_capacity(2);
        W3cTraceContextPropagator::new().inject_context(black_box(&parent_cx), &mut carrier);
        black_box(carrier)
    });
    let (_, r_san_small) = measure_allocs(|| black_box(sanitize_document(black_box(&small_doc))));
    let (_, r_san_medium) = measure_allocs(|| black_box(sanitize_document(black_box(&medium_doc))));

    rows.push(("fixed traceparent valid", 1, r_tp_valid));
    rows.push(("fixed traceparent+tracestate", 1, r_tp_state));
    rows.push(("fixed traceparent missing", 1, r_tp_empty));
    rows.push(("fixed w3c inject_context", 1, r_inject));
    rows.push(("fixed sanitize_document small", 1, r_san_small));
    rows.push(("fixed sanitize_document medium", 1, r_san_medium));

    println!("\n=== artemis-opentelemetry deterministic allocation report ===");
    print_alloc_table(&rows);
}
