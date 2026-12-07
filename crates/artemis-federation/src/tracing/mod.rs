//! Apollo federated inline tracing (`ftv1`).
//!
//! When an Apollo Router or Gateway sends the HTTP header
//! `apollo-federation-include-trace: ftv1` to a subgraph, the subgraph records
//! per-field timing and errors into a protobuf `Trace` message (defined by
//! Apollo's `reports.proto`), base64-encodes it, and returns it in
//! `extensions.ftv1`.
//!
//! [`FederatedTracingInstrumentation`] implements [`artemis_core::Instrumentation`]
//! using only the public wrapping hooks:
//!
//! - **Zero cost when the header is absent.** [`Instrumentation::on_request_start`]
//!   returns [`RequestAction::Skip`], opting out of every remaining phase and
//!   per-field hook so requests without the header incur zero allocations and
//!   stay on `artemis-core`'s uninstrumented fast path.
//! - **No runtime protobuf or base64 dependencies.** The inline-trace subset of
//!   `reports.proto` (`Trace`, `Trace.Node`, `Trace.Error`, `Trace.Location`,
//!   and `google.protobuf.Timestamp`) and standard base64 encoding are written
//!   directly in this crate and verified in tests against independent decoders.
//! - **Subscriptions and `@defer`/`@stream`.** Inline `ftv1` traces belong to
//!   single subgraph HTTP responses (`extensions.ftv1`). For streaming responses
//!   (active `@defer`/`@stream` incremental delivery and subscriptions),
//!   [`Instrumentation::on_request_end`] receives `None` and no `ftv1` extension
//!   is emitted (matching Apollo Server's `ApolloServerPluginInlineTrace`).
//!   Subscriptions also disable per-field recording once subscribed so
//!   long-lived event streams pay no tracing cost. Request errors before
//!   streaming begins (parse, validation, or subscribe failures) still receive a
//!   normal single error response with `extensions.ftv1` when the header was
//!   sent.

mod base64;
mod proto;

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use artemis_core::{
    BoxFuture, EventStream, ExecutionResponse, FieldInstrumentationContext, GraphQLError,
    Instrumentation, InstrumentationPhases, NextSubscribe, OrderedMap, PathSegment, RequestAction,
    RequestContext, RequestEndContext, SubscribeContext, ValidationCacheability, Value,
};

use self::proto::{NodeId, Timestamp, TraceError, TraceLocation, TraceNode, encode_trace};

/// HTTP header name sent by Apollo Router / Gateway to request an inline trace.
pub const FEDERATED_TRACING_HEADER_NAME: &str = "apollo-federation-include-trace";

/// Expected value of [`FEDERATED_TRACING_HEADER_NAME`] for federated tracing v1.
pub const FEDERATED_TRACING_HEADER_VALUE: &str = "ftv1";

/// Response `extensions` key holding the base64-encoded protobuf `Trace`.
pub const FEDERATED_TRACING_EXTENSION_KEY: &str = "ftv1";

/// Typed request-context value indicating that the caller requested an Apollo
/// federated inline trace for this GraphQL request.
///
/// Instrumentations do not read HTTP headers directly; instead, the transport
/// parses the `apollo-federation-include-trace` header and places
/// `FederatedTraceRequest::Ftv1` into [`artemis_core::RequestData`] (or
/// `artemis_server::Request::data`). `artemis-axum`'s `GraphQL` service does
/// this automatically when federated tracing is enabled on the server, and
/// also exposes a helper for custom handlers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FederatedTraceRequest {
    /// Federated tracing v1 (`apollo-federation-include-trace: ftv1`).
    #[default]
    Ftv1,
}

impl FederatedTraceRequest {
    /// Parse an `apollo-federation-include-trace` header value.
    ///
    /// Returns `Some(FederatedTraceRequest::Ftv1)` when `value` (ignoring
    /// surrounding ASCII whitespace) equals [`FEDERATED_TRACING_HEADER_VALUE`],
    /// and `None` otherwise.
    #[inline]
    pub fn from_header_value(value: &str) -> Option<Self> {
        (value.trim() == FEDERATED_TRACING_HEADER_VALUE).then_some(Self::Ftv1)
    }
}

/// Function transforming or filtering a [`GraphQLError`] before it is written
/// into an `ftv1` trace. Returning `None` omits the error from the trace.
pub type ErrorTransformFn = Arc<dyn Fn(&GraphQLError) -> Option<GraphQLError> + Send + Sync>;

/// Predicate deciding whether a request should produce an `ftv1` trace.
pub type ShouldTraceFn = Arc<dyn Fn(&RequestContext<'_>) -> bool + Send + Sync>;

/// Controls how GraphQL errors are recorded inside an `ftv1` trace.
#[derive(Clone, Default)]
pub enum FederatedTracingErrors {
    /// Record errors as they appear in the GraphQL response (default, matching
    /// `federation-jvm`; `artemis-server`'s `ErrorPolicy` has already masked
    /// internal resolver errors before they reach the response).
    #[default]
    Unmodified,
    /// Replace every error message with `"<masked>"` and replace extensions
    /// with `{"maskedBy": "artemis-federation"}`, preserving error locations
    /// and response paths (matching Apollo Server's masked mode).
    Masked,
    /// Transform or drop each error before recording it in the trace.
    Transform(ErrorTransformFn),
}

impl fmt::Debug for FederatedTracingErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmodified => f.write_str("Unmodified"),
            Self::Masked => f.write_str("Masked"),
            Self::Transform(_) => f.write_str("Transform(..)"),
        }
    }
}

/// Configuration for [`FederatedTracingInstrumentation`].
#[derive(Clone)]
pub struct FederatedTracingOptions {
    errors: FederatedTracingErrors,
    include_error_json: bool,
    should_trace: Option<ShouldTraceFn>,
}

impl Default for FederatedTracingOptions {
    fn default() -> Self {
        Self {
            errors: FederatedTracingErrors::Unmodified,
            include_error_json: true,
            should_trace: None,
        }
    }
}

impl fmt::Debug for FederatedTracingOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FederatedTracingOptions")
            .field("errors", &self.errors)
            .field("include_error_json", &self.include_error_json)
            .field("custom_should_trace", &self.should_trace.is_some())
            .finish()
    }
}

impl FederatedTracingOptions {
    /// Default options: trace when [`FederatedTraceRequest::Ftv1`] is present
    /// in [`artemis_core::RequestData`], include response errors unmodified
    /// with their JSON payload.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set how errors are recorded in the trace.
    pub fn errors(mut self, errors: FederatedTracingErrors) -> Self {
        self.errors = errors;
        self
    }

    /// Mask all error messages and extensions in traces (`"<masked>"`).
    pub fn mask_errors(mut self) -> Self {
        self.errors = FederatedTracingErrors::Masked;
        self
    }

    /// Set a custom error transformer/filter for traces.
    pub fn transform_errors<F>(mut self, f: F) -> Self
    where
        F: Fn(&GraphQLError) -> Option<GraphQLError> + Send + Sync + 'static,
    {
        self.errors = FederatedTracingErrors::Transform(Arc::new(f));
        self
    }

    /// Whether to populate `Trace.Error.json` with the JSON serialization of
    /// each error (default `true`, matching Apollo Server).
    pub const fn include_error_json(mut self, include: bool) -> Self {
        self.include_error_json = include;
        self
    }

    /// Override the predicate that decides whether a request is traced.
    ///
    /// By default, tracing runs only when [`FederatedTraceRequest::Ftv1`] is
    /// present in [`artemis_core::RequestData`].
    pub fn should_trace<F>(mut self, predicate: F) -> Self
    where
        F: Fn(&RequestContext<'_>) -> bool + Send + Sync + 'static,
    {
        self.should_trace = Some(Arc::new(predicate));
        self
    }

    fn matches(&self, ctx: &RequestContext<'_>) -> bool {
        if let Some(pred) = &self.should_trace {
            return pred(ctx);
        }
        matches!(
            ctx.data().get::<FederatedTraceRequest>(),
            Some(FederatedTraceRequest::Ftv1)
        )
    }

    fn map_error(&self, err: &GraphQLError) -> Option<TraceError> {
        let mapped = match &self.errors {
            FederatedTracingErrors::Unmodified => err.clone(),
            FederatedTracingErrors::Masked => {
                let mut extensions = OrderedMap::with_capacity(1);
                extensions.insert("maskedBy".to_owned(), Value::from("artemis-federation"));
                GraphQLError {
                    message: "<masked>".to_owned(),
                    locations: err.locations.clone(),
                    path: err.path.clone(),
                    extensions,
                }
            }
            FederatedTracingErrors::Transform(f) => f(err)?,
        };
        let locations = mapped
            .locations
            .iter()
            .map(|loc| TraceLocation {
                line: u32::try_from(loc.line).unwrap_or(u32::MAX),
                column: u32::try_from(loc.column).unwrap_or(u32::MAX),
            })
            .collect();
        let json = if self.include_error_json {
            mapped.to_value().to_json_string()
        } else {
            String::new()
        };
        Some(TraceError {
            message: mapped.message,
            locations,
            time_ns: 0,
            json,
        })
    }
}

/// [`artemis_core::Instrumentation`] producing Apollo federated inline traces
/// (`extensions.ftv1`).
///
/// Enable on a server with `ServerBuilder::federated_tracing(true)` (or attach
/// directly via `ExecutionRequest::with_instrumentation`). When the
/// `apollo-federation-include-trace: ftv1` header is absent, the
/// instrumentation returns [`RequestAction::Skip`] from
/// [`Instrumentation::on_request_start`], incurring zero per-request
/// allocations and zero per-field work.
#[derive(Debug, Default, Clone)]
pub struct FederatedTracingInstrumentation {
    options: FederatedTracingOptions,
}

impl FederatedTracingInstrumentation {
    /// Create a new instrumentation with default [`FederatedTracingOptions`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a new instrumentation with custom [`FederatedTracingOptions`].
    pub const fn with_options(options: FederatedTracingOptions) -> Self {
        Self { options }
    }

    /// Active options.
    pub const fn options(&self) -> &FederatedTracingOptions {
        &self.options
    }
}

/// Arena-backed `Trace.Node` tree accumulated during a single traced request.
struct TraceTree {
    nodes: Vec<TraceNode>,
}

impl TraceTree {
    fn new() -> Self {
        let mut nodes = Vec::with_capacity(16);
        nodes.push(TraceNode::new(NodeId::Root));
        Self { nodes }
    }

    /// Find or create the node at `path` (creating any intermediate field or
    /// list-index nodes as needed) and return its arena index.
    fn ensure_node(&mut self, path: &[PathSegment]) -> usize {
        let mut cur = 0usize;
        for seg in path {
            cur = self.ensure_child(cur, seg);
        }
        cur
    }

    fn ensure_child(&mut self, parent_idx: usize, seg: &PathSegment) -> usize {
        const INDEX_THRESHOLD: usize = 16;

        // Fast path for sequential list indices (the common case on wide lists
        // and `_entities` batches): check `children[idx]` directly in O(1).
        if let PathSegment::Index(idx) = *seg {
            let idx_u32 = u32::try_from(idx).unwrap_or(u32::MAX);
            if let Some(&candidate) = self.nodes[parent_idx].children.get(idx)
                && self.nodes[candidate].id == NodeId::Index(idx_u32)
            {
                return candidate;
            }
        }

        if let Some(map) = &self.nodes[parent_idx].child_index {
            let found = match seg {
                PathSegment::Field(name) => map.get(&NodeId::ResponseName(name.clone())).copied(),
                PathSegment::Index(idx) => {
                    let idx_u32 = u32::try_from(*idx).unwrap_or(u32::MAX);
                    map.get(&NodeId::Index(idx_u32)).copied()
                }
            };
            if let Some(child_idx) = found {
                return child_idx;
            }
        } else {
            // Small linear scan avoids HashMap allocation for typical objects.
            let children = &self.nodes[parent_idx].children;
            for &child_idx in children {
                let matches = match (seg, &self.nodes[child_idx].id) {
                    (PathSegment::Field(name), NodeId::ResponseName(existing)) => existing == name,
                    (PathSegment::Index(idx), NodeId::Index(existing)) => {
                        u32::try_from(*idx).unwrap_or(u32::MAX) == *existing
                    }
                    _ => false,
                };
                if matches {
                    return child_idx;
                }
            }
        }

        let id = match seg {
            PathSegment::Field(name) => NodeId::ResponseName(name.clone()),
            PathSegment::Index(idx) => NodeId::Index(u32::try_from(*idx).unwrap_or(u32::MAX)),
        };
        let new_idx = self.nodes.len();
        self.nodes.push(TraceNode::new(id.clone()));

        let parent = &mut self.nodes[parent_idx];
        parent.children.push(new_idx);
        if let Some(map) = &mut parent.child_index {
            map.insert(id, new_idx);
        } else if parent.children.len() >= INDEX_THRESHOLD {
            let child_ids: Vec<usize> = parent.children.clone();
            let mut map = HashMap::with_capacity(child_ids.len() * 2);
            for cid in child_ids {
                map.insert(self.nodes[cid].id.clone(), cid);
            }
            self.nodes[parent_idx].child_index = Some(map);
        }
        new_idx
    }

    #[allow(clippy::too_many_arguments)]
    fn record_field(
        &mut self,
        path: &[PathSegment],
        response_name: &str,
        original_field_name: &str,
        parent_type: &str,
        return_type: &str,
        start_time: u64,
        end_time: u64,
    ) {
        let idx = self.ensure_node(path);
        let node = &mut self.nodes[idx];
        node.parent_type.clear();
        node.parent_type.push_str(parent_type);
        node.return_type.clear();
        node.return_type.push_str(return_type);
        if original_field_name != response_name {
            node.original_field_name.clear();
            node.original_field_name.push_str(original_field_name);
        }
        node.start_time = start_time;
        node.end_time = end_time;
    }

    fn record_error(&mut self, path: &[PathSegment], error: TraceError) {
        let idx = self.ensure_node(path);
        self.nodes[idx].errors.push(error);
    }
}

struct TraceState {
    start_wall: Timestamp,
    start_instant: Instant,
    /// Set once a subscription stream is established so per-event field hooks
    /// become no-ops (inline `ftv1` traces are only attached to single responses).
    disabled: AtomicBool,
    tree: Mutex<TraceTree>,
}

impl TraceState {
    fn new() -> Self {
        Self {
            start_wall: Timestamp::from_system_time(SystemTime::now()),
            start_instant: Instant::now(),
            disabled: AtomicBool::new(false),
            tree: Mutex::new(TraceTree::new()),
        }
    }

    #[inline]
    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.start_instant.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    #[inline]
    fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Relaxed)
    }

    #[inline]
    fn disable(&self) {
        self.disabled.store(true, Ordering::Relaxed);
    }

    fn lock_tree(&self) -> std::sync::MutexGuard<'_, TraceTree> {
        self.tree
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct FieldStartNanos(u64);

impl Instrumentation for FederatedTracingInstrumentation {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::REQUEST
            .union(InstrumentationPhases::SUBSCRIBE)
            .union(InstrumentationPhases::FIELD)
    }

    fn validation_cacheability(&self) -> ValidationCacheability {
        ValidationCacheability::DocumentOnly
    }

    fn on_request_start(&self, ctx: &mut RequestContext<'_>) -> RequestAction {
        if !self.options.matches(ctx) {
            return RequestAction::Skip;
        }
        ctx.set_state(TraceState::new());
        RequestAction::Continue
    }

    fn wrap_subscribe<'a>(
        &'a self,
        ctx: SubscribeContext<'a>,
        next: NextSubscribe<'a>,
    ) -> BoxFuture<'a, Result<EventStream, ExecutionResponse>> {
        let state = ctx.state::<TraceState>();
        Box::pin(async move {
            let res = next.run(ctx).await;
            if res.is_ok()
                && let Some(state) = state
            {
                // Subscription stream started: disable per-event field recording
                // since `ftv1` only applies to single HTTP subgraph responses.
                state.disable();
            }
            res
        })
    }

    fn on_field_start(&self, ctx: &FieldInstrumentationContext<'_>) -> Option<Box<dyn Any + Send>> {
        let state = ctx.state::<TraceState>()?;
        if state.is_disabled() {
            return None;
        }
        Some(Box::new(FieldStartNanos(state.elapsed_ns())))
    }

    fn on_field_end(
        &self,
        ctx: &FieldInstrumentationContext<'_>,
        field_state: Option<Box<dyn Any + Send>>,
        _result: Result<&Value, &GraphQLError>,
    ) {
        let Some(state) = ctx.state::<TraceState>() else {
            return;
        };
        if state.is_disabled() {
            return;
        }
        let end_ns = state.elapsed_ns();
        let start_ns = field_state
            .and_then(|s| s.downcast::<FieldStartNanos>().ok())
            .map_or(end_ns, |s| s.0);
        let end_ns = end_ns.max(start_ns);
        let return_type = ctx.field_def.ty.to_string();
        state.lock_tree().record_field(
            ctx.path,
            ctx.response_name,
            &ctx.field_def.name,
            &ctx.parent_type.name,
            &return_type,
            start_ns,
            end_ns,
        );
    }

    fn on_request_end(
        &self,
        ctx: &RequestEndContext<'_>,
        response: Option<&mut ExecutionResponse>,
    ) {
        let (Some(state), Some(resp)) = (ctx.state::<TraceState>(), response) else {
            return;
        };
        if state.is_disabled() {
            return;
        }
        let duration_ns = state.elapsed_ns();
        let end_wall = Timestamp::from_system_time(SystemTime::now());

        let encoded = {
            let mut tree = state.lock_tree();
            for err in &resp.errors {
                if let Some(proto_err) = self.options.map_error(err) {
                    tree.record_error(&err.path, proto_err);
                }
            }
            let bytes = encode_trace(state.start_wall, end_wall, duration_ns, &tree.nodes);
            base64::encode(&bytes)
        };

        resp.extensions.insert(
            FEDERATED_TRACING_EXTENSION_KEY.to_owned(),
            Value::String(encoded),
        );
    }
}
