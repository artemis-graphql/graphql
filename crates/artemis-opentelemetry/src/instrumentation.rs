//! [`OpenTelemetryInstrumentation`] and its configuration types.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use artemis_core::{
    BoxFuture, EventStream, ExecuteContext, ExecuteControl, ExecutionResponse, FieldDef,
    FieldError, FieldWrapContext, FieldWrapper, GraphQLError, Instrumentation,
    InstrumentationPhases, NextExecute, NextField, NextParse, NextSubscribe, NextValidate,
    ObjectType, ParseContext, ParseResult, PathSegment, RequestAction, RequestContext,
    RequestEndContext, ResolveFuture, SubscribeContext, ValidateContext, ValidateResult, Value,
};
use artemis_parser as ast;
use opentelemetry::global::{self, BoxedTracer};
use opentelemetry::trace::{FutureExt, Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue};

use crate::propagation::{RequestTraceContext, resolve_parent_context};
use crate::sanitize::sanitize_document;
use crate::semconv;

/// Metadata passed to a custom [`FieldSpans::Custom`] predicate.
#[derive(Clone, Copy)]
pub struct FieldSpanFilter<'a> {
    /// Concrete parent object type.
    pub parent_type: &'a ObjectType,
    /// Schema field definition.
    pub field_def: &'a FieldDef,
    /// `true` when this field has a registered custom resolver (not the default
    /// property lookup or introspection).
    pub has_custom_resolver: bool,
    /// GraphQL field nesting depth (`1` for root fields, ignoring list indices).
    pub depth: usize,
}

/// Predicate deciding whether a field gets its own OpenTelemetry span.
pub type FieldSpanFilterFn = Arc<dyn Fn(&FieldSpanFilter<'_>) -> bool + Send + Sync>;

/// Controls which GraphQL fields receive child spans under `graphql.execute` /
/// `graphql.subscription.event`.
///
/// Field spans are **off by default** ([`FieldSpans::Disabled`]) because
/// creating a span per resolved field adds significant overhead on list-heavy
/// queries. When disabled, `artemis-core` keeps its zero-overhead per-field
/// fast paths completely intact.
#[derive(Clone, Default)]
pub enum FieldSpans {
    /// Emit no per-field spans (default).
    #[default]
    Disabled,
    /// Emit spans only for fields backed by a custom registered resolver
    /// (skipping default property lookups and introspection).
    NonTrivial,
    /// Emit spans for all fields at nesting depth `<= max_depth` (root fields
    /// have depth `1`; list indices do not increase depth).
    MaxDepth(usize),
    /// Emit spans only for custom-resolved fields at nesting depth `<= max_depth`.
    NonTrivialMaxDepth(usize),
    /// Emit a span for every resolved field.
    All,
    /// Emit spans for fields matching a user-supplied predicate.
    Custom(FieldSpanFilterFn),
}

impl fmt::Debug for FieldSpans {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("Disabled"),
            Self::NonTrivial => f.write_str("NonTrivial"),
            Self::MaxDepth(d) => f.debug_tuple("MaxDepth").field(d).finish(),
            Self::NonTrivialMaxDepth(d) => f.debug_tuple("NonTrivialMaxDepth").field(d).finish(),
            Self::All => f.write_str("All"),
            Self::Custom(_) => f.write_str("Custom(..)"),
        }
    }
}

impl FieldSpans {
    #[inline]
    const fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    #[inline]
    fn matches(
        &self,
        parent_type: &ObjectType,
        field_def: &FieldDef,
        has_custom_resolver: bool,
        depth: usize,
    ) -> bool {
        match self {
            Self::Disabled => false,
            Self::NonTrivial => has_custom_resolver,
            Self::MaxDepth(max) => depth <= *max,
            Self::NonTrivialMaxDepth(max) => has_custom_resolver && depth <= *max,
            Self::All => true,
            Self::Custom(pred) => pred(&FieldSpanFilter {
                parent_type,
                field_def,
                has_custom_resolver,
                depth,
            }),
        }
    }
}

/// Controls whether and how the `graphql.document` span attribute is recorded.
///
/// Defaults to [`DocumentRecording::Off`] because raw GraphQL documents can
/// carry sensitive literal arguments (passwords, emails, IDs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DocumentRecording {
    /// Do not record `graphql.document` (default).
    #[default]
    Off,
    /// Record `graphql.document` after redacting string, integer, and float
    /// literal values to `?` via AST printing (omitted on parse errors).
    Sanitized,
    /// Record the raw GraphQL document source text verbatim.
    Raw,
}

/// Configuration options for [`OpenTelemetryInstrumentation`].
#[derive(Clone, Default)]
pub struct OpenTelemetryOptions {
    field_spans: FieldSpans,
    document_recording: DocumentRecording,
    include_operation_name_in_span_name: bool,
}

impl fmt::Debug for OpenTelemetryOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenTelemetryOptions")
            .field("field_spans", &self.field_spans)
            .field("document_recording", &self.document_recording)
            .field(
                "include_operation_name_in_span_name",
                &self.include_operation_name_in_span_name,
            )
            .finish()
    }
}

impl OpenTelemetryOptions {
    /// Default options: no field spans, document recording off, semantic
    /// convention span names (`{graphql.operation.type}`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure opt-in field spans.
    pub fn field_spans(mut self, field_spans: FieldSpans) -> Self {
        self.field_spans = field_spans;
        self
    }

    /// Configure `graphql.document` recording (default [`DocumentRecording::Off`]).
    pub const fn document_recording(mut self, recording: DocumentRecording) -> Self {
        self.document_recording = recording;
        self
    }

    /// When `true` and `graphql.operation.name` is present, name the root
    /// server span `{graphql.operation.type} {graphql.operation.name}` instead
    /// of `{graphql.operation.type}`.
    ///
    /// Defaults to `false` per the OpenTelemetry GraphQL semantic conventions
    /// (operation names are client-supplied and can increase span-name
    /// cardinality).
    pub const fn include_operation_name_in_span_name(mut self, include: bool) -> Self {
        self.include_operation_name_in_span_name = include;
        self
    }
}

/// [`artemis_core::Instrumentation`] emitting OpenTelemetry spans for GraphQL
/// requests, phases, subscriptions, and optional field resolutions.
///
/// Generic over any [`opentelemetry::trace::Tracer`] (defaulting to
/// [`opentelemetry::global::BoxedTracer`] via
/// [`OpenTelemetryInstrumentation::global`]).
pub struct OpenTelemetryInstrumentation<T = BoxedTracer> {
    tracer: T,
    options: OpenTelemetryOptions,
}

impl<T: fmt::Debug> fmt::Debug for OpenTelemetryInstrumentation<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenTelemetryInstrumentation")
            .field("tracer", &self.tracer)
            .field("options", &self.options)
            .finish()
    }
}

impl OpenTelemetryInstrumentation<BoxedTracer> {
    /// Create an instrumentation backed by the global OpenTelemetry tracer
    /// (`opentelemetry::global::tracer("artemis-opentelemetry")`).
    pub fn global() -> Self {
        Self::new(global::tracer("artemis-opentelemetry"))
    }

    /// Create an instrumentation backed by the global OpenTelemetry tracer
    /// with custom [`OpenTelemetryOptions`].
    pub fn global_with_options(options: OpenTelemetryOptions) -> Self {
        Self::with_options(global::tracer("artemis-opentelemetry"), options)
    }
}

impl<T> OpenTelemetryInstrumentation<T>
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    /// Create an instrumentation backed by `tracer` with default options.
    pub fn new(tracer: T) -> Self {
        Self {
            tracer,
            options: OpenTelemetryOptions::default(),
        }
    }

    /// Create an instrumentation backed by `tracer` with explicit `options`.
    pub const fn with_options(tracer: T, options: OpenTelemetryOptions) -> Self {
        Self { tracer, options }
    }

    /// Configure opt-in field spans.
    pub fn field_spans(mut self, field_spans: FieldSpans) -> Self {
        self.options.field_spans = field_spans;
        self
    }

    /// Configure `graphql.document` recording (default [`DocumentRecording::Off`]).
    pub const fn document_recording(mut self, recording: DocumentRecording) -> Self {
        self.options.document_recording = recording;
        self
    }

    /// Configure whether the root span name includes `graphql.operation.name`.
    pub const fn include_operation_name_in_span_name(mut self, include: bool) -> Self {
        self.options.include_operation_name_in_span_name = include;
        self
    }

    /// Active configuration options.
    pub const fn options(&self) -> &OpenTelemetryOptions {
        &self.options
    }

    fn populate_operation_metadata(
        &self,
        state: &OtelRequestState,
        document: &ast::Document,
        requested_op_name: Option<&str>,
        known_op_type: Option<ast::OperationType>,
    ) {
        if state.op_metadata_set.swap(true, Ordering::AcqRel) {
            return;
        }
        let selected = selected_operation(document, requested_op_name);
        let op_type = known_op_type.or_else(|| selected.map(|op| op.operation_type));
        let op_name = requested_op_name
            .or_else(|| selected.and_then(|op| op.name.as_ref().map(ast::Name::as_str)));

        let span = state.request_cx.span();
        if let Some(ty) = op_type {
            let ty_str = op_type_str(ty);
            span.set_attribute(KeyValue::new(semconv::GRAPHQL_OPERATION_TYPE, ty_str));
            if let Some(name) = op_name {
                span.set_attribute(KeyValue::new(
                    semconv::GRAPHQL_OPERATION_NAME,
                    name.to_owned(),
                ));
                if self.options.include_operation_name_in_span_name {
                    span.update_name(format!("{ty_str} {name}"));
                } else {
                    span.update_name(ty_str);
                }
            } else {
                span.update_name(ty_str);
            }
        } else if let Some(name) = op_name {
            span.set_attribute(KeyValue::new(
                semconv::GRAPHQL_OPERATION_NAME,
                name.to_owned(),
            ));
        }

        if self.options.document_recording == DocumentRecording::Sanitized {
            span.set_attribute(KeyValue::new(
                semconv::GRAPHQL_DOCUMENT,
                sanitize_document(document),
            ));
        }
    }
}

struct OtelRequestState {
    request_cx: Context,
    op_metadata_set: AtomicBool,
}

/// RAII guard guaranteeing a child span is ended even if its async future is
/// dropped (cancelled) or unwinds.
struct SpanEndGuard {
    cx: Context,
    ended: bool,
}

impl SpanEndGuard {
    const fn new(cx: Context) -> Self {
        Self { cx, ended: false }
    }

    fn finish_ok(mut self) {
        self.ended = true;
        self.cx.span().end();
    }

    fn finish_errors(mut self, error_type: &'static str, errors: &[GraphQLError]) {
        self.ended = true;
        record_errors(&self.cx, error_type, errors);
        self.cx.span().end();
    }

    fn finish_field_error(mut self, err: &FieldError, path: &[PathSegment]) {
        self.ended = true;
        record_field_error(&self.cx, err, path);
        self.cx.span().end();
    }
}

impl Drop for SpanEndGuard {
    fn drop(&mut self) {
        if !self.ended {
            let span = self.cx.span();
            span.set_attribute(KeyValue::new(semconv::GRAPHQL_CANCELLED, true));
            span.end();
        }
    }
}

impl<T> FieldWrapper for OpenTelemetryInstrumentation<T>
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    #[inline]
    fn wraps_field(
        &self,
        parent_type: &ObjectType,
        field_def: &FieldDef,
        has_custom_resolver: bool,
        depth: usize,
    ) -> bool {
        self.options
            .field_spans
            .matches(parent_type, field_def, has_custom_resolver, depth)
    }

    fn wrap_field<'a>(
        &'a self,
        ctx: FieldWrapContext<'a>,
        next: NextField<'a>,
    ) -> ResolveFuture<'a> {
        let Some(state) = ctx.state::<OtelRequestState>() else {
            return next.resolve(ctx);
        };
        let parent_cx = {
            let current = Context::current();
            if current.span().span_context().is_valid() {
                current
            } else {
                state.request_cx.clone()
            }
        };

        let span_name = format!(
            "{}.{}",
            ctx.resolve.parent_type.name, ctx.resolve.field_def.name
        );
        let path_owned: Vec<PathSegment> = ctx.resolve.path.to_vec();
        let path_str = format_path(&path_owned);
        let attrs = vec![
            KeyValue::new(
                semconv::GRAPHQL_FIELD_PARENT_TYPE,
                ctx.resolve.parent_type.name.clone(),
            ),
            KeyValue::new(
                semconv::GRAPHQL_FIELD_NAME,
                ctx.resolve.field_def.name.clone(),
            ),
            KeyValue::new(
                semconv::GRAPHQL_FIELD_RETURN_TYPE,
                ctx.resolve.field_def.ty.to_string(),
            ),
            KeyValue::new(semconv::GRAPHQL_FIELD_PATH, path_str),
        ];

        let span = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs)
            .start_with_context(&self.tracer, &parent_cx);
        let field_cx = parent_cx.with_span(span);

        // Attach while calling `next.resolve(ctx)` so synchronous resolvers
        // (and async resolver setup before the first `.await`) observe this
        // field span as `Context::current()`.
        let fut = {
            let _attach = field_cx.clone().attach();
            next.resolve(ctx)
        };

        match fut {
            ResolveFuture::Ready(res) => {
                if let Err(ref err) = res {
                    record_field_error(&field_cx, err, &path_owned);
                }
                field_cx.span().end();
                ResolveFuture::Ready(res)
            }
            ResolveFuture::Pending(inner) => ResolveFuture::Pending(Box::pin(async move {
                let guard = SpanEndGuard::new(field_cx.clone());
                let res = inner.with_context(field_cx).await;
                match &res {
                    Ok(_) => guard.finish_ok(),
                    Err(err) => guard.finish_field_error(err, &path_owned),
                }
                res
            })),
        }
    }
}

impl<T> Instrumentation for OpenTelemetryInstrumentation<T>
where
    T: Tracer + Send + Sync + 'static,
    T::Span: Send + Sync + 'static,
{
    #[inline]
    fn phases(&self) -> InstrumentationPhases {
        if self.options.field_spans.is_enabled() {
            InstrumentationPhases::ALL
        } else {
            InstrumentationPhases::ALL.without(InstrumentationPhases::FIELD)
        }
    }

    fn on_request_start(&self, ctx: &mut RequestContext<'_>) -> RequestAction {
        let parent_cx = resolve_parent_context(ctx.data());
        let mut attrs = Vec::new();
        if let Some(op_name) = ctx.operation_name() {
            attrs.push(KeyValue::new(
                semconv::GRAPHQL_OPERATION_NAME,
                op_name.to_owned(),
            ));
        }
        if self.options.document_recording == DocumentRecording::Raw && !ctx.query().is_empty() {
            attrs.push(KeyValue::new(
                semconv::GRAPHQL_DOCUMENT,
                ctx.query().to_owned(),
            ));
        }

        let span = self
            .tracer
            .span_builder(semconv::DEFAULT_OPERATION_SPAN_NAME)
            .with_kind(SpanKind::Server)
            .with_attributes(attrs)
            .start_with_context(&self.tracer, &parent_cx);
        let request_cx = parent_cx.with_span(span);

        // Expose the request span's context via `RequestData` as an explicit
        // fallback for resolvers that cannot use task-local `Context::current()`.
        ctx.data_mut()
            .insert(RequestTraceContext(request_cx.clone()));

        ctx.set_state(OtelRequestState {
            request_cx,
            op_metadata_set: AtomicBool::new(false),
        });
        RequestAction::Continue
    }

    fn wrap_parse<'a>(&'a self, ctx: ParseContext<'a>, next: NextParse<'a>) -> ParseResult {
        let Some(state) = ctx.state::<OtelRequestState>() else {
            return next.run(ctx);
        };
        let mut span = self
            .tracer
            .span_builder(semconv::SPAN_PARSE)
            .with_kind(SpanKind::Internal)
            .start_with_context(&self.tracer, &state.request_cx);
        let res = next.run(ctx);
        match &res.result {
            Ok(doc) => {
                // If validation will be skipped (e.g. cached validated doc or
                // `validate: false`), eagerly populate metadata now if unique.
                if res.validated {
                    self.populate_operation_metadata(state, doc, ctx.operation_name, None);
                }
            }
            Err(errs) => {
                record_errors_on_span(&mut span, "graphql.parse", errs);
            }
        }
        span.end();
        res
    }

    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        let Some(state) = ctx.state::<OtelRequestState>() else {
            return next.run(ctx);
        };
        self.populate_operation_metadata(state, ctx.document, ctx.operation_name, None);
        let mut span = self
            .tracer
            .span_builder(semconv::SPAN_VALIDATE)
            .with_kind(SpanKind::Internal)
            .start_with_context(&self.tracer, &state.request_cx);
        let res = next.run(ctx);
        if !res.errors.is_empty() {
            record_errors_on_span(&mut span, "graphql.validate", &res.errors);
        }
        span.end();
        res
    }

    fn wrap_subscribe<'a>(
        &'a self,
        ctx: SubscribeContext<'a>,
        next: NextSubscribe<'a>,
    ) -> BoxFuture<'a, Result<EventStream, ExecutionResponse>> {
        let Some(state) = ctx.state::<OtelRequestState>() else {
            return next.run(ctx);
        };
        self.populate_operation_metadata(
            state,
            ctx.document,
            ctx.operation_name,
            Some(ctx.operation.operation_type),
        );
        let mut attrs = vec![KeyValue::new(
            semconv::GRAPHQL_OPERATION_TYPE,
            op_type_str(ctx.operation.operation_type),
        )];
        let op_name = ctx
            .operation_name
            .or_else(|| ctx.operation.name.as_ref().map(ast::Name::as_str));
        if let Some(name) = op_name {
            attrs.push(KeyValue::new(
                semconv::GRAPHQL_OPERATION_NAME,
                name.to_owned(),
            ));
        }

        let span = self
            .tracer
            .span_builder(semconv::SPAN_SUBSCRIBE)
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs)
            .start_with_context(&self.tracer, &state.request_cx);
        let sub_cx = state.request_cx.with_span(span);

        Box::pin(async move {
            let guard = SpanEndGuard::new(sub_cx.clone());
            let res = next.run(ctx).with_context(sub_cx).await;
            match &res {
                Ok(_) => guard.finish_ok(),
                Err(resp) => guard.finish_errors("graphql.subscribe", &resp.errors),
            }
            res
        })
    }

    fn wrap_execute<'a>(
        &'a self,
        ctx: ExecuteContext<'a>,
        next: NextExecute<'a>,
    ) -> ExecuteControl<'a> {
        let Some(state) = ctx.state::<OtelRequestState>() else {
            return ExecuteControl::Continue(ctx, next);
        };
        self.populate_operation_metadata(
            state,
            ctx.info.document,
            ctx.info.operation_name,
            Some(ctx.info.operation_type),
        );

        let span_name = if ctx.info.operation_type == ast::OperationType::Subscription {
            semconv::SPAN_SUBSCRIPTION_EVENT
        } else {
            semconv::SPAN_EXECUTE
        };

        let mut attrs = vec![KeyValue::new(
            semconv::GRAPHQL_OPERATION_TYPE,
            op_type_str(ctx.info.operation_type),
        )];
        let op_name = ctx.info.operation_name.or_else(|| {
            selected_operation(ctx.info.document, ctx.info.operation_name)
                .and_then(|op| op.name.as_ref().map(ast::Name::as_str))
        });
        if let Some(name) = op_name {
            attrs.push(KeyValue::new(
                semconv::GRAPHQL_OPERATION_NAME,
                name.to_owned(),
            ));
        }

        let span = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs)
            .start_with_context(&self.tracer, &state.request_cx);
        let exec_cx = state.request_cx.with_span(span);

        ExecuteControl::future(async move {
            let guard = SpanEndGuard::new(exec_cx.clone());
            let resp = next.run(ctx).with_context(exec_cx).await;
            if resp.errors.is_empty() {
                guard.finish_ok();
            } else {
                guard.finish_errors("graphql.execution", &resp.errors);
            }
            resp
        })
    }

    #[inline]
    fn field_wrapper(&self) -> Option<&dyn FieldWrapper> {
        self.options.field_spans.is_enabled().then_some(self)
    }

    fn on_request_end(
        &self,
        ctx: &RequestEndContext<'_>,
        response: Option<&mut ExecutionResponse>,
    ) {
        let Some(state) = ctx.state::<OtelRequestState>() else {
            return;
        };
        if let Some(resp) = response
            && !resp.errors.is_empty()
        {
            record_errors(&state.request_cx, "graphql.error", &resp.errors);
        }
        state.request_cx.span().end();
    }

    fn on_request_cancelled(&self, ctx: &RequestEndContext<'_>) {
        let Some(state) = ctx.state::<OtelRequestState>() else {
            return;
        };
        let span = state.request_cx.span();
        span.set_attribute(KeyValue::new(semconv::GRAPHQL_CANCELLED, true));
        span.end();
    }
}

const fn op_type_str(op_type: ast::OperationType) -> &'static str {
    match op_type {
        ast::OperationType::Query => "query",
        ast::OperationType::Mutation => "mutation",
        ast::OperationType::Subscription => "subscription",
    }
}

fn selected_operation<'a>(
    document: &'a ast::Document,
    requested_name: Option<&str>,
) -> Option<&'a ast::OperationDefinition> {
    if let Some(name) = requested_name {
        document.definitions.iter().find_map(|def| match def {
            ast::Definition::Operation(op)
                if op.name.as_ref().map(ast::Name::as_str) == Some(name) =>
            {
                Some(op)
            }
            _ => None,
        })
    } else {
        let mut ops = document.definitions.iter().filter_map(|def| match def {
            ast::Definition::Operation(op) => Some(op),
            _ => None,
        });
        let first = ops.next()?;
        if ops.next().is_some() {
            None
        } else {
            Some(first)
        }
    }
}

fn format_path(path: &[PathSegment]) -> String {
    let mut out = String::new();
    for (i, seg) in path.iter().enumerate() {
        if i > 0 {
            out.push('.');
        }
        match seg {
            PathSegment::Field(name) => out.push_str(name),
            PathSegment::Index(idx) => {
                use std::fmt::Write;
                let _ = write!(out, "{idx}");
            }
        }
    }
    out
}

fn error_event_attrs(err: &GraphQLError) -> Vec<KeyValue> {
    let mut attrs = Vec::with_capacity(3);
    attrs.push(KeyValue::new(
        semconv::EXCEPTION_MESSAGE,
        err.message.clone(),
    ));
    if !err.path.is_empty() {
        attrs.push(KeyValue::new(
            semconv::GRAPHQL_ERROR_PATH,
            format_path(&err.path),
        ));
    }
    if let Some(code) = err.extensions.get("code").and_then(Value::as_str) {
        attrs.push(KeyValue::new(semconv::GRAPHQL_ERROR_CODE, code.to_owned()));
    }
    attrs
}

fn record_errors(cx: &Context, error_type: &'static str, errors: &[GraphQLError]) {
    if errors.is_empty() {
        return;
    }
    let span = cx.span();
    span.set_attribute(KeyValue::new(semconv::ERROR_TYPE, error_type));
    span.set_status(Status::error(Cow::Owned(errors[0].message.clone())));
    for err in errors {
        span.add_event(semconv::EVENT_GRAPHQL_ERROR, error_event_attrs(err));
    }
}

fn record_errors_on_span<S: Span>(span: &mut S, error_type: &'static str, errors: &[GraphQLError]) {
    if errors.is_empty() {
        return;
    }
    span.set_attribute(KeyValue::new(semconv::ERROR_TYPE, error_type));
    span.set_status(Status::error(Cow::Owned(errors[0].message.clone())));
    for err in errors {
        span.add_event(semconv::EVENT_GRAPHQL_ERROR, error_event_attrs(err));
    }
}

fn record_field_error(cx: &Context, err: &FieldError, path: &[PathSegment]) {
    let span = cx.span();
    span.set_attribute(KeyValue::new(semconv::ERROR_TYPE, "graphql.field"));
    span.set_status(Status::error(Cow::Owned(err.message.clone())));
    let mut attrs = Vec::with_capacity(3);
    attrs.push(KeyValue::new(
        semconv::EXCEPTION_MESSAGE,
        err.message.clone(),
    ));
    if !path.is_empty() {
        attrs.push(KeyValue::new(
            semconv::GRAPHQL_ERROR_PATH,
            format_path(path),
        ));
    }
    if let Some(code) = err.extensions.get("code").and_then(Value::as_str) {
        attrs.push(KeyValue::new(semconv::GRAPHQL_ERROR_CODE, code.to_owned()));
    }
    span.add_event(semconv::EVENT_GRAPHQL_ERROR, attrs);
}
