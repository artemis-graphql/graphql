//! A field's `on_field_end` is observed when that field completes, on every
//! route: with no field wrapper, and with a `FieldWrapper` installed (the
//! object-level wrapped path added by PR #59, `execute_compiled_fields_wrapped`,
//! used to run every deferred end only after all async siblings finished).

use std::any::Any;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use artemis_core::{
    ExecutionRequest, FieldInstrumentationContext, FieldWrapContext, FieldWrapper, GraphQLError,
    Instrumentation, InstrumentationPhases, NextField, ResolveFuture, Schema, SchemaBuilder, Value,
    execute,
};

fn schema() -> Schema {
    SchemaBuilder::new()
        .add_sdl("type Query { fast: Int! slow: Int! }")
        .async_resolver("Query", "fast", |_| async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            Ok(Value::Int(1))
        })
        .async_resolver("Query", "slow", |_| async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            Ok(Value::Int(2))
        })
        .build()
        .expect("valid schema")
}

/// Times each field from `on_field_start` to `on_field_end`, and records the
/// order the ends arrive in.
#[derive(Default)]
struct Timer {
    ends: Mutex<Vec<(String, Duration)>>,
}

impl Instrumentation for Timer {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::FIELD
    }

    fn on_field_start(
        &self,
        _ctx: &FieldInstrumentationContext<'_>,
    ) -> Option<Box<dyn Any + Send>> {
        Some(Box::new(Instant::now()))
    }

    fn on_field_end(
        &self,
        ctx: &FieldInstrumentationContext<'_>,
        state: Option<Box<dyn Any + Send>>,
        _result: Result<&Value, &GraphQLError>,
    ) {
        let started = *state
            .and_then(|s| s.downcast::<Instant>().ok())
            .expect("start state");
        self.ends
            .lock()
            .unwrap()
            .push((ctx.response_name.to_owned(), started.elapsed()));
    }
}

/// A pass-through field wrapper (like `artemis-opentelemetry`'s field spans).
struct PassThrough;

impl FieldWrapper for PassThrough {
    fn wrap_field<'a>(
        &'a self,
        ctx: FieldWrapContext<'a>,
        next: NextField<'a>,
    ) -> ResolveFuture<'a> {
        next.resolve(ctx)
    }
}

impl Instrumentation for PassThrough {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::FIELD
    }

    fn has_field_callbacks(&self) -> bool {
        false
    }

    fn field_wrapper(&self) -> Option<&dyn FieldWrapper> {
        Some(self)
    }
}

fn run(with_wrapper: bool) -> Vec<(String, Duration)> {
    let schema = schema();
    let timer = Arc::new(Timer::default());
    let mut req = ExecutionRequest::new("{ fast slow }")
        .with_instrumentation(Arc::clone(&timer) as Arc<dyn Instrumentation>);
    if with_wrapper {
        req = req.with_instrumentation(Arc::new(PassThrough));
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let resp = rt.block_on(execute(&schema, req));
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    std::mem::take(&mut *timer.ends.lock().unwrap())
}

fn assert_fast_ends_first(ends: &[(String, Duration)]) {
    let names: Vec<&str> = ends.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["fast", "slow"],
        "ends in completion order: {ends:?}"
    );
    let fast = ends[0].1;
    let slow = ends[1].1;
    assert!(
        fast < Duration::from_millis(30),
        "the 1 ms field is timed on its own, not with its 60 ms sibling: {ends:?}"
    );
    assert!(slow >= Duration::from_millis(60), "{ends:?}");
}

#[test]
fn field_ends_arrive_when_each_field_completes_without_a_wrapper() {
    assert_fast_ends_first(&run(false));
}

/// Before the fix: `fast` was reported at ~60 ms and after `slow`.
#[test]
fn field_ends_arrive_when_each_field_completes_with_a_wrapper() {
    assert_fast_ends_first(&run(true));
}
