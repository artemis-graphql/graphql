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
    RequestContext, RequestEndContext, SubscribeContext, TypeRef, ValidationCacheability, Value,
};

use self::proto::{
    NONE, NodeId, StrSpan, StringTable, Timestamp, TraceError, TraceErrorEntry, TraceLocation,
    TraceNode, encode_trace,
};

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

/// Cached interned schema metadata for a `(parent_type, field_def)` pair.
#[derive(Clone, Copy, Default)]
struct CachedFieldMeta {
    parent_ptr: usize,
    field_ptr: usize,
    parent_type: StrSpan,
    field_name: StrSpan,
    return_type: StrSpan,
}

const FIELD_CACHE_SIZE: usize = 32;

/// Arena-backed `Trace.Node` tree accumulated during a single traced request.
struct TraceTree {
    nodes: Vec<TraceNode>,
    strings: StringTable,
    errors: Vec<TraceErrorEntry>,
    /// Lazily populated only when a wide parent (>= 16 children) sees a lookup
    /// that misses both `last_child` and sequential-index fast paths.
    child_index: Option<HashMap<(u32, NodeId), u32>>,
    /// Direct-mapped cache avoiding repeated `StringTable::intern` and
    /// `TypeRef` formatting for the same schema field across list/entity items.
    field_cache: [CachedFieldMeta; FIELD_CACHE_SIZE],
    /// Most recently started field node, used as an O(depth) hint in
    /// `end_field` so synchronous fields avoid re-walking from root.
    last_started: u32,
}

impl TraceTree {
    fn new() -> Self {
        let mut nodes = Vec::with_capacity(32);
        nodes.push(TraceNode::new(NodeId::Root, NONE));
        Self {
            nodes,
            strings: StringTable::new(),
            errors: Vec::new(),
            child_index: None,
            field_cache: [CachedFieldMeta::default(); FIELD_CACHE_SIZE],
            last_started: NONE,
        }
    }

    #[inline]
    fn resolve_field_meta(
        &mut self,
        parent_ptr: usize,
        field_ptr: usize,
        parent_type: &str,
        field_name: &str,
        return_type: &TypeRef,
    ) -> CachedFieldMeta {
        // Mix field and parent pointers into a 6-bit direct-mapped slot.
        let slot_idx = ((field_ptr >> 5) ^ (parent_ptr >> 5)) & (FIELD_CACHE_SIZE - 1);
        let entry = self.field_cache[slot_idx];
        if entry.field_ptr == field_ptr
            && entry.parent_ptr == parent_ptr
            && !entry.field_name.is_empty()
            && self.strings.get(entry.parent_type) == parent_type
            && self.strings.get(entry.field_name) == field_name
        {
            return entry;
        }
        let meta = CachedFieldMeta {
            parent_ptr,
            field_ptr,
            parent_type: self.strings.intern(parent_type),
            field_name: self.strings.intern(field_name),
            return_type: self.strings.intern_type_ref(return_type),
        };
        self.field_cache[slot_idx] = meta;
        meta
    }

    /// Find or create the node at `path` (creating any intermediate field or
    /// list-index nodes as needed) and return its arena index.
    fn ensure_node(&mut self, path: &[PathSegment]) -> u32 {
        let mut cur = 0u32;
        for seg in path {
            cur = self.ensure_child(cur, seg);
        }
        cur
    }

    /// Find or create a child node for an already-interned field response name.
    #[inline]
    fn ensure_field_child_span(&mut self, parent_idx: u32, span: StrSpan) -> u32 {
        const INDEX_THRESHOLD: u32 = 16;

        let id = NodeId::ResponseName(span);
        let parent = &self.nodes[parent_idx as usize];
        let last_child = parent.last_child;
        if last_child != NONE && self.nodes[last_child as usize].id == id {
            return last_child;
        }
        if parent.indexed || parent.child_count >= INDEX_THRESHOLD {
            if !parent.indexed {
                self.index_children(parent_idx);
            }
            if let Some(&child_idx) = self
                .child_index
                .as_ref()
                .and_then(|m| m.get(&(parent_idx, id)))
            {
                return child_idx;
            }
            return self.push_child(parent_idx, id);
        }
        let mut cur = parent.first_child;
        while cur != NONE {
            let node = &self.nodes[cur as usize];
            if node.id == id {
                return cur;
            }
            cur = node.next_sibling;
        }
        self.push_child(parent_idx, id)
    }

    fn ensure_child(&mut self, parent_idx: u32, seg: &PathSegment) -> u32 {
        const INDEX_THRESHOLD: u32 = 16;

        let parent = &self.nodes[parent_idx as usize];
        let last_child = parent.last_child;

        match seg {
            PathSegment::Index(idx) => {
                let idx_u32 = u32::try_from(*idx).unwrap_or(u32::MAX);
                // Fast path A: repeated fields on the active list item hit `last_child`.
                if last_child != NONE
                    && self.nodes[last_child as usize].id == NodeId::Index(idx_u32)
                {
                    return last_child;
                }
                // Fast path B: advancing sequentially through list items `0, 1, 2, ...`
                // cannot collide with any existing child.
                if parent.sequential_indices && idx_u32 == parent.child_count {
                    return self.push_child(parent_idx, NodeId::Index(idx_u32));
                }
                if parent.indexed || parent.child_count >= INDEX_THRESHOLD {
                    if !parent.indexed {
                        self.index_children(parent_idx);
                    }
                    if let Some(&child_idx) = self
                        .child_index
                        .as_ref()
                        .and_then(|m| m.get(&(parent_idx, NodeId::Index(idx_u32))))
                    {
                        return child_idx;
                    }
                    return self.push_child(parent_idx, NodeId::Index(idx_u32));
                }
                let mut cur = parent.first_child;
                while cur != NONE {
                    let node = &self.nodes[cur as usize];
                    if node.id == NodeId::Index(idx_u32) {
                        return cur;
                    }
                    cur = node.next_sibling;
                }
                self.push_child(parent_idx, NodeId::Index(idx_u32))
            }
            PathSegment::Field(name) => {
                // Fast path A: descending into the most recently created/visited field child.
                if last_child != NONE
                    && let NodeId::ResponseName(span) = self.nodes[last_child as usize].id
                    && self.strings.get(span) == name.as_str()
                {
                    return last_child;
                }
                if parent.indexed || parent.child_count >= INDEX_THRESHOLD {
                    if !parent.indexed {
                        self.index_children(parent_idx);
                    }
                    let span = self.strings.intern(name);
                    let id = NodeId::ResponseName(span);
                    if let Some(&child_idx) = self
                        .child_index
                        .as_ref()
                        .and_then(|m| m.get(&(parent_idx, id)))
                    {
                        return child_idx;
                    }
                    return self.push_child(parent_idx, id);
                }
                let mut cur = parent.first_child;
                while cur != NONE {
                    let node = &self.nodes[cur as usize];
                    if let NodeId::ResponseName(span) = node.id
                        && self.strings.get(span) == name.as_str()
                    {
                        return cur;
                    }
                    cur = node.next_sibling;
                }
                let span = self.strings.intern(name);
                self.push_child(parent_idx, NodeId::ResponseName(span))
            }
        }
    }

    #[inline]
    fn push_child(&mut self, parent_idx: u32, id: NodeId) -> u32 {
        let new_idx = u32::try_from(self.nodes.len()).expect("ftv1 node arena overflow");
        self.nodes.push(TraceNode::new(id, parent_idx));

        let was_last = self.nodes[parent_idx as usize].last_child;
        if was_last == NONE {
            self.nodes[parent_idx as usize].first_child = new_idx;
        } else {
            self.nodes[was_last as usize].next_sibling = new_idx;
        }
        let parent = &mut self.nodes[parent_idx as usize];
        parent.last_child = new_idx;
        if parent.sequential_indices && id != NodeId::Index(parent.child_count) {
            parent.sequential_indices = false;
        }
        parent.child_count += 1;
        let is_indexed = parent.indexed;
        if is_indexed && let Some(map) = &mut self.child_index {
            map.insert((parent_idx, id), new_idx);
        }
        new_idx
    }

    #[cold]
    fn index_children(&mut self, parent_idx: u32) {
        let parent = &mut self.nodes[parent_idx as usize];
        if parent.indexed {
            return;
        }
        parent.indexed = true;
        let first = parent.first_child;
        let count = parent.child_count as usize;
        let map = self
            .child_index
            .get_or_insert_with(|| HashMap::with_capacity(count * 2));
        let mut cur = first;
        while cur != NONE {
            let node = &self.nodes[cur as usize];
            map.insert((parent_idx, node.id), cur);
            cur = node.next_sibling;
        }
    }

    #[inline]
    fn node_matches_path(&self, mut idx: u32, path: &[PathSegment]) -> bool {
        for seg in path.iter().rev() {
            if idx == 0 || idx == NONE {
                return false;
            }
            let node = &self.nodes[idx as usize];
            let ok = match (seg, node.id) {
                (PathSegment::Field(name), NodeId::ResponseName(span)) => {
                    self.strings.get(span) == name.as_str()
                }
                (PathSegment::Index(i), NodeId::Index(existing)) => {
                    u32::try_from(*i).unwrap_or(u32::MAX) == existing
                }
                _ => false,
            };
            if !ok {
                return false;
            }
            idx = node.parent;
        }
        idx == 0
    }

    #[allow(clippy::too_many_arguments)]
    fn start_field(
        &mut self,
        path: &[PathSegment],
        response_name: &str,
        original_field_name: &str,
        parent_type: &str,
        return_type: &TypeRef,
        parent_ptr: usize,
        field_ptr: usize,
        start_time: u64,
    ) {
        let meta = self.resolve_field_meta(
            parent_ptr,
            field_ptr,
            parent_type,
            original_field_name,
            return_type,
        );
        let (response_span, orig_span) = if original_field_name == response_name {
            (meta.field_name, StrSpan::EMPTY)
        } else {
            (self.strings.intern(response_name), meta.field_name)
        };
        let idx = if let Some((PathSegment::Field(_), parent_path)) = path.split_last() {
            let parent_idx = self.ensure_node(parent_path);
            self.ensure_field_child_span(parent_idx, response_span)
        } else {
            self.ensure_node(path)
        };
        let node = &mut self.nodes[idx as usize];
        node.parent_type = meta.parent_type;
        node.return_type = meta.return_type;
        if !orig_span.is_empty() {
            node.original_field_name = orig_span;
        }
        node.start_time = start_time;
        node.end_time = start_time;
        self.last_started = idx;
    }

    fn end_field(&mut self, path: &[PathSegment], end_time: u64) {
        let idx = if self.last_started != NONE && self.node_matches_path(self.last_started, path) {
            self.last_started
        } else {
            self.ensure_node(path)
        };
        let node = &mut self.nodes[idx as usize];
        node.end_time = end_time.max(node.start_time);
        self.last_started = node.parent;
    }

    fn record_error(&mut self, path: &[PathSegment], error: TraceError) {
        let idx = self.ensure_node(path) as usize;
        let err_idx = u32::try_from(self.errors.len()).expect("ftv1 error arena overflow");
        self.errors.push(TraceErrorEntry {
            error,
            next_error: NONE,
        });
        let mut cur = self.nodes[idx].first_error;
        if cur == NONE {
            self.nodes[idx].first_error = err_idx;
        } else {
            while self.errors[cur as usize].next_error != NONE {
                cur = self.errors[cur as usize].next_error;
            }
            self.errors[cur as usize].next_error = err_idx;
        }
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
        let start_ns = state.elapsed_ns();
        state.lock_tree().start_field(
            ctx.path,
            ctx.response_name,
            &ctx.field_def.name,
            &ctx.parent_type.name,
            &ctx.field_def.ty,
            std::ptr::from_ref(ctx.parent_type) as usize,
            std::ptr::from_ref(ctx.field_def) as usize,
            start_ns,
        );
        None
    }

    fn on_field_end(
        &self,
        ctx: &FieldInstrumentationContext<'_>,
        _field_state: Option<Box<dyn Any + Send>>,
        _result: Result<&Value, &GraphQLError>,
    ) {
        let Some(state) = ctx.state::<TraceState>() else {
            return;
        };
        if state.is_disabled() {
            return;
        }
        let end_ns = state.elapsed_ns();
        state.lock_tree().end_field(ctx.path, end_ns);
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
            let TraceTree {
                nodes,
                strings,
                errors,
                ..
            } = &mut *tree;
            let (bytes, proto_len) = encode_trace(
                state.start_wall,
                end_wall,
                duration_ns,
                nodes,
                strings,
                errors,
            );
            base64::encode_in_place(bytes, proto_len)
        };

        resp.extensions.insert(
            FEDERATED_TRACING_EXTENSION_KEY.to_owned(),
            Value::String(encoded),
        );
    }
}
