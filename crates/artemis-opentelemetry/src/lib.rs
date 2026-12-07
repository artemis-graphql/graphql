//! OpenTelemetry tracing instrumentation for Artemis GraphQL servers.
//!
//! `artemis-opentelemetry` is an optional first-party crate that depends only
//! on the `opentelemetry` API crate (never an SDK or exporter), built entirely
//! on [`artemis_core::Instrumentation`].
//!
//! # Spans
//!
//! - **Request span** (`SpanKind::Server`): named `{graphql.operation.type}`
//!   (`"query"`, `"mutation"`, `"subscription"`, or `"GraphQL Operation"` when
//!   unavailable), with `graphql.operation.type`, `graphql.operation.name`,
//!   and opt-in `graphql.document`.
//! - **Phase spans** (`SpanKind::Internal`, children of the request span):
//!   `graphql.parse`, `graphql.validate`, `graphql.execute`,
//!   `graphql.subscribe`, and one `graphql.subscription.event` per yielded
//!   subscription event.
//! - **Field spans** (opt-in via [`FieldSpans`], children of the execute /
//!   event span): `{ParentType}.{fieldName}`. Disabled by default so
//!   `artemis-core` stays on its zero-overhead per-field fast path.
//!
//! # Context propagation
//!
//! Instrumentations do not read HTTP headers directly. Instead, the transport's
//! context hook (for example `artemis_axum::GraphQL::context`) extracts an
//! incoming W3C `traceparent` header into a [`ParentTraceContext`] via
//! [`extract_http_context`] (or [`extract_context`] for non-HTTP transports)
//! and attaches it to request data. `OpenTelemetryInstrumentation` links the
//! root GraphQL span as a child of that [`ParentTraceContext`] (or an
//! `opentelemetry::Context` in request data, or ambient `Context::current()`).
//! While resolvers execute, the active span context is attached so resolvers
//! can call [`current_context`], [`current_span_context`],
//! [`inject_current_context`], or [`request_context`] to link outbound HTTP,
//! gRPC, or database spans.

mod instrumentation;
mod lifecycle;
mod propagation;
mod sanitize;
pub mod semconv;

pub use instrumentation::{
    DocumentRecording, FieldSpanFilter, FieldSpanFilterFn, FieldSpans,
    OpenTelemetryInstrumentation, OpenTelemetryOptions,
};
#[cfg(feature = "http")]
pub use propagation::{HeaderMapExtractor, extract_http_context, extract_http_context_with};
pub use propagation::{
    ParentTraceContext, RequestTraceContext, W3cTraceContextPropagator, current_context,
    current_span_context, extract_context, extract_context_with, inject_current_context,
    request_context,
};
pub use sanitize::sanitize_document;
