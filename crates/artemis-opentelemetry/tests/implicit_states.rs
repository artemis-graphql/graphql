//! Regression tests for the findings of the implicit-state pass (see
//! `spec/README.md`). Each test drives the public API through the trace of a
//! model in `spec/asis/` and failed before the fix.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use artemis_core::{
    FieldWrapContext, FieldWrapper, Instrumentation, NextField, NextValidate, ResolveFuture,
    ValidateContext, ValidateResult,
};
use artemis_opentelemetry::{
    FieldSpans, OpenTelemetryInstrumentation, ParentTraceContext, RequestTraceContext,
    W3cTraceContextPropagator, current_context, extract_context_with, inject_current_context,
    semconv,
};
use artemis_server::{Request, Server, stream};
use opentelemetry::Context;
use opentelemetry::trace::{TraceContextExt, TracerProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};

const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
const PARENT_ID: &str = "b7ad6b7169203331";

fn test_tracer() -> (SdkTracerProvider, InMemorySpanExporter) {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    (provider, exporter)
}

fn find_span<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    spans.iter().find(|s| s.name == name).unwrap_or_else(|| {
        panic!(
            "missing span `{name}` in {:?}",
            spans.iter().map(|s| &s.name).collect::<Vec<_>>()
        )
    })
}

fn cancelled(span: &SpanData) -> bool {
    span.attributes.iter().any(|kv| {
        kv.key.as_str() == semconv::GRAPHQL_CANCELLED
            && kv.value == opentelemetry::Value::Bool(true)
    })
}

fn parse_traceparent(value: &str) -> Option<ParentTraceContext> {
    let mut headers = HashMap::new();
    headers.insert("traceparent".to_owned(), value.to_owned());
    extract_context_with(&headers, &W3cTraceContextPropagator::new())
}

fn incoming_parent(flags: &str) -> ParentTraceContext {
    parse_traceparent(&format!("00-{TRACE_ID}-{PARENT_ID}-{flags}")).expect("valid traceparent")
}

// --- Traceparent (spec/asis/TraceparentAsIs.tla: `AcceptsOnlyValid`) --------

#[test]
fn traceparent_rejects_fields_of_the_wrong_length_or_with_a_sign() {
    for header in [
        // short trace-id and parent-id (the shortest trace of the as-is model)
        "00-abc-def-01",
        &format!("00-{}-{PARENT_ID}-01", &TRACE_ID[1..]),
        &format!("00-{TRACE_ID}-{}-01", &PARENT_ID[1..]),
        // long fields that still fit after a leading zero
        &format!("00-0{TRACE_ID}-{PARENT_ID}-01"),
        &format!("00-{TRACE_ID}-0{PARENT_ID}-01"),
        // `from_str_radix` accepts a leading '+'
        &format!("00-+{}-{PARENT_ID}-01", &TRACE_ID[1..]),
        &format!("00-{TRACE_ID}-+{}-01", &PARENT_ID[1..]),
        &format!("+0-{TRACE_ID}-{PARENT_ID}-01"),
        &format!("00-{TRACE_ID}-{PARENT_ID}-+1"),
        // a future version must still have exactly 2 flag digits, then '-' or end
        &format!("01-{TRACE_ID}-{PARENT_ID}-01x"),
        &format!("01-{TRACE_ID}-{PARENT_ID}-"),
    ] {
        assert!(
            parse_traceparent(header).is_none(),
            "accepted malformed traceparent `{header}`"
        );
    }
}

#[test]
fn traceparent_keeps_accepting_every_valid_form() {
    for (header, sampled) in [
        (format!("00-{TRACE_ID}-{PARENT_ID}-01"), true),
        (format!("00-{TRACE_ID}-{PARENT_ID}-00"), false),
        (format!("00-{TRACE_ID}-{PARENT_ID}-ff"), true),
        (format!("01-{TRACE_ID}-{PARENT_ID}-01"), true),
        (
            format!("01-{TRACE_ID}-{PARENT_ID}-01-what-the-future-holds"),
            true,
        ),
        (format!("fe-{TRACE_ID}-{PARENT_ID}-00-"), false),
        (format!("  00-{TRACE_ID}-{PARENT_ID}-01\t"), true),
    ] {
        let parent = parse_traceparent(&header)
            .unwrap_or_else(|| panic!("rejected valid traceparent `{header}`"));
        let sc = parent.context().span().span_context().clone();
        assert_eq!(sc.trace_id().to_string(), TRACE_ID, "{header}");
        assert_eq!(sc.span_id().to_string(), PARENT_ID, "{header}");
        assert_eq!(sc.is_sampled(), sampled, "{header}");
    }
    for header in [
        format!("ff-{TRACE_ID}-{PARENT_ID}-01"),
        format!("00-{TRACE_ID}-{PARENT_ID}-01-extra"),
        format!("00-{}-{PARENT_ID}-01", "0".repeat(32)),
        format!("00-{TRACE_ID}-{}-01", "0".repeat(16)),
        format!("00-{}-{PARENT_ID}-01", TRACE_ID.to_uppercase()),
        format!("00-{TRACE_ID}-{PARENT_ID}-0g"),
        format!("00_{TRACE_ID}-{PARENT_ID}-01"),
    ] {
        assert!(
            parse_traceparent(&header).is_none(),
            "accepted invalid traceparent `{header}`"
        );
    }
}

// --- Span lifecycle (spec/asis/SpanLifecycleAsIs.tla) ----------------------

fn panicking_server(
    provider: &SdkTracerProvider,
    extra: Option<Arc<dyn Instrumentation>>,
) -> Server {
    let mut builder = Server::builder()
        .sdl("type Query { boom: Int! slow: Int! plain: Plain! } type Plain { value: Int! }")
        .query("boom", |_| -> Result<i64, artemis_server::Error> {
            panic!("resolver panicked")
        })
        .query("slow", |_| async move {
            tokio::task::yield_now().await;
            Ok(1_i64)
        })
        .query("plain", |_| {
            Ok(artemis_server::Value::object([(
                "value",
                artemis_server::Value::Int(1),
            )]))
        })
        .document_cache(None)
        .instrumentation(
            OpenTelemetryInstrumentation::new(provider.tracer("test")).field_spans(FieldSpans::All),
        );
    if let Some(extra) = extra {
        builder = builder.instrumentation_arc(extra);
    }
    builder.build().expect("valid server")
}

async fn run_to_panic(server: Server, query: &'static str) {
    let joined = tokio::spawn(async move { server.execute(Request::new(query)).await }).await;
    assert!(joined.is_err(), "`{query}` was expected to panic");
}

/// Trace: Start (fieldB), `UnwindInCall`. A synchronous resolver panics inside
/// `next.resolve`; the field span had no guard and was dropped unended.
#[tokio::test]
async fn a_panicking_sync_resolver_ends_its_field_span_as_cancelled() {
    let (provider, exporter) = test_tracer();
    run_to_panic(panicking_server(&provider, None), "{ boom }").await;
    let spans = exporter.get_finished_spans().unwrap();
    assert!(cancelled(find_span(&spans, "Query.boom")));
    assert!(cancelled(find_span(&spans, semconv::SPAN_EXECUTE)));
}

/// Trace: Start (fieldB), `ReturnPending`, Abandon before the first poll. The
/// sibling `boom` panics in the same poll that created `slow`'s future, so
/// `slow`'s guard (created inside the `async move` block) never existed.
#[tokio::test]
async fn an_unpolled_sibling_field_span_ends_as_cancelled() {
    let (provider, exporter) = test_tracer();
    run_to_panic(panicking_server(&provider, None), "{ slow boom }").await;
    let spans = exporter.get_finished_spans().unwrap();
    let slow = find_span(&spans, "Query.slow");
    assert!(cancelled(slow), "unpolled field span exported as a success");
}

struct PanickingValidator;

impl Instrumentation for PanickingValidator {
    fn wrap_validate<'a>(
        &'a self,
        _ctx: ValidateContext<'a>,
        _next: NextValidate<'a>,
    ) -> ValidateResult {
        panic!("validator panicked")
    }
}

/// Trace: Start (parse/validate), `UnwindInCall`. An inner instrumentation
/// panics inside `next.run` of `wrap_validate`.
#[tokio::test]
async fn a_panicking_inner_validator_ends_the_validate_span_as_cancelled() {
    let (provider, exporter) = test_tracer();
    let server = panicking_server(&provider, Some(Arc::new(PanickingValidator)));
    run_to_panic(server, "{ slow }").await;
    let spans = exporter.get_finished_spans().unwrap();
    assert!(cancelled(find_span(&spans, semconv::SPAN_VALIDATE)));
}

struct PanickingFieldWrapper;

impl FieldWrapper for PanickingFieldWrapper {
    fn wrap_field<'a>(
        &'a self,
        ctx: FieldWrapContext<'a>,
        next: NextField<'a>,
    ) -> ResolveFuture<'a> {
        assert!(
            ctx.resolve.field_def.name != "value",
            "inner wrapper panicked"
        );
        next.resolve(ctx)
    }
}

impl Instrumentation for PanickingFieldWrapper {
    fn field_wrapper(&self) -> Option<&dyn FieldWrapper> {
        Some(self)
    }
}

/// Trace: Start (fieldA), `UnwindInCall`. Route A (a default field, no
/// context attach) with an inner field wrapper that panics.
#[tokio::test]
async fn a_panic_under_a_default_field_span_ends_it_as_cancelled() {
    let (provider, exporter) = test_tracer();
    let server = panicking_server(&provider, Some(Arc::new(PanickingFieldWrapper)));
    run_to_panic(server, "{ plain { value } }").await;
    let spans = exporter.get_finished_spans().unwrap();
    assert!(cancelled(find_span(&spans, "Plain.value")));
}

// --- Request trace mode (spec/asis/RequestTraceAsIs.tla) -------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    span_id: String,
    trace_id: String,
    valid: bool,
    suppressed: bool,
    injected: Option<String>,
    request_context_span: Option<String>,
}

fn observing_server(
    inst: OpenTelemetryInstrumentation<opentelemetry_sdk::trace::SdkTracer>,
    seen: Arc<Mutex<Vec<Seen>>>,
) -> Server {
    let sub_seen = Arc::clone(&seen);
    let observe = move |data: Option<&RequestTraceContext>, sink: &Mutex<Vec<Seen>>| {
        let cx = current_context();
        let sc = cx.span().span_context().clone();
        let mut carrier = HashMap::new();
        inject_current_context(&mut carrier);
        sink.lock().unwrap().push(Seen {
            span_id: sc.span_id().to_string(),
            trace_id: sc.trace_id().to_string(),
            valid: sc.is_valid(),
            suppressed: cx.is_telemetry_suppressed(),
            injected: carrier.get("traceparent").cloned(),
            request_context_span: data.map(|r| r.span_context().span_id().to_string()),
        });
    };
    let observe = Arc::new(observe);
    let observe_sub = Arc::clone(&observe);
    Server::builder()
        .sdl("type Query { probe: Int! } type Subscription { ticks: Int! }")
        .query("probe", move |ctx| {
            observe(ctx.data_opt::<RequestTraceContext>(), &seen);
            Ok(1_i64)
        })
        .subscription("ticks", move |ctx| {
            observe_sub(ctx.data_opt::<RequestTraceContext>(), &sub_seen);
            Ok(stream::iter(1..=1_i64))
        })
        .instrumentation(inst)
        .build()
        .expect("valid server")
}

/// Trace (`RequestTraceAsIsShutdown.cfg`): tracer "shutdown", parent
/// "sampled", `RequestStart` (skip), Execute. The caller's trace context was
/// lost: resolvers saw no span, while `RequestTraceContext` held the parent.
#[tokio::test]
async fn a_shut_down_tracer_still_propagates_the_incoming_trace() {
    for flags in ["01", "00"] {
        let (provider, _exporter) = test_tracer();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = observing_server(
            OpenTelemetryInstrumentation::new(provider.tracer("test")),
            Arc::clone(&seen),
        );
        provider.shutdown().unwrap();

        let resp = server
            .execute(Request::new("{ probe }").data(incoming_parent(flags)))
            .await;
        assert!(resp.is_ok(), "{:?}", resp.errors);
        let mut stream = server
            .subscribe(Request::new("subscription { ticks }").data(incoming_parent(flags)))
            .await
            .expect("subscribed");
        while stream.next().await.is_some() {}

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        for s in seen.iter() {
            assert!(s.valid, "resolver lost the incoming trace: {s:?}");
            assert_eq!(s.trace_id, TRACE_ID);
            assert_eq!(s.span_id, PARENT_ID);
            assert_eq!(
                s.injected.as_deref(),
                Some(format!("00-{TRACE_ID}-{PARENT_ID}-{flags}").as_str())
            );
            assert_eq!(s.request_context_span.as_deref(), Some(PARENT_ID));
        }
    }
}

/// Trace (`RequestTraceAsIs.cfg`): tracer "recording", parent
/// "suppressedSpan", `RequestStart` (traced), Execute. The SDK gives a
/// suppressed parent an empty span, and `request_cx = parent.with_span(..)`
/// hid the caller's span from resolvers.
#[tokio::test]
async fn a_suppressed_parent_is_propagated_and_stays_suppressed() {
    let (provider, exporter) = test_tracer();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = observing_server(
        OpenTelemetryInstrumentation::new(provider.tracer("test")),
        Arc::clone(&seen),
    );
    let parent: Context = incoming_parent("01")
        .into_inner()
        .with_telemetry_suppressed();
    let resp = server.execute(Request::new("{ probe }").data(parent)).await;
    assert!(resp.is_ok());
    assert_eq!(exporter.get_finished_spans().unwrap().len(), 0);

    let seen = seen.lock().unwrap();
    let s = &seen[0];
    assert!(s.suppressed, "suppression lost inside resolvers: {s:?}");
    assert!(s.valid, "resolver lost the incoming trace: {s:?}");
    assert_eq!(s.span_id, PARENT_ID);
    assert_eq!(s.request_context_span.as_deref(), Some(PARENT_ID));
}

/// Passing case kept as a regression guard (RequestTrace.tla
/// `ProbeUnsampledParent`): an unsampled caller's trace continues through a
/// sampling SDK tracer, unsampled, into outbound calls.
#[tokio::test]
async fn an_unsampled_parent_is_propagated_unsampled() {
    let (provider, exporter) = test_tracer();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = observing_server(
        OpenTelemetryInstrumentation::new(provider.tracer("test")),
        Arc::clone(&seen),
    );
    let resp = server
        .execute(Request::new("{ probe }").data(incoming_parent("00")))
        .await;
    assert!(resp.is_ok());
    assert_eq!(exporter.get_finished_spans().unwrap().len(), 0);
    let seen = seen.lock().unwrap();
    let s = &seen[0];
    assert!(s.valid);
    assert_eq!(s.trace_id, TRACE_ID);
    let injected = s.injected.as_deref().expect("traceparent injected");
    assert!(
        injected.starts_with(&format!("00-{TRACE_ID}-")),
        "{injected}"
    );
    assert!(injected.ends_with("-00"), "{injected}");
}

// --- Field span tree (both routes of `wrap_field`) -------------------------

/// Passing guard for the README's "What they do not cover": field spans of
/// both routes (default fields: detached; custom resolvers: attached), at
/// every depth and list index, are children of the execute span (flat, as
/// documented), and a custom resolver sees its own field span as current,
/// never a sibling's, across an await.
#[tokio::test]
async fn field_spans_of_both_routes_are_children_of_the_execute_span() {
    let (provider, exporter) = test_tracer();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_item = Arc::clone(&seen);
    let server = Server::builder()
        .sdl(
            "type Query { items: [Item!]! }
             type Item { id: Int! label: String! child: Item }",
        )
        .query("items", |_| {
            Ok(vec![
                artemis_server::Value::object([("id", artemis_server::Value::Int(1))]),
                artemis_server::Value::object([("id", artemis_server::Value::Int(2))]),
            ])
        })
        .resolver("Item", "label", move |ctx| {
            let id: i64 = ctx.parent_field("id").unwrap();
            let seen = Arc::clone(&seen_item);
            let before = current_context().span().span_context().span_id();
            async move {
                tokio::task::yield_now().await;
                let after = current_context().span().span_context().span_id();
                seen.lock().unwrap().push((id, before, after));
                Ok(format!("item-{id}"))
            }
        })
        .resolver("Item", "child", |ctx| {
            let id: i64 = ctx.parent_field("id").unwrap();
            Ok(Some(artemis_server::Value::object([(
                "id",
                artemis_server::Value::Int(id * 10),
            )])))
        })
        .instrumentation(
            OpenTelemetryInstrumentation::new(provider.tracer("test")).field_spans(FieldSpans::All),
        )
        .build()
        .unwrap();
    let resp = server
        .execute(Request::new("{ items { id label child { id label } } }"))
        .await;
    assert!(resp.is_ok(), "{:?}", resp.errors);

    let spans = exporter.get_finished_spans().unwrap();
    let execute = find_span(&spans, semconv::SPAN_EXECUTE);
    let fields: Vec<&SpanData> = spans
        .iter()
        .filter(|s| !s.name.starts_with("graphql.") && s.name.contains('.'))
        .collect();
    // items, 2 x (id, label, child), 2 x child { id, label }
    assert_eq!(fields.len(), 1 + 2 * 3 + 2 * 2);
    for field in &fields {
        assert_eq!(
            field.parent_span_id,
            execute.span_context.span_id(),
            "{} is not a child of graphql.execute",
            field.name
        );
        assert!(!cancelled(field), "{}", field.name);
    }

    // Each label resolver saw its own span before and after the await.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    for (id, before, after) in seen.iter() {
        assert_eq!(before, after, "label of {id} saw another span after await");
        let own = fields
            .iter()
            .find(|s| s.span_context.span_id() == *before)
            .unwrap_or_else(|| panic!("label of {id} did not see a field span"));
        assert_eq!(own.name, "Item.label");
    }
    let distinct: std::collections::HashSet<_> = seen.iter().map(|(_, before, _)| before).collect();
    assert_eq!(distinct.len(), 4, "two labels saw the same span");
}
