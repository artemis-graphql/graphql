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
//!   Subscriptions also stop per-field recording once the stream starts (or,
//!   if another instrumentation answered `wrap_subscribe`, at the first
//!   event) so long-lived event streams pay no tracing cost, and a source
//!   error response mid-stream carries no trace. Request errors before
//!   streaming begins (parse, validation, or subscribe failures) still receive a
//!   normal single error response with `extensions.ftv1` when the header was
//!   sent. Incremental delivery records fields until the stream ends and then
//!   discards the trace.
//!
//! Each request's trace goes through one explicit lifecycle
//! (`lifecycle::transition`, model-checked in `spec/TraceLifecycle.tla`):
//! `Recording`, then `Streaming` for subscriptions, then `Finished` after
//! exactly one emission or discard.

mod base64;
mod lifecycle;
mod proto;

use std::any::Any;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime};

use artemis_core::{
    BoxFuture, EventStream, ExecutionResponse, FieldInstrumentationContext, GraphQLError,
    Instrumentation, InstrumentationPhases, NextSubscribe, OrderedMap, PathSegment, RequestAction,
    RequestContext, RequestEndContext, SubscribeContext, TypeRef, ValidationCacheability, Value,
};

use self::lifecycle::{TraceAction, TraceEvent, TracePhase, transition};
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
    /// Transform or drop each error before recording it in the trace. The
    /// error is attached to the node at the transformed error's `path`.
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

    /// Map `err` for the trace, returning the response path it is recorded
    /// at (the transformed error's path for [`FederatedTracingErrors::Transform`],
    /// so the node agrees with the error's `json`) and the trace error.
    fn map_error<'e>(&self, err: &'e GraphQLError) -> Option<(Cow<'e, [PathSegment]>, TraceError)> {
        let mapped = match &self.errors {
            FederatedTracingErrors::Unmodified => {
                return Some((Cow::Borrowed(&err.path), self.trace_error(err)));
            }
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
            FederatedTracingErrors::Transform(f) => {
                let mapped = f(err)?;
                let error = self.trace_error(&mapped);
                return Some((Cow::Owned(mapped.path), error));
            }
        };
        Some((Cow::Borrowed(&err.path), self.trace_error(&mapped)))
    }

    fn trace_error(&self, mapped: &GraphQLError) -> TraceError {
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
        TraceError {
            message: mapped.message.clone(),
            locations,
            time_ns: 0,
            json,
        }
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
    /// The request's [`TracePhase`]. Written only by [`Self::step`], under the
    /// tree lock; read without it to skip ignored events cheaply.
    phase: AtomicU8,
    /// Address of the schema's subscription root type (0 when it has none),
    /// to recognise a subscription event's root field.
    subscription_root: usize,
    tree: Mutex<TraceTree>,
}

impl TraceState {
    fn new(subscription_root: usize) -> Self {
        Self {
            start_wall: Timestamp::from_system_time(SystemTime::now()),
            start_instant: Instant::now(),
            phase: AtomicU8::new(TracePhase::Recording as u8),
            subscription_root,
            tree: Mutex::new(TraceTree::new()),
        }
    }

    #[inline]
    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.start_instant.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    #[inline]
    fn phase(&self) -> TracePhase {
        TracePhase::from_u8(self.phase.load(Ordering::Relaxed))
    }

    /// Whether `event` would be ignored without changing the phase (checked
    /// before reading the clock, so ignored field events cost one atomic load).
    #[inline]
    fn ignores(&self, event: TraceEvent) -> bool {
        let seen = self.phase();
        transition(seen, event) == (seen, TraceAction::Ignore)
    }

    /// Send `event` through the lifecycle and return the tree when the
    /// action needs it ([`TraceAction::Record`] or [`TraceAction::Emit`]).
    ///
    /// An event that leaves the phase unchanged and is ignored returns
    /// without taking the lock (one atomic load, as on a subscription
    /// event's fields). Otherwise the transition is decided again under the
    /// lock, so a phase change and the record or emit it allows are atomic.
    #[inline]
    fn step(&self, event: TraceEvent) -> Option<(TraceAction, MutexGuard<'_, TraceTree>)> {
        if self.ignores(event) {
            return None;
        }
        let tree = self
            .tree
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (next, action) = transition(self.phase(), event);
        self.phase.store(next as u8, Ordering::Relaxed);
        match action {
            TraceAction::Record | TraceAction::Emit => Some((action, tree)),
            TraceAction::Ignore | TraceAction::Discard => None,
        }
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
        let subscription_root = ctx
            .schema()
            .subscription_type()
            .map_or(0, |ty| std::ptr::from_ref(ty) as usize);
        ctx.set_state(TraceState::new(subscription_root));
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
                // Subscription stream started: `ftv1` only applies to single
                // HTTP subgraph responses, so stop recording.
                let _ = state.step(TraceEvent::Subscribed);
            }
            res
        })
    }

    fn on_field_start(&self, ctx: &FieldInstrumentationContext<'_>) -> Option<Box<dyn Any + Send>> {
        let state = ctx.state::<TraceState>()?;
        let parent_ptr = std::ptr::from_ref(ctx.parent_type) as usize;
        let event = if ctx.path.len() == 1 && parent_ptr == state.subscription_root {
            TraceEvent::SubscriptionField
        } else {
            TraceEvent::FieldStart
        };
        if state.ignores(event) {
            return None;
        }
        let start_ns = state.elapsed_ns();
        if let Some((_, mut tree)) = state.step(event) {
            tree.start_field(
                ctx.path,
                ctx.response_name,
                &ctx.field_def.name,
                &ctx.parent_type.name,
                &ctx.field_def.ty,
                parent_ptr,
                std::ptr::from_ref(ctx.field_def) as usize,
                start_ns,
            );
        }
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
        if state.ignores(TraceEvent::FieldEnd) {
            return;
        }
        let end_ns = state.elapsed_ns();
        if let Some((_, mut tree)) = state.step(TraceEvent::FieldEnd) {
            tree.end_field(ctx.path, end_ns);
        }
    }

    fn on_request_end(
        &self,
        ctx: &RequestEndContext<'_>,
        response: Option<&mut ExecutionResponse>,
    ) {
        let Some(state) = ctx.state::<TraceState>() else {
            return;
        };
        let event = if response.is_some() {
            TraceEvent::Respond
        } else {
            TraceEvent::EndStream
        };
        let duration_ns = state.elapsed_ns();
        let Some((TraceAction::Emit, mut tree)) = state.step(event) else {
            return;
        };
        let Some(resp) = response else {
            unreachable!("only `Respond` (a response) can emit");
        };
        let end_wall = Timestamp::from_system_time(SystemTime::now());

        let encoded = {
            for err in &resp.errors {
                if let Some((path, proto_err)) = self.options.map_error(err) {
                    tree.record_error(&path, proto_err);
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
            drop(tree);
            base64::encode_in_place(bytes, proto_len)
        };

        resp.extensions.insert(
            FEDERATED_TRACING_EXTENSION_KEY.to_owned(),
            Value::String(encoded),
        );
    }

    fn on_request_cancelled(&self, ctx: &RequestEndContext<'_>) {
        if let Some(state) = ctx.state::<TraceState>() {
            let _ = state.step(TraceEvent::Cancel);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use artemis_core::{PathSegment, TypeRef};

    use super::proto::{NONE, NodeId};
    use super::{TraceAction, TraceEvent, TracePhase, TraceState, TraceTree};

    fn field(name: &str) -> PathSegment {
        PathSegment::Field(name.to_owned())
    }

    /// The fields of `spec/TraceTree.tla`: `{ a l { x y } }` over a list of
    /// two items, without `l.1.y`. `(path, field whose end lets it start)`.
    fn model_fields() -> Vec<(Vec<PathSegment>, Option<usize>)> {
        let item = |i: usize, f: &str| vec![field("l"), PathSegment::Index(i), field(f)];
        vec![
            (vec![field("a")], None),
            (vec![field("l")], None),
            (item(0, "x"), Some(1)),
            (item(0, "y"), Some(1)),
            (item(1, "x"), Some(1)),
        ]
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Exec {
        Idle,
        Running,
        Done,
    }

    #[derive(Clone, Copy)]
    enum Ev {
        Start(usize),
        End(usize),
    }

    fn node_at(tree: &TraceTree, path: &[PathSegment]) -> Option<u32> {
        let mut cur = 0u32;
        for seg in path {
            let want = match seg {
                PathSegment::Field(n) => n.as_str(),
                PathSegment::Index(_) => "",
            };
            let mut child = tree.nodes[cur as usize].first_child;
            let mut found = None;
            while child != NONE {
                let node = &tree.nodes[child as usize];
                let hit = match (seg, node.id) {
                    (PathSegment::Field(_), NodeId::ResponseName(span)) => {
                        tree.strings.get(span) == want
                    }
                    (PathSegment::Index(i), NodeId::Index(j)) => u32::try_from(*i) == Ok(j),
                    _ => false,
                };
                if hit {
                    assert!(found.is_none(), "duplicate child for {seg:?}");
                    found = Some(child);
                }
                child = node.next_sibling;
            }
            cur = found?;
        }
        Some(cur)
    }

    /// Replay `schedule` on a real `TraceTree`, checking `TraceTree.tla`'s
    /// properties after every event.
    fn replay(fields: &[(Vec<PathSegment>, Option<usize>)], schedule: &[Ev]) {
        let ty = TypeRef::Named("String".to_owned());
        let mut tree = TraceTree::new();
        for (t, ev) in schedule.iter().enumerate() {
            let now = 10 + t as u64;
            match *ev {
                Ev::Start(f) => {
                    let path = &fields[f].0;
                    let PathSegment::Field(name) = path.last().unwrap() else {
                        unreachable!()
                    };
                    tree.start_field(path, name, name, "Q", &ty, 1 << 6, (f + 1) << 6, now);
                    let idx = node_at(&tree, path).expect("start creates the node");
                    assert_eq!(tree.nodes[idx as usize].start_time, now);
                }
                Ev::End(f) => {
                    let path = &fields[f].0;
                    let before = tree.nodes.len();
                    let ends: Vec<u64> = tree.nodes.iter().map(|n| n.end_time).collect();
                    tree.end_field(path, now);
                    // EndNeverCreates
                    assert_eq!(tree.nodes.len(), before, "end created a node");
                    // EndOnItsNode: exactly this node's end time changed.
                    let idx = node_at(&tree, path).unwrap() as usize;
                    for (i, node) in tree.nodes.iter().enumerate() {
                        let expect = if i == idx { now } else { ends[i] };
                        assert_eq!(node.end_time, expect, "end of {path:?} landed on node {i}");
                    }
                }
            }
            // ChildAfterParent, and the root is the only parentless node.
            for (i, node) in tree.nodes.iter().enumerate().skip(1) {
                assert!((node.parent as usize) < i);
            }
        }
    }

    fn explore(
        fields: &[(Vec<PathSegment>, Option<usize>)],
        exec: &mut Vec<Exec>,
        schedule: &mut Vec<Ev>,
        count: &mut usize,
    ) {
        replay(fields, schedule);
        *count += 1;
        for f in 0..fields.len() {
            let ev = match exec[f] {
                Exec::Idle if fields[f].1.is_none_or(|p| exec[p] == Exec::Done) => Ev::Start(f),
                Exec::Running => Ev::End(f),
                _ => continue,
            };
            let prev = exec[f];
            exec[f] = if matches!(ev, Ev::Start(_)) {
                Exec::Running
            } else {
                Exec::Done
            };
            schedule.push(ev);
            explore(fields, exec, schedule, count);
            schedule.pop();
            exec[f] = prev;
        }
    }

    /// Pins `spec/TraceTree.tla` to the code: every interleaving of the
    /// model's field events, on the real tree (including `last_started` and
    /// `node_matches_path`).
    #[test]
    fn end_field_matches_every_interleaving() {
        let fields = model_fields();
        let mut count = 0;
        explore(
            &fields,
            &mut vec![Exec::Idle; fields.len()],
            &mut Vec::new(),
            &mut count,
        );
        assert!(count > 10_000, "explored {count} schedules");
    }

    /// Two `(parent type, field)` keys that share a direct-mapped cache slot
    /// never hand one another's names or types to a node.
    #[test]
    fn field_cache_collisions_keep_names_and_types_apart() {
        let mut tree = TraceTree::new();
        let int = TypeRef::Named("Int".to_owned());
        let list = TypeRef::NonNull(Box::new(TypeRef::List(Box::new(TypeRef::Named(
            "B".to_owned(),
        )))));
        // slot = ((field >> 5) ^ (parent >> 5)) & 31: both keys use slot 1.
        let (p1, f1) = (0usize, 32usize);
        let (p2, f2) = (32 * 33, 32 * 32);
        assert_eq!(((f1 >> 5) ^ (p1 >> 5)) & 31, ((f2 >> 5) ^ (p2 >> 5)) & 31);
        for i in 0..6usize {
            let path = vec![field(&format!("n{i}"))];
            let name = format!("n{i}");
            let (parent, fld, pt, ty) = if i % 2 == 0 {
                (p1, f1, "A", &int)
            } else {
                (p2, f2, "B", &list)
            };
            tree.start_field(
                &path,
                &name,
                if i % 2 == 0 { "x" } else { "y" },
                pt,
                ty,
                parent,
                fld,
                1,
            );
            let node = &tree.nodes[tree.last_started as usize];
            assert_eq!(tree.strings.get(node.parent_type), pt);
            assert_eq!(
                tree.strings.get(node.original_field_name),
                if i % 2 == 0 { "x" } else { "y" }
            );
            assert_eq!(
                tree.strings.get(node.return_type),
                if i % 2 == 0 { "Int" } else { "[B]!" }
            );
        }
    }

    /// Child lookup over its implicit modes (linear scan, sequential list
    /// indices, indexed wide parent): `ensure_node` finds the one node per
    /// path, whatever order paths arrive in.
    #[test]
    fn ensure_node_agrees_with_a_map_in_every_lookup_mode() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..200 {
            let mut tree = TraceTree::new();
            let mut reference: HashMap<Vec<PathSegment>, u32> = HashMap::new();
            let ops = 20 + (round % 80);
            for i in 0..ops {
                let r = next();
                let seg = |v: u64| -> PathSegment {
                    if v.is_multiple_of(3) {
                        field(&format!("f{}", v % 23))
                    } else if round % 2 == 0 {
                        PathSegment::Index((v % 40) as usize)
                    } else {
                        PathSegment::Index(i.min((v % 40) as usize))
                    }
                };
                let path: Vec<PathSegment> =
                    (0..=(r % 2)).map(|d| seg(r >> (8 * (d + 1)))).collect();
                let got = tree.ensure_node(&path);
                for len in 1..=path.len() {
                    let prefix = path[..len].to_vec();
                    let at = node_at(&tree, &prefix).expect("prefix exists");
                    assert_eq!(*reference.entry(prefix).or_insert(at), at);
                }
                assert_eq!(reference[&path], got);
                assert_eq!(tree.nodes.len(), reference.len() + 1, "no duplicates");
            }
        }
    }

    /// TraceTree.tla / TraceLifecycle.tla: what `TraceState::step` does with
    /// events core's contract rules out (latent findings TL-2, TL-3).
    #[test]
    fn step_emits_once_and_records_nothing_after_the_end() {
        let state = TraceState::new(0);
        assert!(matches!(
            state.step(TraceEvent::FieldStart),
            Some((TraceAction::Record, _))
        ));
        assert!(matches!(
            state.step(TraceEvent::Respond),
            Some((TraceAction::Emit, _))
        ));
        assert_eq!(state.phase(), TracePhase::Finished);
        assert!(
            state.step(TraceEvent::Respond).is_none(),
            "a second end emits again"
        );
        assert!(
            state.step(TraceEvent::FieldStart).is_none(),
            "recorded after the end"
        );
        assert!(state.step(TraceEvent::Cancel).is_none());

        let streaming = TraceState::new(0);
        assert!(streaming.step(TraceEvent::SubscriptionField).is_none());
        assert_eq!(streaming.phase(), TracePhase::Streaming);
        assert!(streaming.ignores(TraceEvent::FieldStart));
        assert!(streaming.step(TraceEvent::Respond).is_none());
        assert_eq!(streaming.phase(), TracePhase::Finished);
    }
}
