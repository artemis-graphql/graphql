//! [`OpenTelemetryInstrumentation`] and its configuration types.

use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use artemis_core::{
    BoxFuture, EventStream, ExecuteContext, ExecuteControl, ExecutionResponse, FieldDef,
    FieldError, FieldWrapContext, FieldWrapper, GraphQLError, Instrumentation,
    InstrumentationPhases, NextExecute, NextField, NextParse, NextSubscribe, NextValidate,
    ObjectType, ParseContext, ParseResult, PathSegment, RequestAction, RequestContext,
    RequestEndContext, ResolveFuture, ResolvedValue, SubscribeContext, TypeRef, ValidateContext,
    ValidateResult, Value,
};
use artemis_parser as ast;
use opentelemetry::global::{self, BoxedTracer};
use opentelemetry::trace::{FutureExt, Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue, StringValue};

use crate::lifecycle::{RequestFacts, RequestMode, SpanGuard, SpanHandle, SpanSlot, request_mode};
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
        !matches!(
            self,
            Self::Disabled | Self::MaxDepth(0) | Self::NonTrivialMaxDepth(0)
        )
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

    /// Apply the operation's metadata to the request span: called once per
    /// request through `operation_name`.
    fn apply_operation_metadata(
        &self,
        request_cx: &Context,
        document: &ast::Document,
        requested_op_name: Option<&str>,
        known_op_type: Option<ast::OperationType>,
    ) -> Option<StringValue> {
        let selected = selected_operation(document, requested_op_name);
        let op_type = known_op_type.or_else(|| selected.map(|op| op.operation_type));
        let op_name = requested_op_name
            .or_else(|| selected.and_then(|op| op.name.as_ref().map(ast::Name::as_str)));

        let op_name_val = op_name.map(|name| StringValue::from(Arc::<str>::from(name)));

        let span = request_cx.span();
        if !span.is_recording() {
            return op_name_val;
        }
        if let Some(ty) = op_type {
            let ty_str = op_type_str(ty);
            span.set_attribute(KeyValue::new(semconv::GRAPHQL_OPERATION_TYPE, ty_str));
            if let (Some(name), Some(name_val)) = (op_name, op_name_val.as_ref()) {
                span.set_attribute(KeyValue::new(
                    semconv::GRAPHQL_OPERATION_NAME,
                    name_val.clone(),
                ));
                if self.options.include_operation_name_in_span_name {
                    let mut full = String::with_capacity(ty_str.len() + 1 + name.len());
                    full.push_str(ty_str);
                    full.push(' ');
                    full.push_str(name);
                    span.update_name(full);
                } else {
                    span.update_name(ty_str);
                }
            } else {
                span.update_name(ty_str);
            }
        } else if let Some(name_val) = op_name_val.as_ref() {
            span.set_attribute(KeyValue::new(
                semconv::GRAPHQL_OPERATION_NAME,
                name_val.clone(),
            ));
        }

        if self.options.document_recording == DocumentRecording::Sanitized {
            span.set_attribute(KeyValue::new(
                semconv::GRAPHQL_DOCUMENT,
                sanitize_document(document),
            ));
        }
        op_name_val
    }

    /// The operation name shared by the request span and its phase spans,
    /// applying the metadata on the first call of the request.
    fn operation_name(
        &self,
        request: &TracedRequest,
        document: &ast::Document,
        requested_op_name: Option<&str>,
        known_op_type: Option<ast::OperationType>,
    ) -> Option<StringValue> {
        request
            .operation_name
            .get_or_init(|| {
                self.apply_operation_metadata(
                    &request.request_cx,
                    document,
                    requested_op_name,
                    known_op_type,
                )
            })
            .clone()
    }

    /// Start a phase span (child of the request span) with no context attach.
    fn start_detached(
        &self,
        request: &TracedRequest,
        name: &'static str,
    ) -> SpanGuard<SpanHandle<T::Span>> {
        let span = self
            .tracer
            .span_builder(name)
            .with_kind(SpanKind::Internal)
            .start_with_context(&self.tracer, &request.request_cx);
        SpanGuard::open(SpanHandle::Detached(span))
    }
}

struct CachedFieldMeta {
    parent_ptr: usize,
    field_ptr: usize,
    parent_type: StringValue,
    field_name: StringValue,
    return_type: StringValue,
}

/// Per-request state, set in `on_request_start` for the
/// [`RequestMode::Traced`] and [`RequestMode::PassThrough`] modes (none for
/// [`RequestMode::Skip`], which opts out of every hook).
enum RequestTrace {
    Traced(TracedRequest),
    /// The caller's context, attached while resolvers run.
    PassThrough(Context),
}

struct TracedRequest {
    /// `parent.with_span(request span)`.
    request_cx: Context,
    /// `graphql.operation.name`, set (and the request span's metadata
    /// applied) by the first hook that knows the document; later callers
    /// wait for it.
    operation_name: OnceLock<Option<StringValue>>,
    field_meta: Mutex<Vec<CachedFieldMeta>>,
}

impl TracedRequest {
    fn new(request_cx: Context) -> Self {
        Self {
            request_cx,
            operation_name: OnceLock::new(),
            field_meta: Mutex::new(Vec::new()),
        }
    }

    fn field_meta_values(
        &self,
        parent_type: &ObjectType,
        field_def: &FieldDef,
    ) -> (StringValue, StringValue, StringValue) {
        const MAX_CACHED_FIELDS: usize = 64;
        let parent_ptr = std::ptr::from_ref(parent_type) as usize;
        let field_ptr = std::ptr::from_ref(field_def) as usize;
        let mut cache = self
            .field_meta
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in cache.iter() {
            if entry.field_ptr == field_ptr
                && entry.parent_ptr == parent_ptr
                && entry.parent_type.as_str() == parent_type.name
                && entry.field_name.as_str() == field_def.name
            {
                return (
                    entry.parent_type.clone(),
                    entry.field_name.clone(),
                    entry.return_type.clone(),
                );
            }
        }
        let parent_val = StringValue::from(Arc::<str>::from(parent_type.name.as_str()));
        let field_val = StringValue::from(Arc::<str>::from(field_def.name.as_str()));
        let return_val = StringValue::from(format_type_ref_arc(&field_def.ty));
        if cache.len() < MAX_CACHED_FIELDS {
            cache.push(CachedFieldMeta {
                parent_ptr,
                field_ptr,
                parent_type: parent_val.clone(),
                field_name: field_val.clone(),
                return_type: return_val.clone(),
            });
        }
        (parent_val, field_val, return_val)
    }

    /// Parent of a field span: the span current while the field resolves
    /// (the execute / event span, attached by `wrap_execute`), or the request
    /// span if nothing valid is current.
    fn field_parent<R>(&self, f: impl FnOnce(&Context) -> R) -> R {
        Context::map_current(|cx| {
            if cx.span().span_context().is_valid() {
                f(cx)
            } else {
                f(&self.request_cx)
            }
        })
    }
}

/// End a field span for `res`.
fn finish_field<H: SpanSlot>(
    mut guard: SpanGuard<H>,
    res: &Result<ResolvedValue, FieldError>,
    path: &Arc<str>,
) {
    match res {
        Ok(_) => guard.complete(),
        Err(err) => {
            record_field_error(guard.slot_mut(), err, path);
            guard.fail();
        }
    }
}

/// End a phase span for `errors`.
fn finish_with_errors<H: SpanSlot>(
    mut guard: SpanGuard<H>,
    error_type: &'static str,
    errors: &[GraphQLError],
) {
    if errors.is_empty() {
        guard.complete();
    } else {
        record_errors(guard.slot_mut(), error_type, errors);
        guard.fail();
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
        let Some(RequestTrace::Traced(state)) = ctx.state::<RequestTrace>() else {
            return next.resolve(ctx);
        };

        let parent_name = ctx.resolve.parent_type.name.as_str();
        let field_name = ctx.resolve.field_def.name.as_str();
        let mut span_name = String::with_capacity(parent_name.len() + 1 + field_name.len());
        span_name.push_str(parent_name);
        span_name.push('.');
        span_name.push_str(field_name);

        let (parent_val, field_val, return_val) =
            state.field_meta_values(ctx.resolve.parent_type, ctx.resolve.field_def);
        let path_arc = format_path_arc(ctx.resolve.path);
        let attrs = vec![
            KeyValue::new(semconv::GRAPHQL_FIELD_PARENT_TYPE, parent_val),
            KeyValue::new(semconv::GRAPHQL_FIELD_NAME, field_val),
            KeyValue::new(semconv::GRAPHQL_FIELD_RETURN_TYPE, return_val),
            KeyValue::new(
                semconv::GRAPHQL_FIELD_PATH,
                StringValue::from(Arc::clone(&path_arc)),
            ),
        ];
        let builder = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs);

        // Route A. Default property lookups and built-in introspection run no
        // user resolver code: keep the span detached (no `BoxedSpan` +
        // `Arc<Mutex>` in a `Context`, no thread-local `attach`), and move it
        // into a context only if an inner wrapper returns `Pending`.
        // Route B. A custom resolver sees the field span as current, both
        // while `next.resolve` runs and on every poll of its future.
        // Either way the guard exists before any code that can unwind runs.
        if !ctx.has_custom_resolver {
            let span =
                state.field_parent(|parent| builder.start_with_context(&self.tracer, parent));
            let mut guard = SpanGuard::open(SpanHandle::Detached(span));
            return match next.resolve(ctx) {
                ResolveFuture::Ready(res) => {
                    finish_field(guard, &res, &path_arc);
                    ResolveFuture::Ready(res)
                }
                ResolveFuture::Pending(inner) => {
                    let field_cx = state.field_parent(|parent| guard.slot_mut().attach_to(parent));
                    ResolveFuture::Pending(Box::pin(async move {
                        let res = inner.with_context(field_cx).await;
                        finish_field(guard, &res, &path_arc);
                        res
                    }))
                }
            };
        }

        let field_cx = state.field_parent(|parent| {
            let span = builder.start_with_context(&self.tracer, parent);
            parent.with_span(span)
        });
        let guard = SpanGuard::open(field_cx.clone());
        let fut = {
            let _attach = field_cx.clone().attach();
            next.resolve(ctx)
        };
        match fut {
            ResolveFuture::Ready(res) => {
                finish_field(guard, &res, &path_arc);
                ResolveFuture::Ready(res)
            }
            ResolveFuture::Pending(inner) => ResolveFuture::Pending(Box::pin(async move {
                let res = inner.with_context(field_cx).await;
                finish_field(guard, &res, &path_arc);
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
        let mut builder = self
            .tracer
            .span_builder(semconv::DEFAULT_OPERATION_SPAN_NAME)
            .with_kind(SpanKind::Server);

        let has_op = ctx.operation_name().is_some();
        let has_raw_doc =
            self.options.document_recording == DocumentRecording::Raw && !ctx.query().is_empty();
        if has_op || has_raw_doc {
            let mut attrs = Vec::with_capacity(usize::from(has_op) + usize::from(has_raw_doc));
            if let Some(op_name) = ctx.operation_name() {
                attrs.push(KeyValue::new(
                    semconv::GRAPHQL_OPERATION_NAME,
                    op_name.to_owned(),
                ));
            }
            if has_raw_doc {
                attrs.push(KeyValue::new(
                    semconv::GRAPHQL_DOCUMENT,
                    ctx.query().to_owned(),
                ));
            }
            builder = builder.with_attributes(attrs);
        }

        let span = builder.start_with_context(&self.tracer, &parent_cx);
        let facts = RequestFacts {
            span_valid: span.span_context().is_valid(),
            span_recording: span.is_recording(),
            parent_valid: parent_cx.span().span_context().is_valid(),
            parent_suppressed: parent_cx.is_telemetry_suppressed(),
        };
        match request_mode(facts) {
            RequestMode::Traced => {
                let request_cx = parent_cx.with_span(span);
                // Expose the request span's context via `RequestData` as an
                // explicit fallback for resolvers that cannot use task-local
                // `Context::current()`.
                ctx.data_mut()
                    .insert(RequestTraceContext(request_cx.clone()));
                ctx.set_state(RequestTrace::Traced(TracedRequest::new(request_cx)));
                RequestAction::Continue
            }
            RequestMode::PassThrough => {
                // The span carries nothing (`end()` on an invalid,
                // non-recording span exports nothing); the caller's context
                // does.
                drop(span);
                ctx.data_mut()
                    .insert(RequestTraceContext(parent_cx.clone()));
                ctx.set_state(RequestTrace::PassThrough(parent_cx));
                RequestAction::Continue
            }
            RequestMode::Skip => {
                // A no-op tracer and nothing to carry: opt out of the
                // remaining hooks so `artemis-core` stays on its
                // uninstrumented fast path.
                ctx.data_mut().insert(RequestTraceContext(parent_cx));
                RequestAction::Skip
            }
        }
    }

    fn wrap_parse<'a>(&'a self, ctx: ParseContext<'a>, next: NextParse<'a>) -> ParseResult {
        let Some(RequestTrace::Traced(state)) = ctx.state::<RequestTrace>() else {
            return next.run(ctx);
        };
        let guard = self.start_detached(state, semconv::SPAN_PARSE);
        let res = next.run(ctx);
        match &res.result {
            Ok(doc) => {
                // If validation will be skipped (e.g. cached validated doc or
                // `validate: false`), apply the metadata now.
                if res.validated {
                    let _ = self.operation_name(state, doc, ctx.operation_name, None);
                }
                guard.complete();
            }
            Err(errs) => finish_with_errors(guard, semconv::ERROR_TYPE_PARSE, errs),
        }
        res
    }

    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        let Some(RequestTrace::Traced(state)) = ctx.state::<RequestTrace>() else {
            return next.run(ctx);
        };
        let _ = self.operation_name(state, ctx.document, ctx.operation_name, None);
        let guard = self.start_detached(state, semconv::SPAN_VALIDATE);
        let res = next.run(ctx);
        finish_with_errors(guard, semconv::ERROR_TYPE_VALIDATE, &res.errors);
        res
    }

    fn wrap_subscribe<'a>(
        &'a self,
        ctx: SubscribeContext<'a>,
        next: NextSubscribe<'a>,
    ) -> BoxFuture<'a, Result<EventStream, ExecutionResponse>> {
        let state = match ctx.state::<RequestTrace>() {
            Some(RequestTrace::Traced(state)) => state,
            Some(RequestTrace::PassThrough(parent_cx)) => {
                let parent_cx = parent_cx.clone();
                return Box::pin(async move { next.run(ctx).with_context(parent_cx).await });
            }
            None => return next.run(ctx),
        };
        let cached_op_name = self.operation_name(
            state,
            ctx.document,
            ctx.operation_name,
            Some(ctx.operation.operation_type),
        );
        let op_name_val = cached_op_name.or_else(|| {
            ctx.operation_name
                .or_else(|| ctx.operation.name.as_ref().map(ast::Name::as_str))
                .map(|name| StringValue::from(Arc::<str>::from(name)))
        });
        let mut attrs = Vec::with_capacity(1 + usize::from(op_name_val.is_some()));
        attrs.push(KeyValue::new(
            semconv::GRAPHQL_OPERATION_TYPE,
            op_type_str(ctx.operation.operation_type),
        ));
        if let Some(name_val) = op_name_val {
            attrs.push(KeyValue::new(semconv::GRAPHQL_OPERATION_NAME, name_val));
        }

        let span = self
            .tracer
            .span_builder(semconv::SPAN_SUBSCRIBE)
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs)
            .start_with_context(&self.tracer, &state.request_cx);
        let sub_cx = state.request_cx.with_span(span);
        let guard = SpanGuard::open(sub_cx.clone());

        Box::pin(async move {
            let res = next.run(ctx).with_context(sub_cx).await;
            match &res {
                Ok(_) => guard.complete(),
                Err(resp) => finish_with_errors(guard, semconv::ERROR_TYPE_SUBSCRIBE, &resp.errors),
            }
            res
        })
    }

    fn wrap_execute<'a>(
        &'a self,
        ctx: ExecuteContext<'a>,
        next: NextExecute<'a>,
    ) -> ExecuteControl<'a> {
        let state = match ctx.state::<RequestTrace>() {
            Some(RequestTrace::Traced(state)) => state,
            Some(RequestTrace::PassThrough(parent_cx)) => {
                let parent_cx = parent_cx.clone();
                return ExecuteControl::future(async move {
                    next.run(ctx).with_context(parent_cx).await
                });
            }
            None => return ExecuteControl::Continue(ctx, next),
        };
        let op_name_val = self.operation_name(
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

        let mut attrs = Vec::with_capacity(1 + usize::from(op_name_val.is_some()));
        attrs.push(KeyValue::new(
            semconv::GRAPHQL_OPERATION_TYPE,
            op_type_str(ctx.info.operation_type),
        ));
        if let Some(name_val) = op_name_val {
            attrs.push(KeyValue::new(semconv::GRAPHQL_OPERATION_NAME, name_val));
        }

        let span = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Internal)
            .with_attributes(attrs)
            .start_with_context(&self.tracer, &state.request_cx);
        let exec_cx = state.request_cx.with_span(span);
        let guard = SpanGuard::open(exec_cx.clone());

        ExecuteControl::future(async move {
            let resp = next.run(ctx).with_context(exec_cx).await;
            finish_with_errors(guard, semconv::ERROR_TYPE_EXECUTE, &resp.errors);
            resp
        })
    }

    #[inline]
    fn field_wrapper(&self) -> Option<&dyn FieldWrapper> {
        self.options.field_spans.is_enabled().then_some(self)
    }

    #[inline]
    fn has_field_callbacks(&self) -> bool {
        false
    }

    fn on_request_end(
        &self,
        ctx: &RequestEndContext<'_>,
        response: Option<&mut ExecutionResponse>,
    ) {
        let Some(RequestTrace::Traced(state)) = ctx.state::<RequestTrace>() else {
            return;
        };
        // artemis-core runs exactly one of `on_request_end` and
        // `on_request_cancelled` after `Continue`, so the request span is
        // `Open` here (spec/RequestTrace.tla, RequestEndedOnce).
        let guard = SpanGuard::open(state.request_cx.clone());
        let errors = response.map_or(&[][..], |resp| &resp.errors[..]);
        finish_with_errors(guard, semconv::ERROR_TYPE_REQUEST, errors);
    }

    fn on_request_cancelled(&self, ctx: &RequestEndContext<'_>) {
        let Some(RequestTrace::Traced(state)) = ctx.state::<RequestTrace>() else {
            return;
        };
        // Dropping the open guard ends the span with `graphql.cancelled`.
        drop(SpanGuard::open(state.request_cx.clone()));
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

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn format_usize_bytes(mut n: usize, buf: &mut [u8; 20]) -> &[u8] {
    if n == 0 {
        buf[19] = b'0';
        return &buf[19..];
    }
    let mut i = 20;
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    &buf[i..]
}

fn format_path_arc(path: &[PathSegment]) -> Arc<str> {
    if path.is_empty() {
        return Arc::from("");
    }
    if let [PathSegment::Field(name)] = path {
        return Arc::from(name.as_str());
    }
    let mut stack_buf = [0u8; 128];
    let mut pos = 0usize;
    let mut overflow = false;
    for (i, seg) in path.iter().enumerate() {
        if i > 0 {
            if pos < stack_buf.len() {
                stack_buf[pos] = b'.';
                pos += 1;
            } else {
                overflow = true;
                break;
            }
        }
        match seg {
            PathSegment::Field(name) => {
                let bytes = name.as_bytes();
                if pos + bytes.len() <= stack_buf.len() {
                    stack_buf[pos..pos + bytes.len()].copy_from_slice(bytes);
                    pos += bytes.len();
                } else {
                    overflow = true;
                    break;
                }
            }
            PathSegment::Index(idx) => {
                let mut num_buf = [0u8; 20];
                let num_bytes = format_usize_bytes(*idx, &mut num_buf);
                if pos + num_bytes.len() <= stack_buf.len() {
                    stack_buf[pos..pos + num_bytes.len()].copy_from_slice(num_bytes);
                    pos += num_bytes.len();
                } else {
                    overflow = true;
                    break;
                }
            }
        }
    }
    if !overflow && let Ok(s) = std::str::from_utf8(&stack_buf[..pos]) {
        return Arc::from(s);
    }
    Arc::from(format_path(path))
}

fn write_type_ref(out: &mut String, ty: &TypeRef) {
    match ty {
        TypeRef::Named(name) => out.push_str(name),
        TypeRef::List(inner) => {
            out.push('[');
            write_type_ref(out, inner);
            out.push(']');
        }
        TypeRef::NonNull(inner) => {
            write_type_ref(out, inner);
            out.push('!');
        }
    }
}

fn format_type_ref_arc(ty: &TypeRef) -> Arc<str> {
    if let TypeRef::Named(name) = ty {
        return Arc::from(name.as_str());
    }
    let mut out = String::with_capacity(24);
    write_type_ref(&mut out, ty);
    Arc::from(out.as_str())
}

fn format_path(path: &[PathSegment]) -> String {
    let mut cap = path.len().saturating_sub(1);
    for seg in path {
        cap += match seg {
            PathSegment::Field(name) => name.len(),
            PathSegment::Index(_) => 4,
        };
    }
    let mut out = String::with_capacity(cap);
    for (i, seg) in path.iter().enumerate() {
        if i > 0 {
            out.push('.');
        }
        match seg {
            PathSegment::Field(name) => out.push_str(name),
            PathSegment::Index(idx) => {
                let mut num_buf = [0u8; 20];
                let num_bytes = format_usize_bytes(*idx, &mut num_buf);
                if let Ok(s) = std::str::from_utf8(num_bytes) {
                    out.push_str(s);
                }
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

fn record_errors(span: &mut impl SpanSlot, error_type: &'static str, errors: &[GraphQLError]) {
    if errors.is_empty() {
        return;
    }
    span.set_attribute(KeyValue::new(semconv::ERROR_TYPE, error_type));
    span.set_status(Status::error(Cow::Owned(errors[0].message.clone())));
    for err in errors {
        span.add_event(semconv::EVENT_GRAPHQL_ERROR, error_event_attrs(err));
    }
}

fn field_error_event_attrs(err: &FieldError, path: &Arc<str>) -> Vec<KeyValue> {
    let mut attrs = Vec::with_capacity(3);
    attrs.push(KeyValue::new(
        semconv::EXCEPTION_MESSAGE,
        err.message.clone(),
    ));
    if !path.is_empty() {
        attrs.push(KeyValue::new(
            semconv::GRAPHQL_ERROR_PATH,
            StringValue::from(Arc::clone(path)),
        ));
    }
    if let Some(code) = err.extensions.get("code").and_then(Value::as_str) {
        attrs.push(KeyValue::new(semconv::GRAPHQL_ERROR_CODE, code.to_owned()));
    }
    attrs
}

fn record_field_error(span: &mut impl SpanSlot, err: &FieldError, path: &Arc<str>) {
    span.set_attribute(KeyValue::new(
        semconv::ERROR_TYPE,
        semconv::ERROR_TYPE_FIELD,
    ));
    span.set_status(Status::error(Cow::Owned(err.message.clone())));
    span.add_event(
        semconv::EVENT_GRAPHQL_ERROR,
        field_error_event_attrs(err, path),
    );
}
