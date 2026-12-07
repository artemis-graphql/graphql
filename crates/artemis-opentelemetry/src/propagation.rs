//! W3C Trace Context propagation, transport-side HTTP extraction helpers, and
//! resolver context access using only the `opentelemetry` API crate.

use std::str::FromStr;
use std::sync::OnceLock;

use artemis_core::RequestData;
use opentelemetry::propagation::text_map_propagator::FieldIter;
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState};
use opentelemetry::{Context, global};

const SUPPORTED_VERSION: u8 = 0;
const MAX_VERSION: u8 = 254;
const TRACEPARENT_HEADER: &str = "traceparent";
const TRACESTATE_HEADER: &str = "tracestate";

static TRACE_CONTEXT_FIELDS: OnceLock<[String; 2]> = OnceLock::new();

fn trace_context_fields() -> &'static [String; 2] {
    TRACE_CONTEXT_FIELDS
        .get_or_init(|| [TRACEPARENT_HEADER.to_owned(), TRACESTATE_HEADER.to_owned()])
}

/// Incoming parent OpenTelemetry [`Context`] attached to a GraphQL request's
/// [`RequestData`] (or `artemis_server::Request::data`) by the transport.
///
/// Instrumentations never read HTTP headers directly. Instead, the transport's
/// context hook (for example `artemis_axum::GraphQL::context`) extracts the
/// incoming trace context from the HTTP request headers via
/// [`extract_http_context`] (or [`extract_context`] for non-HTTP transports)
/// and inserts the resulting `ParentTraceContext` into request data.
#[derive(Debug, Clone)]
pub struct ParentTraceContext(Context);

impl ParentTraceContext {
    /// Wrap an OpenTelemetry [`Context`] as the incoming parent trace context.
    #[inline]
    pub const fn new(context: Context) -> Self {
        Self(context)
    }

    /// Borrow the wrapped OpenTelemetry [`Context`].
    #[inline]
    pub const fn context(&self) -> &Context {
        &self.0
    }

    /// Unwrap the inner OpenTelemetry [`Context`].
    #[inline]
    pub fn into_inner(self) -> Context {
        self.0
    }
}

impl From<Context> for ParentTraceContext {
    #[inline]
    fn from(context: Context) -> Self {
        Self(context)
    }
}

/// [`Extractor`] adapter over [`http::HeaderMap`] for transport-side context
/// propagation.
#[cfg(feature = "http")]
#[derive(Debug, Clone, Copy)]
pub struct HeaderMapExtractor<'a>(pub &'a http::HeaderMap);

#[cfg(feature = "http")]
impl Extractor for HeaderMapExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0
            .keys()
            .map(http::header::HeaderName::as_str)
            .collect()
    }
}

/// Pure `opentelemetry`-API implementation of the W3C Trace Context
/// (`traceparent` and `tracestate`) [`TextMapPropagator`].
///
/// Follows the W3C Trace Context specification so `artemis-opentelemetry` can
/// extract incoming `traceparent` headers without requiring the user to depend
/// on or register a specific SDK propagator globally.
#[derive(Debug, Clone, Copy, Default)]
pub struct W3cTraceContextPropagator;

impl W3cTraceContextPropagator {
    /// Create a new W3C Trace Context propagator.
    pub const fn new() -> Self {
        Self
    }

    fn extract_span_context(extractor: &dyn Extractor) -> Option<SpanContext> {
        let header_value = extractor.get(TRACEPARENT_HEADER)?.trim();
        let mut parts = header_value.split('-');
        let p0 = parts.next()?;
        let p1 = parts.next()?;
        let p2 = parts.next()?;
        let p3 = parts.next()?;
        let has_extra = parts.next().is_some();

        // Version is 2 lowercase hex digits; version 00 requires exactly 4 parts.
        if p0.len() != 2 || p0.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let version = u8::from_str_radix(p0, 16).ok()?;
        if version > MAX_VERSION || (version == 0 && has_extra) {
            return None;
        }
        if p1.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let trace_id = TraceId::from_hex(p1).ok()?;
        if p2.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let span_id = SpanId::from_hex(p2).ok()?;
        if p3.len() != 2 || p3.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let flags = u8::from_str_radix(p3, 16).ok()?;
        let trace_flags = TraceFlags::new(flags) & TraceFlags::SAMPLED;

        let trace_state = extractor
            .get(TRACESTATE_HEADER)
            .and_then(|s| TraceState::from_str(s).ok())
            .unwrap_or_default();

        let span_context = SpanContext::new(trace_id, span_id, trace_flags, true, trace_state);
        span_context.is_valid().then_some(span_context)
    }
}

impl TextMapPropagator for W3cTraceContextPropagator {
    fn inject_context(&self, cx: &Context, injector: &mut dyn Injector) {
        let span = cx.span();
        let sc = span.span_context();
        if sc.is_valid() {
            injector.set(
                TRACEPARENT_HEADER,
                format!(
                    "{SUPPORTED_VERSION:02x}-{}-{}-{:02x}",
                    sc.trace_id(),
                    sc.span_id(),
                    sc.trace_flags() & TraceFlags::SAMPLED,
                ),
            );
            let ts = sc.trace_state().header();
            if !ts.is_empty() {
                injector.set(TRACESTATE_HEADER, ts);
            }
        }
    }

    fn extract_with_context(&self, cx: &Context, extractor: &dyn Extractor) -> Context {
        Self::extract_span_context(extractor)
            .map_or_else(|| cx.clone(), |sc| cx.with_remote_span_context(sc))
    }

    fn fields(&self) -> FieldIter<'_> {
        FieldIter::new(trace_context_fields())
    }
}

/// Extract a [`ParentTraceContext`] from any [`Extractor`] using the registered
/// global [`TextMapPropagator`], falling back to [`W3cTraceContextPropagator`]
/// when no global propagator yields a valid span context.
///
/// Returns `None` if no valid remote span context is present, so callers can
/// avoid inserting anything into request data (and preserve any ambient
/// [`Context::current()`]).
pub fn extract_context(extractor: &dyn Extractor) -> Option<ParentTraceContext> {
    let global_cx = global::get_text_map_propagator(|p| p.extract(extractor));
    if global_cx.span().span_context().is_valid() {
        return Some(ParentTraceContext(global_cx));
    }
    let w3c_cx = W3cTraceContextPropagator::new().extract(extractor);
    if w3c_cx.span().span_context().is_valid() {
        return Some(ParentTraceContext(w3c_cx));
    }
    None
}

/// Extract a [`ParentTraceContext`] from any [`Extractor`] using an explicit
/// [`TextMapPropagator`].
///
/// Returns `None` if `propagator` does not extract a valid span context.
pub fn extract_context_with(
    extractor: &dyn Extractor,
    propagator: &dyn TextMapPropagator,
) -> Option<ParentTraceContext> {
    let cx = propagator.extract(extractor);
    cx.span()
        .span_context()
        .is_valid()
        .then_some(ParentTraceContext(cx))
}

/// Extract a [`ParentTraceContext`] from HTTP request headers (for example in
/// `artemis_axum::GraphQL::context` or `GraphQLWs::context`) using the global
/// [`TextMapPropagator`], falling back to [`W3cTraceContextPropagator`].
///
/// Returns `None` when no valid trace context header (such as W3C
/// `traceparent`) is present.
#[cfg(feature = "http")]
pub fn extract_http_context(headers: &http::HeaderMap) -> Option<ParentTraceContext> {
    extract_context(&HeaderMapExtractor(headers))
}

/// Extract a [`ParentTraceContext`] from HTTP request headers using an explicit
/// [`TextMapPropagator`].
#[cfg(feature = "http")]
pub fn extract_http_context_with(
    headers: &http::HeaderMap,
    propagator: &dyn TextMapPropagator,
) -> Option<ParentTraceContext> {
    extract_context_with(&HeaderMapExtractor(headers), propagator)
}

/// Request-scoped wrapper stored in [`RequestData`] by
/// [`crate::OpenTelemetryInstrumentation`] so resolvers can read the request's
/// OpenTelemetry [`Context`] explicitly (via `ctx.data::<RequestTraceContext>()`
/// in `artemis-server` or [`request_context`] in `artemis-core`) even without
/// task-local lookup.
#[derive(Debug, Clone)]
pub struct RequestTraceContext(pub(crate) Context);

impl RequestTraceContext {
    /// The request-level OpenTelemetry [`Context`].
    #[inline]
    pub const fn context(&self) -> &Context {
        &self.0
    }

    /// The request-level [`SpanContext`].
    #[inline]
    pub fn span_context(&self) -> SpanContext {
        self.0.span().span_context().clone()
    }
}

/// Resolve the parent [`Context`] for a GraphQL request from its typed
/// [`RequestData`] or ambient task context.
///
/// Lookup order:
/// 1. A [`ParentTraceContext`] attached to [`RequestData`] by the transport's
///    context hook.
/// 2. A raw [`opentelemetry::Context`] attached to [`RequestData`].
/// 3. The ambient [`Context::current()`] if it already carries a valid span
///    (for example from an outer HTTP tracing middleware).
/// 4. An empty root [`Context::new()`].
pub(crate) fn resolve_parent_context(data: &RequestData) -> Context {
    if let Some(parent) = data.get::<ParentTraceContext>() {
        return parent.0.clone();
    }
    if let Some(cx) = data.get::<Context>() {
        return cx.clone();
    }
    Context::map_current(|cx| {
        if cx.span().span_context().is_valid() {
            cx.clone()
        } else {
            Context::new()
        }
    })
}

/// Return the currently active OpenTelemetry [`Context`] inside a resolver
/// (the active field span when field spans are enabled, otherwise the
/// `graphql.execute` / `graphql.subscription.event` / `graphql.subscribe`
/// span).
#[inline]
pub fn current_context() -> Context {
    Context::current()
}

/// Return the currently active [`SpanContext`] inside a resolver so outbound
/// HTTP/gRPC/DB calls can link themselves as children of the GraphQL span.
#[inline]
pub fn current_span_context() -> SpanContext {
    let cx = Context::current();
    cx.span().span_context().clone()
}

/// Return the request-level OpenTelemetry [`Context`] stored in
/// [`RequestData`] (for example when spawning detached background work that
/// does not inherit task-local context).
#[inline]
pub fn request_context(data: &RequestData) -> Option<&Context> {
    data.get::<RequestTraceContext>().map(|r| &r.0)
}

/// Inject the current span context into an outbound carrier (`Injector`) using
/// the global [`TextMapPropagator`], falling back to [`W3cTraceContextPropagator`]
/// when no global propagator writes headers.
pub fn inject_current_context(injector: &mut dyn Injector) {
    let cx = Context::current();
    let mut probe = ProbeInjector {
        inner: injector,
        wrote: false,
    };
    global::get_text_map_propagator(|p| p.inject_context(&cx, &mut probe));
    if !probe.wrote {
        W3cTraceContextPropagator::new().inject_context(&cx, injector);
    }
}

struct ProbeInjector<'a> {
    inner: &'a mut dyn Injector,
    wrote: bool,
}

impl Injector for ProbeInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        self.wrote = true;
        self.inner.set(key, value);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn w3c_traceparent_round_trips_and_rejects_malformed() {
        let prop = W3cTraceContextPropagator::new();
        let mut headers = HashMap::new();
        headers.insert(
            "traceparent".to_owned(),
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned(),
        );
        headers.insert("tracestate".to_owned(), "vendor=opaque".to_owned());

        let parent = extract_context_with(&headers, &prop).expect("valid traceparent");
        let sc = parent.context().span().span_context().clone();
        assert!(sc.is_valid());
        assert!(sc.is_remote());
        assert_eq!(
            sc.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(sc.span_id().to_string(), "b7ad6b7169203331");
        assert!(sc.is_sampled());
        assert_eq!(sc.trace_state().header(), "vendor=opaque");

        let mut out = HashMap::<String, String>::new();
        prop.inject_context(parent.context(), &mut out);
        assert_eq!(
            out.get("traceparent").map(String::as_str),
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
        );
        assert_eq!(
            out.get("tracestate").map(String::as_str),
            Some("vendor=opaque")
        );

        // Uppercase or invalid trace-id is rejected per W3C Trace Context spec.
        let mut bad = HashMap::new();
        bad.insert(
            "traceparent".to_owned(),
            "00-0AF7651916CD43DD8448EB211C80319C-b7ad6b7169203331-01".to_owned(),
        );
        assert!(extract_context_with(&bad, &prop).is_none());
    }

    #[cfg(feature = "http")]
    #[test]
    fn http_header_map_helper_extracts_traceparent() {
        let mut map = http::HeaderMap::new();
        assert!(extract_http_context(&map).is_none());

        map.insert(
            "traceparent",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
                .parse()
                .unwrap(),
        );
        let parent = extract_http_context(&map).expect("extracted from HeaderMap");
        let sc = parent.context().span().span_context().clone();
        assert_eq!(
            sc.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(sc.span_id().to_string(), "b7ad6b7169203331");
    }
}
