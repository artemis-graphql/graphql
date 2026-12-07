#![allow(missing_docs)]

//! Criterion latency benchmarks for `artemis-core` wrapping instrumentation hooks.
//!
//! Covers:
//! - uninstrumented vs parse/validate-only (default `Server` path)
//! - N=4 no-op instrumentations (default `ALL` phases vs narrowed phases)
//! - `ParseValidateOnly` + `FieldTimingInstrumentation` (default `Server` + timing)
//! - `REQUEST`-only instrumentation setting/reading per-request state
//! - one wrapping instrumentation per phase (sync & async `wrap_execute`)
//! - `FieldWrapper` sync vs async pass-through over `list_100` (401 fields)
//! - `wrap_subscribe` subscription setup
//!
//! Run with:
//! `cargo bench -p artemis-core --bench instrumentation`

use std::hint::black_box;
use std::sync::Arc;

use artemis_core::{
    BoxFuture, ExecuteContext, ExecuteControl, ExecutionRequest, ExecutionResponse,
    FieldTimingInstrumentation, FieldWrapContext, FieldWrapper, Instrumentation,
    InstrumentationPhases, NextExecute, NextField, NextParse, NextSubscribe, NextValidate,
    ParseContext, ParseResult, RequestAction, RequestContext, RequestEndContext, ResolveFuture,
    Schema, SchemaBuilder, SubscribeContext, ValidateContext, ValidateResult, Value, execute,
    execute_document, subscribe, subscription,
};
use artemis_parser::parse;
use criterion::{Criterion, criterion_group, criterion_main};

struct NoOpAll;
impl Instrumentation for NoOpAll {}

struct NoOpParseValidate;
impl Instrumentation for NoOpParseValidate {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::PARSE.union(InstrumentationPhases::VALIDATE)
    }
}

struct RequestStateHook;
impl Instrumentation for RequestStateHook {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::REQUEST
    }

    fn on_request_start(&self, ctx: &mut RequestContext<'_>) -> RequestAction {
        ctx.set_state(42_u64);
        RequestAction::Continue
    }

    fn on_request_end(
        &self,
        ctx: &RequestEndContext<'_>,
        _response: Option<&mut ExecutionResponse>,
    ) {
        black_box(ctx.state::<u64>());
    }
}

struct ParseWrapper;
impl Instrumentation for ParseWrapper {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::PARSE
    }

    fn wrap_parse<'a>(&'a self, ctx: ParseContext<'a>, next: NextParse<'a>) -> ParseResult {
        next.run(ctx)
    }
}

struct ValidateWrapper;
impl Instrumentation for ValidateWrapper {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::VALIDATE
    }

    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        next.run(ctx)
    }
}

struct ExecuteContinueWrapper;
impl Instrumentation for ExecuteContinueWrapper {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::EXECUTE
    }

    fn wrap_execute<'a>(
        &'a self,
        ctx: ExecuteContext<'a>,
        next: NextExecute<'a>,
    ) -> ExecuteControl<'a> {
        ExecuteControl::Continue(ctx, next)
    }
}

struct ExecuteFutureWrapper;
impl Instrumentation for ExecuteFutureWrapper {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::EXECUTE
    }

    fn wrap_execute<'a>(
        &'a self,
        ctx: ExecuteContext<'a>,
        next: NextExecute<'a>,
    ) -> ExecuteControl<'a> {
        ExecuteControl::future(async move { next.run(ctx).await })
    }
}

struct SubscribeWrapper;
impl Instrumentation for SubscribeWrapper {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::SUBSCRIBE
    }

    fn wrap_subscribe<'a>(
        &'a self,
        ctx: SubscribeContext<'a>,
        next: NextSubscribe<'a>,
    ) -> BoxFuture<'a, Result<subscription::EventStream, ExecutionResponse>> {
        next.run(ctx)
    }
}

struct SyncFieldWrap;
impl FieldWrapper for SyncFieldWrap {
    fn wrap_field<'a>(
        &'a self,
        ctx: FieldWrapContext<'a>,
        next: NextField<'a>,
    ) -> ResolveFuture<'a> {
        next.resolve(ctx)
    }
}
impl Instrumentation for SyncFieldWrap {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::FIELD
    }

    fn field_wrapper(&self) -> Option<&dyn FieldWrapper> {
        Some(self)
    }
}

struct AsyncFieldWrap;
impl FieldWrapper for AsyncFieldWrap {
    fn wrap_field<'a>(
        &'a self,
        ctx: FieldWrapContext<'a>,
        next: NextField<'a>,
    ) -> ResolveFuture<'a> {
        ResolveFuture::pending(async move { next.resolve(ctx).await })
    }
}
impl Instrumentation for AsyncFieldWrap {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::FIELD
    }

    fn field_wrapper(&self) -> Option<&dyn FieldWrapper> {
        Some(self)
    }
}

fn build_schema() -> Schema {
    let items: Vec<Value> = (0..100_i64)
        .map(|i| {
            Value::object([
                ("id", Value::Int(i)),
                ("title", Value::String(format!("Item {i}"))),
                ("score", Value::Int(i * 10)),
                ("active", Value::Boolean(i % 2 == 0)),
            ])
        })
        .collect();
    let items_arc = Arc::new(items);

    SchemaBuilder::new()
        .add_sdl(
            r"
            type Query {
                ping: String!
                items: [Item!]!
            }
            type Item {
                id: Int!
                title: String!
                score: Int!
                active: Boolean!
            }
            type Subscription {
                tick: Int!
            }
            ",
        )
        .sync_resolver("Query", "ping", |_| Ok(Value::from("pong")))
        .sync_resolver("Query", "items", move |_| {
            Ok(Value::List((*items_arc).clone()))
        })
        .sync_subscription("Subscription", "tick", |_| {
            Ok(subscription::event_stream(subscription::iter([Ok(
                Value::Int(1),
            )])))
        })
        .build()
        .expect("valid schema")
}

#[allow(clippy::too_many_lines)]
fn bench_instrumentation(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let schema = build_schema();

    let small_query = "{ ping }";
    let list_query = "{ items { id title score active } }";
    let list_doc = parse(list_query).into_result().unwrap();
    let sub_query = "subscription { tick }";

    let noop_all: Vec<Arc<dyn Instrumentation>> = (0..4)
        .map(|_| Arc::new(NoOpAll) as Arc<dyn Instrumentation>)
        .collect();
    let noop_pv: Vec<Arc<dyn Instrumentation>> = (0..4)
        .map(|_| Arc::new(NoOpParseValidate) as Arc<dyn Instrumentation>)
        .collect();
    let single_pv: Vec<Arc<dyn Instrumentation>> = vec![Arc::new(NoOpParseValidate)];
    let req_state: Vec<Arc<dyn Instrumentation>> = vec![Arc::new(RequestStateHook)];
    let exec_future: Vec<Arc<dyn Instrumentation>> = vec![Arc::new(ExecuteFutureWrapper)];
    let sync_fw: Vec<Arc<dyn Instrumentation>> = vec![Arc::new(SyncFieldWrap)];
    let async_fw: Vec<Arc<dyn Instrumentation>> = vec![Arc::new(AsyncFieldWrap)];
    let pv_plus_timing: Vec<Arc<dyn Instrumentation>> = vec![
        Arc::new(NoOpParseValidate),
        Arc::new(FieldTimingInstrumentation::new(false)),
    ];
    let per_phase_sync: Vec<Arc<dyn Instrumentation>> = vec![
        Arc::new(RequestStateHook),
        Arc::new(ParseWrapper),
        Arc::new(ValidateWrapper),
        Arc::new(ExecuteContinueWrapper),
        Arc::new(SyncFieldWrap),
    ];
    let per_phase_async_exec: Vec<Arc<dyn Instrumentation>> = vec![
        Arc::new(RequestStateHook),
        Arc::new(ParseWrapper),
        Arc::new(ValidateWrapper),
        Arc::new(ExecuteFutureWrapper),
    ];
    let sub_wrap: Vec<Arc<dyn Instrumentation>> = vec![Arc::new(SubscribeWrapper)];

    let mut group = c.benchmark_group("inst_small_query");
    for (name, insts) in [
        ("uninstrumented", Vec::new()),
        ("1_parse_validate_only", single_pv.clone()),
        ("4_noop_narrow_phases", noop_pv.clone()),
        ("4_noop_all_phases", noop_all.clone()),
        ("1_request_state", req_state.clone()),
        ("1_wrap_execute_future", exec_future.clone()),
        ("per_phase_async_exec", per_phase_async_exec.clone()),
        ("per_phase_sync_with_field_wrap", per_phase_sync.clone()),
    ] {
        group.bench_function(name, |b| {
            b.iter(|| {
                let mut req = ExecutionRequest::new(small_query);
                req.instrumentations.clone_from(&insts);
                rt.block_on(async { black_box(execute(&schema, req).await) })
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("inst_list_100");
    for (name, insts) in [
        ("uninstrumented", Vec::new()),
        ("4_noop_narrow_phases", noop_pv),
        ("4_noop_all_phases", noop_all),
        ("pv_plus_field_timing", pv_plus_timing),
        ("1_wrap_execute_future", exec_future),
        ("1_field_wrapper_sync", sync_fw),
        ("1_field_wrapper_async", async_fw),
        ("per_phase_sync_with_field_wrap", per_phase_sync),
    ] {
        let mut req = ExecutionRequest::new(list_query).validate(false);
        req.instrumentations = insts;
        group.bench_function(name, |b| {
            b.iter(|| {
                rt.block_on(async { black_box(execute_document(&schema, &list_doc, &req).await) })
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("inst_subscribe");
    for (name, insts) in [
        ("uninstrumented", Vec::new()),
        ("1_parse_validate_only", single_pv),
        ("1_wrap_subscribe", sub_wrap),
    ] {
        group.bench_function(name, |b| {
            b.iter(|| {
                let mut req = ExecutionRequest::new(sub_query);
                req.instrumentations.clone_from(&insts);
                rt.block_on(async {
                    let mut stream = subscribe(&schema, req).await.unwrap();
                    black_box(stream.next().await)
                })
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_instrumentation);
criterion_main!(benches);
