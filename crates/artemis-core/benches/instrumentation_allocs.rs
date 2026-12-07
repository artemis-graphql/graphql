#![allow(missing_docs)]

//! Deterministic allocation-counting and future-size harness for `artemis-core`
//! wrapping instrumentation hooks.
//!
//! Run with:
//! `cargo bench -p artemis-core --bench instrumentation_allocs`

use std::hint::black_box;
use std::mem::size_of_val;
use std::sync::Arc;

use artemis_bench::alloc::{CountingAllocator, measure_allocs, print_alloc_table};
use artemis_core::{
    BoxFuture, ExecuteContext, ExecuteControl, ExecutionRequest, ExecutionResponse,
    FieldTimingInstrumentation, FieldWrapContext, FieldWrapper, Instrumentation,
    InstrumentationPhases, NextExecute, NextField, NextParse, NextSubscribe, NextValidate,
    ParseContext, ParseResult, RequestAction, RequestContext, RequestEndContext, ResolveFuture,
    Schema, SchemaBuilder, SubscribeContext, ValidateContext, ValidateResult, Value, execute,
    execute_document, execute_incremental, subscribe, subscription,
};
use artemis_parser::parse;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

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
fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let schema = build_schema();

    let small_query = "{ ping }";
    let list_query = "{ items { id title score active } }";
    let list_doc = parse(list_query).into_result().unwrap();
    let sub_query = "subscription { tick }";

    println!("=== artemis-core top-level future sizes ===");
    let req_probe = ExecutionRequest::new(small_query);
    println!(
        "  execute()             = {:>5} B",
        size_of_val(&execute(&schema, ExecutionRequest::new(small_query)))
    );
    println!(
        "  execute_document()    = {:>5} B",
        size_of_val(&execute_document(&schema, &list_doc, &req_probe))
    );
    println!(
        "  subscribe()           = {:>5} B",
        size_of_val(&subscribe(&schema, ExecutionRequest::new(sub_query)))
    );
    println!(
        "  execute_incremental() = {:>5} B",
        size_of_val(&execute_incremental(
            &schema,
            ExecutionRequest::new(small_query)
        ))
    );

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

    let mut rows = Vec::new();

    for (name, insts) in [
        ("small: uninstrumented", Vec::new()),
        ("small: 1 parse/validate only", single_pv.clone()),
        ("small: 4 noop (narrow phases)", noop_pv.clone()),
        ("small: 4 noop (all phases)", noop_all.clone()),
        ("small: 1 request state", req_state.clone()),
        ("small: 1 wrap_execute future", exec_future.clone()),
        ("small: per-phase async exec", per_phase_async_exec),
        ("small: per-phase sync + field_wrap", per_phase_sync.clone()),
    ] {
        let mut req = ExecutionRequest::new(small_query);
        req.instrumentations.clone_from(&insts);
        let (_, r) =
            measure_allocs(|| rt.block_on(async { black_box(execute(&schema, req).await) }));
        rows.push((name, 1, r));
    }

    for (name, insts) in [
        ("list_100: uninstrumented", Vec::new()),
        ("list_100: 4 noop (narrow phases)", noop_pv),
        ("list_100: 4 noop (all phases)", noop_all),
        ("list_100: pv + field_timing", pv_plus_timing),
        ("list_100: 1 wrap_execute future", exec_future),
        ("list_100: 1 field_wrapper sync", sync_fw),
        ("list_100: 1 field_wrapper async", async_fw),
        ("list_100: per-phase sync + field_wrap", per_phase_sync),
    ] {
        let mut req = ExecutionRequest::new(list_query).validate(false);
        req.instrumentations = insts;
        let (_, r) = measure_allocs(|| {
            rt.block_on(async { black_box(execute_document(&schema, &list_doc, &req).await) })
        });
        rows.push((name, 401, r));
    }

    for (name, insts) in [
        ("subscribe: uninstrumented", Vec::new()),
        ("subscribe: 1 parse/validate only", single_pv),
        ("subscribe: 1 wrap_subscribe", sub_wrap),
    ] {
        let mut req = ExecutionRequest::new(sub_query);
        req.instrumentations.clone_from(&insts);
        let (_, r) = measure_allocs(|| {
            rt.block_on(async {
                let mut s = subscribe(&schema, req).await.unwrap();
                black_box(s.next().await)
            })
        });
        rows.push((name, 1, r));
    }

    println!("\n=== artemis-core instrumentation deterministic allocation report ===");
    print_alloc_table(&rows);
}
