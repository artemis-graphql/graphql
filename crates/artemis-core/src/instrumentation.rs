//! Execution & validation instrumentation hooks plus built-in depth, complexity,
//! and field timing instrumentations.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use artemis_parser as ast;

use crate::error::{GraphQLError, PathSegment};
use crate::executor::ExecutionResponse;
use crate::map::OrderedMap;
use crate::types::{FieldDef, ObjectType, Schema, TypeDef};
use crate::value::Value;

/// Opaque identity of one operation execution.
///
/// A single [`Instrumentation`] instance is usually shared (behind an `Arc`) by
/// many concurrent executions. Every hook of one execution receives the same
/// `ExecutionId`, and no two executions in the process share one, so stateful
/// instrumentations can keep per-execution state keyed by it instead of in one
/// shared buffer that concurrent executions would interleave into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExecutionId(u64);

impl ExecutionId {
    /// Allocate a fresh, process-unique execution id.
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// High-level execution metadata passed to [`Instrumentation::on_execute_start`],
/// [`Instrumentation::on_execute_end`], and [`Instrumentation::on_execute_cancelled`].
pub struct ExecutionInfo<'a> {
    /// Identity of this execution (shared with its [`FieldInstrumentationContext`]s).
    pub execution_id: ExecutionId,
    /// The schema being executed against.
    pub schema: &'a Schema,
    /// The parsed GraphQL document.
    pub document: &'a ast::Document,
    /// Optional operation name selected for execution.
    pub operation_name: Option<&'a str>,
    /// Operation type (`query`, `mutation`, `subscription`).
    pub operation_type: ast::OperationType,
}

/// Per-field metadata passed to [`Instrumentation::on_field_start`] and
/// [`Instrumentation::on_field_end`].
pub struct FieldInstrumentationContext<'a> {
    /// Identity of the execution resolving this field.
    pub execution_id: ExecutionId,
    /// Concrete parent object type.
    pub parent_type: &'a ObjectType,
    /// Field definition being resolved.
    pub field_def: &'a FieldDef,
    /// Response field name (alias if present, otherwise field name).
    pub response_name: &'a str,
    /// Response path to this field.
    pub path: &'a [PathSegment],
}

/// Lifecycle hooks for tracing, field timing, complexity/depth enforcement, and
/// custom response extensions.
///
/// All methods have no-op defaults so implementations only override the hooks
/// they care about. When no instrumentations are attached to a request, the
/// executor takes a zero-overhead fast path.
pub trait Instrumentation: Send + Sync {
    /// Called before parsing a GraphQL query string.
    fn on_parse_start(&self, _source: &str) {}

    /// Called after parsing completes (with any parse errors).
    fn on_parse_end(&self, _errors: &[GraphQLError]) {}

    /// Called before document validation runs.
    fn on_validate_start(&self, _schema: &Schema, _document: &ast::Document) {}

    /// Called after built-in validation rules run.
    ///
    /// Instrumentations such as [`MaxDepthInstrumentation`] and
    /// [`MaxComplexityInstrumentation`] push errors into `errors` here to abort
    /// execution before any resolvers run.
    fn on_validate_end(
        &self,
        _schema: &Schema,
        _document: &ast::Document,
        _errors: &mut Vec<GraphQLError>,
    ) {
    }

    /// Called immediately before executing the selected operation.
    fn on_execute_start(&self, _info: &ExecutionInfo<'_>) {}

    /// Called after operation execution completes, allowing extensions to be
    /// attached to the [`ExecutionResponse`].
    fn on_execute_end(&self, _info: &ExecutionInfo<'_>, _response: &mut ExecutionResponse) {}

    /// Called instead of [`Instrumentation::on_execute_end`] when an execution
    /// that reached [`Instrumentation::on_execute_start`] is dropped before it
    /// completes (client disconnect, timeout, or a panicking resolver).
    ///
    /// Exactly one of `on_execute_end` and `on_execute_cancelled` follows every
    /// `on_execute_start`, so per-execution state can always be released.
    fn on_execute_cancelled(&self, _info: &ExecutionInfo<'_>) {}

    /// Called before resolving a field. Optional opaque state returned here is
    /// handed back to [`Instrumentation::on_field_end`].
    fn on_field_start(
        &self,
        _ctx: &FieldInstrumentationContext<'_>,
    ) -> Option<Box<dyn Any + Send>> {
        None
    }

    /// Called after a field finishes resolving (with the resolver result).
    fn on_field_end(
        &self,
        _ctx: &FieldInstrumentationContext<'_>,
        _state: Option<Box<dyn Any + Send>>,
        _result: Result<&Value, &GraphQLError>,
    ) {
    }
}

// ---------------------------------------------------------------------------
// Built-in: MaxDepthInstrumentation
// ---------------------------------------------------------------------------

/// Enforces a maximum selection-set nesting depth during validation.
///
/// Depth is counted as nested field selections: `{ a }` has depth 1,
/// `{ a { b } }` has depth 2. Fragment spreads and inline fragments are expanded
/// transparently (and cyclic fragments are guarded).
#[derive(Debug, Clone, Copy)]
pub struct MaxDepthInstrumentation {
    max_depth: usize,
    ignore_introspection: bool,
}

impl MaxDepthInstrumentation {
    /// Create a depth limiter rejecting queries deeper than `max_depth`.
    pub const fn new(max_depth: usize) -> Self {
        Self {
            max_depth,
            ignore_introspection: false,
        }
    }

    /// Skip depth counting for `__schema`, `__type`, and `__typename` subtrees.
    pub const fn ignore_introspection(mut self, ignore: bool) -> Self {
        self.ignore_introspection = ignore;
        self
    }

    /// Compute the maximum selection depth across all operations in `document`.
    pub fn measure_document(&self, document: &ast::Document) -> usize {
        let frag_index = FragmentIndex::from_document(document);
        let frag_nodes: Vec<(usize, Vec<(usize, usize)>)> = frag_index
            .defs
            .iter()
            .map(|frag| {
                let mut edges = Vec::new();
                let own_depth =
                    self.collect_depth(&frag.selection_set, &frag_index.by_name, 0, &mut edges);
                (own_depth, edges)
            })
            .collect();

        let frag_depths = solve_fragment_depths(&frag_nodes);

        let mut max_seen = 0usize;
        for def in &document.definitions {
            if let ast::Definition::Operation(op) = def {
                let mut edges = Vec::new();
                let own_depth =
                    self.collect_depth(&op.selection_set, &frag_index.by_name, 0, &mut edges);
                let mut op_depth = own_depth;
                for (target, rel_depth) in edges {
                    op_depth = op_depth.max(rel_depth.saturating_add(frag_depths[target]));
                }
                max_seen = max_seen.max(op_depth);
            }
        }
        max_seen
    }

    fn collect_depth(
        &self,
        ss: &ast::SelectionSet,
        frag_ids: &HashMap<&str, usize>,
        current_depth: usize,
        edges: &mut Vec<(usize, usize)>,
    ) -> usize {
        let mut max_depth = current_depth;
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    if self.ignore_introspection && field.name.as_str().starts_with("__") {
                        continue;
                    }
                    let next = current_depth.saturating_add(1);
                    let branch = match &field.selection_set {
                        Some(sub) => self.collect_depth(sub, frag_ids, next, edges),
                        None => next,
                    };
                    max_depth = max_depth.max(branch);
                }
                ast::Selection::InlineFragment(inline) => {
                    let branch =
                        self.collect_depth(&inline.selection_set, frag_ids, current_depth, edges);
                    max_depth = max_depth.max(branch);
                }
                ast::Selection::FragmentSpread(spread) => {
                    if let Some(&target) = frag_ids.get(spread.fragment_name.as_str()) {
                        edges.push((target, current_depth));
                    }
                }
            }
        }
        max_depth
    }
}

impl Instrumentation for MaxDepthInstrumentation {
    fn on_validate_end(
        &self,
        _schema: &Schema,
        document: &ast::Document,
        errors: &mut Vec<GraphQLError>,
    ) {
        let depth = self.measure_document(document);
        if depth > self.max_depth {
            errors.push(GraphQLError::new(format!(
                "Query depth {depth} exceeds maximum allowed depth of {}.",
                self.max_depth
            )));
        }
    }
}

// ---------------------------------------------------------------------------
// Built-in: MaxComplexityInstrumentation
// ---------------------------------------------------------------------------

/// Enforces a maximum static query complexity score during validation.
///
/// By default, each selected field contributes `1` plus the sum of its child
/// complexity; list fields can optionally multiply their child complexity by a
/// configurable factor (or by a numeric limit argument such as `first`/`limit`).
///
/// Complexity is measured statically, before variables are known. A limit
/// argument supplied through a variable (`first: $n`) is therefore charged the
/// conservative [variable list multiplier](Self::with_variable_list_multiplier)
/// (default `100`) rather than being treated as an unbounded-but-free list, so
/// clients cannot bypass the limit by moving a large page size into variables.
#[derive(Debug, Clone, Copy)]
pub struct MaxComplexityInstrumentation {
    max_complexity: usize,
    default_field_cost: usize,
    default_list_multiplier: usize,
    variable_list_multiplier: usize,
}

impl MaxComplexityInstrumentation {
    /// Create a complexity limiter rejecting operations exceeding `max_complexity`.
    pub const fn new(max_complexity: usize) -> Self {
        Self {
            max_complexity,
            default_field_cost: 1,
            default_list_multiplier: 1,
            variable_list_multiplier: DEFAULT_VARIABLE_LIST_MULTIPLIER,
        }
    }

    /// Configure the default list-field multiplier (default `1`).
    pub const fn with_list_multiplier(mut self, multiplier: usize) -> Self {
        self.default_list_multiplier = multiplier;
        self
    }

    /// Configure the multiplier charged when a list limit argument
    /// (`first`/`last`/`limit`) is supplied through a variable (default `100`).
    ///
    /// Set this to the largest page size your resolvers accept so the static
    /// estimate is an upper bound on the real cost.
    pub const fn with_variable_list_multiplier(mut self, multiplier: usize) -> Self {
        self.variable_list_multiplier = multiplier;
        self
    }

    /// Compute the maximum static complexity across all operations in `document`.
    pub fn measure_document(&self, schema: &Schema, document: &ast::Document) -> usize {
        let frag_index = FragmentIndex::from_document(document);
        let frag_nodes: Vec<(usize, Vec<(usize, usize)>)> = frag_index
            .defs
            .iter()
            .map(|frag| {
                let mut edges = Vec::new();
                let own_cost = self.collect_cost(
                    schema,
                    Some(frag.type_condition.as_str()),
                    &frag.selection_set,
                    &frag_index.by_name,
                    1,
                    &mut edges,
                );
                (own_cost, edges)
            })
            .collect();

        let frag_costs = solve_fragment_costs(&frag_nodes);

        let mut max_seen = 0usize;
        for def in &document.definitions {
            if let ast::Definition::Operation(op) = def {
                let parent = schema.root_type(op.operation_type).map(|o| o.name.as_str());
                let mut edges = Vec::new();
                let own_cost = self.collect_cost(
                    schema,
                    parent,
                    &op.selection_set,
                    &frag_index.by_name,
                    1,
                    &mut edges,
                );
                let mut op_cost = own_cost;
                for (target, mult) in edges {
                    op_cost = op_cost.saturating_add(mult.saturating_mul(frag_costs[target]));
                }
                max_seen = max_seen.max(op_cost);
            }
        }
        max_seen
    }

    fn collect_cost(
        &self,
        schema: &Schema,
        parent_type: Option<&str>,
        ss: &ast::SelectionSet,
        frag_ids: &HashMap<&str, usize>,
        enclosing_multiplier: usize,
        edges: &mut Vec<(usize, usize)>,
    ) -> usize {
        let mut total = 0usize;
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    let fdef =
                        parent_type.and_then(|p| schema.get_field_def(p, field.name.as_str()));
                    let is_list = fdef
                        .as_ref()
                        .is_some_and(|fd| fd.ty.nullable_type().is_list());
                    let child_parent = fdef
                        .as_ref()
                        .and_then(|fd| schema.get_type(fd.ty.named_type()))
                        .filter(|t| t.is_composite_type())
                        .map(TypeDef::name);

                    let field_multiplier = if is_list {
                        match extract_limit_arg(field) {
                            Some(LimitArg::Literal(n)) => n,
                            Some(LimitArg::Variable) => self
                                .variable_list_multiplier
                                .max(self.default_list_multiplier),
                            None => self.default_list_multiplier,
                        }
                    } else {
                        1
                    };

                    total = total.saturating_add(
                        enclosing_multiplier.saturating_mul(self.default_field_cost),
                    );

                    let child_multiplier = enclosing_multiplier.saturating_mul(field_multiplier);
                    if let Some(sub) = &field.selection_set
                        && child_multiplier > 0
                    {
                        let child_cost = self.collect_cost(
                            schema,
                            child_parent,
                            sub,
                            frag_ids,
                            child_multiplier,
                            edges,
                        );
                        total = total.saturating_add(child_cost);
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    let next_parent = inline
                        .type_condition
                        .as_ref()
                        .map_or(parent_type, |tc| Some(tc.as_str()));
                    let sub = self.collect_cost(
                        schema,
                        next_parent,
                        &inline.selection_set,
                        frag_ids,
                        enclosing_multiplier,
                        edges,
                    );
                    total = total.saturating_add(sub);
                }
                ast::Selection::FragmentSpread(spread) => {
                    if enclosing_multiplier > 0
                        && let Some(&target) = frag_ids.get(spread.fragment_name.as_str())
                    {
                        edges.push((target, enclosing_multiplier));
                    }
                }
            }
        }
        total
    }
}

/// Default multiplier charged for a list limit argument supplied via a variable.
const DEFAULT_VARIABLE_LIST_MULTIPLIER: usize = 100;

/// A `first`/`last`/`limit` argument as seen by the static complexity estimate.
enum LimitArg {
    /// An integer literal (`first: 10`).
    Literal(usize),
    /// A variable (`first: $n`) whose runtime value is not known statically.
    Variable,
}

fn extract_limit_arg(field: &ast::Field) -> Option<LimitArg> {
    for arg in &field.arguments {
        if !matches!(arg.name.as_str(), "first" | "last" | "limit") {
            continue;
        }
        match &arg.value.kind {
            ast::ValueKind::Int(s) => {
                // An out-of-range literal saturates rather than falling back to `1`.
                return Some(LimitArg::Literal(
                    s.parse::<usize>()
                        .unwrap_or(if s.starts_with('-') { 0 } else { usize::MAX }),
                ));
            }
            ast::ValueKind::Variable(_) => return Some(LimitArg::Variable),
            _ => {}
        }
    }
    None
}

impl Instrumentation for MaxComplexityInstrumentation {
    fn on_validate_end(
        &self,
        schema: &Schema,
        document: &ast::Document,
        errors: &mut Vec<GraphQLError>,
    ) {
        let complexity = self.measure_document(schema, document);
        if complexity > self.max_complexity {
            errors.push(GraphQLError::new(format!(
                "Query complexity {complexity} exceeds maximum allowed complexity of {}.",
                self.max_complexity
            )));
        }
    }
}

// ---------------------------------------------------------------------------
// Built-in: FieldTimingInstrumentation
// ---------------------------------------------------------------------------

/// Recorded timing sample for a single resolved GraphQL field.
#[derive(Debug, Clone)]
pub struct FieldTiming {
    /// Concrete parent type name.
    pub parent_type: String,
    /// Schema field name.
    pub field_name: String,
    /// Response path to this field.
    pub path: Vec<PathSegment>,
    /// Elapsed wall-clock duration for resolving this field.
    pub duration: Duration,
}

/// Lifecycle of one execution's recording session inside a
/// [`FieldTimingInstrumentation`].
///
/// Model-checked in `spec/FieldTiming.tla`; [`timing_transition`] is pinned to
/// that spec's transition table by a unit test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimingPhase {
    /// No session exists for this execution (not started, or already finished).
    Absent,
    /// `on_execute_start` ran: samples of this execution are being recorded.
    Recording,
}

/// Hook of one execution observed by a [`FieldTimingInstrumentation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimingEvent {
    ExecuteStart,
    FieldEnd,
    ExecuteEnd,
    ExecuteCancelled,
}

/// Side effect to apply on the session after a [`timing_transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimingAction {
    /// Create an empty session for this execution.
    Open,
    /// Append the field sample to this execution's session.
    Record,
    /// Remove the session, attach its samples to the response, and keep them
    /// as the [`FieldTimingInstrumentation::timings`] snapshot.
    Publish,
    /// Remove the session and drop its samples.
    Discard,
    /// Nothing to do (the event does not belong to a live session).
    Ignore,
}

/// Pure transition function of one execution's timing session.
///
/// Every `(phase, event)` pair is decided here; nothing else writes a session.
pub(crate) const fn timing_transition(
    phase: TimingPhase,
    event: TimingEvent,
) -> (TimingPhase, TimingAction) {
    use TimingAction as A;
    use TimingEvent as E;
    use TimingPhase as P;
    match (phase, event) {
        // A start always begins from an empty sample set (a repeated start for
        // the same id restarts the session rather than mixing two runs).
        (P::Absent | P::Recording, E::ExecuteStart) => (P::Recording, A::Open),
        (P::Recording, E::FieldEnd) => (P::Recording, A::Record),
        // `on_execute_end` publishes the session's samples (an empty set when
        // this instance never saw the execution start).
        (P::Recording | P::Absent, E::ExecuteEnd) => (P::Absent, A::Publish),
        (P::Recording, E::ExecuteCancelled) => (P::Absent, A::Discard),
        // Hooks of an execution this instance never saw start (or that already
        // finished) must not touch any other execution's samples.
        (P::Absent, E::FieldEnd | E::ExecuteCancelled) => (P::Absent, A::Ignore),
    }
}

/// Fibonacci hasher for [`ExecutionId`] keys (sequential `u64`s): one multiply
/// instead of `SipHash` on the per-field `on_field_end` path.
#[derive(Debug, Default, Clone, Copy)]
struct BuildExecutionIdHasher;

#[derive(Default)]
struct ExecutionIdHasher(u64);

impl std::hash::BuildHasher for BuildExecutionIdHasher {
    type Hasher = ExecutionIdHasher;
    fn build_hasher(&self) -> ExecutionIdHasher {
        ExecutionIdHasher(0)
    }
}

impl std::hash::Hasher for ExecutionIdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// Compact interned path segment inside a [`CompactSession`].
#[derive(Debug, Clone, Copy)]
enum CompactPathSeg {
    Field(u32),
    Index(usize),
}

/// Compact fixed-size timing sample stored inside a [`CompactSession`].
#[derive(Debug, Clone, Copy)]
struct CompactSample {
    parent_type: u32,
    field_name: u32,
    path_start: u32,
    path_len: u32,
    duration: Duration,
}

/// Borrowed field-end payload passed into [`TimingSessions::apply`] so
/// `on_field_end` performs zero heap allocations per resolved field.
#[derive(Clone, Copy)]
struct RawFieldSample<'a> {
    parent_type: &'a str,
    field_name: &'a str,
    path: &'a [PathSegment],
    duration: Duration,
}

/// String-interned, flat-buffer timing storage for a single execution.
///
/// Avoids cloning `parent_type`, `field_name`, and `Vec<PathSegment>` on every
/// field resolution; public [`FieldTiming`] entries are materialized lazily
/// only when [`FieldTimingInstrumentation::timings`] is called.
#[derive(Debug, Default, Clone)]
struct CompactSession {
    strings: OrderedMap<String, u32>,
    path_segs: Vec<CompactPathSeg>,
    samples: Vec<CompactSample>,
}

impl CompactSession {
    #[inline]
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.strings.get(s) {
            return id;
        }
        let id = u32::try_from(self.strings.len()).expect("timing string interner overflow");
        self.strings.push_unique(s.to_owned(), id);
        id
    }

    fn record(&mut self, raw: RawFieldSample<'_>) {
        let parent_type = self.intern(raw.parent_type);
        let field_name = self.intern(raw.field_name);
        let path_start = u32::try_from(self.path_segs.len()).expect("timing path buffer overflow");
        self.path_segs.reserve(raw.path.len());
        for seg in raw.path {
            let compact = match seg {
                PathSegment::Field(name) => CompactPathSeg::Field(self.intern(name)),
                PathSegment::Index(idx) => CompactPathSeg::Index(*idx),
            };
            self.path_segs.push(compact);
        }
        let path_len = u32::try_from(raw.path.len()).expect("timing path length overflow");
        self.samples.push(CompactSample {
            parent_type,
            field_name,
            path_start,
            path_len,
            duration: raw.duration,
        });
    }

    fn to_field_timings(&self) -> Vec<FieldTiming> {
        let table = self.strings.as_slice();
        let mut out = Vec::with_capacity(self.samples.len());
        for sample in &self.samples {
            let start = sample.path_start as usize;
            let end = start + sample.path_len as usize;
            let mut path = Vec::with_capacity(sample.path_len as usize);
            for &seg in &self.path_segs[start..end] {
                match seg {
                    CompactPathSeg::Field(id) => {
                        path.push(PathSegment::Field(table[id as usize].0.clone()));
                    }
                    CompactPathSeg::Index(idx) => path.push(PathSegment::Index(idx)),
                }
            }
            out.push(FieldTiming {
                parent_type: table[sample.parent_type as usize].0.clone(),
                field_name: table[sample.field_name as usize].0.clone(),
                path,
                duration: sample.duration,
            });
        }
        out
    }

    fn to_tracing_value(&self) -> Value {
        let table = self.strings.as_slice();
        let mut resolvers = Vec::with_capacity(self.samples.len());
        for sample in &self.samples {
            let mut m = OrderedMap::with_capacity(4);
            m.push_unique(
                "parentType".to_owned(),
                Value::String(table[sample.parent_type as usize].0.clone()),
            );
            m.push_unique(
                "fieldName".to_owned(),
                Value::String(table[sample.field_name as usize].0.clone()),
            );
            let start = sample.path_start as usize;
            let end = start + sample.path_len as usize;
            let mut path_vals = Vec::with_capacity(sample.path_len as usize);
            for &seg in &self.path_segs[start..end] {
                match seg {
                    CompactPathSeg::Field(id) => {
                        path_vals.push(Value::String(table[id as usize].0.clone()));
                    }
                    CompactPathSeg::Index(i) => {
                        path_vals.push(Value::Int(i64::try_from(i).unwrap_or(i64::MAX)));
                    }
                }
            }
            m.push_unique("path".to_owned(), Value::List(path_vals));
            m.push_unique(
                "durationNs".to_owned(),
                Value::Int(i64::try_from(sample.duration.as_nanos()).unwrap_or(i64::MAX)),
            );
            resolvers.push(Value::Object(m));
        }
        let mut tracing = OrderedMap::with_capacity(1);
        tracing.push_unique("resolvers".to_owned(), Value::List(resolvers));
        Value::Object(tracing)
    }
}

/// Zero-HashMap inline map for the common 0–1 concurrent execution case,
/// promoting to a Fibonacci-hashed `HashMap` when multiple executions overlap.
#[derive(Debug, Default)]
enum RecordingSessions {
    #[default]
    Empty,
    One(ExecutionId, CompactSession),
    Many(HashMap<ExecutionId, CompactSession, BuildExecutionIdHasher>),
}

impl RecordingSessions {
    #[inline]
    fn contains(&self, id: ExecutionId) -> bool {
        match self {
            Self::Empty => false,
            Self::One(cur, _) => *cur == id,
            Self::Many(map) => map.contains_key(&id),
        }
    }

    #[inline]
    fn open(&mut self, id: ExecutionId) {
        match std::mem::take(self) {
            Self::Empty => {
                *self = Self::One(id, CompactSession::default());
            }
            Self::One(cur, session) => {
                if cur == id {
                    *self = Self::One(id, CompactSession::default());
                } else {
                    let mut map = HashMap::with_capacity_and_hasher(4, BuildExecutionIdHasher);
                    map.insert(cur, session);
                    map.insert(id, CompactSession::default());
                    *self = Self::Many(map);
                }
            }
            Self::Many(mut map) => {
                map.insert(id, CompactSession::default());
                *self = Self::Many(map);
            }
        }
    }

    #[inline]
    fn get_mut(&mut self, id: ExecutionId) -> Option<&mut CompactSession> {
        match self {
            Self::Empty => None,
            Self::One(cur, session) => (*cur == id).then_some(session),
            Self::Many(map) => map.get_mut(&id),
        }
    }

    #[inline]
    fn remove(&mut self, id: ExecutionId) -> Option<CompactSession> {
        match self {
            Self::Empty => None,
            Self::One(cur, _) => {
                if *cur == id {
                    match std::mem::take(self) {
                        Self::One(_, session) => Some(session),
                        _ => unreachable!(),
                    }
                } else {
                    None
                }
            }
            Self::Many(map) => map.remove(&id),
        }
    }
}

/// All sessions of one [`FieldTimingInstrumentation`]: one per in-flight
/// execution, plus the samples of the most recently finished execution.
#[derive(Debug, Default)]
struct TimingSessions {
    recording: RecordingSessions,
    last_finished: CompactSession,
}

impl TimingSessions {
    /// Apply `event` for execution `id` (the only writer of any session).
    fn apply(&mut self, id: ExecutionId, event: TimingEvent, sample: Option<RawFieldSample<'_>>) {
        let phase = if self.recording.contains(id) {
            TimingPhase::Recording
        } else {
            TimingPhase::Absent
        };
        match timing_transition(phase, event).1 {
            TimingAction::Open => {
                self.recording.open(id);
            }
            TimingAction::Record => {
                if let (Some(session), Some(sample)) = (self.recording.get_mut(id), sample) {
                    session.record(sample);
                }
            }
            TimingAction::Publish => {
                self.last_finished = self.recording.remove(id).unwrap_or_default();
            }
            TimingAction::Discard => {
                self.recording.remove(id);
            }
            TimingAction::Ignore => {}
        }
    }
}

/// Records per-field resolution durations and optionally attaches a `tracing`
/// summary to `response.extensions`.
///
/// One instance may be shared by any number of concurrent executions: samples
/// are recorded per [`ExecutionId`], so each response's `tracing` holds exactly
/// the fields of that execution.
#[derive(Debug, Default)]
pub struct FieldTimingInstrumentation {
    attach_extensions: bool,
    sessions: Mutex<TimingSessions>,
}

impl FieldTimingInstrumentation {
    /// Create a new `FieldTimingInstrumentation`.
    pub fn new(attach_extensions: bool) -> Self {
        Self {
            attach_extensions,
            sessions: Mutex::new(TimingSessions::default()),
        }
    }

    /// Return a snapshot of the [`FieldTiming`] entries of the most recently
    /// finished execution.
    pub fn timings(&self) -> Vec<FieldTiming> {
        self.lock().last_finished.to_field_timings()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TimingSessions> {
        // Poison-tolerant: `on_execute_cancelled` may run while a panicking
        // resolver unwinds, and every session write is a single complete step.
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Instrumentation for FieldTimingInstrumentation {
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
        let Some(started) = state.and_then(|s| s.downcast::<Instant>().ok()) else {
            return;
        };
        let duration = started.elapsed();
        let sample = RawFieldSample {
            parent_type: &ctx.parent_type.name,
            field_name: &ctx.field_def.name,
            path: ctx.path,
            duration,
        };
        self.lock()
            .apply(ctx.execution_id, TimingEvent::FieldEnd, Some(sample));
    }

    fn on_execute_start(&self, info: &ExecutionInfo<'_>) {
        self.lock()
            .apply(info.execution_id, TimingEvent::ExecuteStart, None);
    }

    fn on_execute_cancelled(&self, info: &ExecutionInfo<'_>) {
        self.lock()
            .apply(info.execution_id, TimingEvent::ExecuteCancelled, None);
    }

    fn on_execute_end(&self, info: &ExecutionInfo<'_>, response: &mut ExecutionResponse) {
        let tracing_val = {
            let mut sessions = self.lock();
            sessions.apply(info.execution_id, TimingEvent::ExecuteEnd, None);
            if !self.attach_extensions {
                return;
            }
            sessions.last_finished.to_tracing_value()
        };
        response
            .extensions
            .insert("tracing".to_owned(), tracing_val);
    }
}

struct FragmentIndex<'a> {
    defs: Vec<&'a ast::FragmentDefinition>,
    by_name: HashMap<&'a str, usize>,
}

impl<'a> FragmentIndex<'a> {
    fn from_document(document: &'a ast::Document) -> Self {
        let mut defs = Vec::new();
        let mut by_name = HashMap::new();
        for def in &document.definitions {
            if let ast::Definition::Fragment(frag) = def
                && !by_name.contains_key(frag.name.as_str())
            {
                let id = defs.len();
                by_name.insert(frag.name.as_str(), id);
                defs.push(frag);
            }
        }
        Self { defs, by_name }
    }
}

/// Explicit per-node state for Tarjan's strongly connected components algorithm.
#[derive(Clone, Copy)]
enum TarjanNodeState {
    Unvisited,
    OnStack(usize),
    Assigned,
}

/// Compute strongly connected components of a directed graph in reverse
/// topological order (sinks first), running in O(V + E) time.
fn tarjan_sccs(nodes: &[(usize, Vec<(usize, usize)>)]) -> Vec<Vec<usize>> {
    struct Tarjan<'a> {
        nodes: &'a [(usize, Vec<(usize, usize)>)],
        state: Vec<TarjanNodeState>,
        stack: Vec<usize>,
        next_index: usize,
        sccs: Vec<Vec<usize>>,
    }

    impl Tarjan<'_> {
        fn visit(&mut self, v: usize) -> usize {
            let idx = self.next_index;
            self.next_index += 1;
            self.state[v] = TarjanNodeState::OnStack(idx);
            self.stack.push(v);

            let mut low = idx;
            for &(w, _) in &self.nodes[v].1 {
                match self.state[w] {
                    TarjanNodeState::Unvisited => {
                        let w_low = self.visit(w);
                        low = low.min(w_low);
                    }
                    TarjanNodeState::OnStack(w_idx) => {
                        low = low.min(w_idx);
                    }
                    TarjanNodeState::Assigned => {}
                }
            }

            if low == idx {
                let mut component = Vec::new();
                while let Some(w) = self.stack.pop() {
                    self.state[w] = TarjanNodeState::Assigned;
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                self.sccs.push(component);
            }

            low
        }
    }

    let n = nodes.len();
    let mut tarjan = Tarjan {
        nodes,
        state: vec![TarjanNodeState::Unvisited; n],
        stack: Vec::with_capacity(n),
        next_index: 0,
        sccs: Vec::new(),
    };

    for v in 0..n {
        if matches!(tarjan.state[v], TarjanNodeState::Unvisited) {
            tarjan.visit(v);
        }
    }

    tarjan.sccs
}

fn solve_fragment_depths(nodes: &[(usize, Vec<(usize, usize)>)]) -> Vec<usize> {
    let mut depths = vec![0usize; nodes.len()];
    let mut in_scc = vec![false; nodes.len()];

    for scc in tarjan_sccs(nodes) {
        let is_cyclic = scc.len() > 1
            || (scc.len() == 1 && nodes[scc[0]].1.iter().any(|&(target, _)| target == scc[0]));

        if !is_cyclic {
            let u = scc[0];
            let mut best = nodes[u].0;
            for &(target, rel_depth) in &nodes[u].1 {
                best = best.max(rel_depth.saturating_add(depths[target]));
            }
            depths[u] = best;
            continue;
        }

        // Cyclic SCC: compute an order-independent, O(V + E) upper bound across
        // all simple paths inside the component without poisoning memo entries.
        for &u in &scc {
            in_scc[u] = true;
        }

        let mut scc_base = 0usize;
        let mut scc_internal_edges = 0usize;
        for &u in &scc {
            let mut base = nodes[u].0;
            let mut max_internal = 0usize;
            for &(target, rel_depth) in &nodes[u].1 {
                if in_scc[target] {
                    max_internal = max_internal.max(rel_depth);
                } else {
                    base = base.max(rel_depth.saturating_add(depths[target]));
                }
            }
            scc_base = scc_base.max(base);
            scc_internal_edges = scc_internal_edges.saturating_add(max_internal);
        }

        let scc_depth = scc_base.saturating_add(scc_internal_edges);
        for &u in &scc {
            depths[u] = scc_depth;
            in_scc[u] = false;
        }
    }

    depths
}

fn solve_fragment_costs(nodes: &[(usize, Vec<(usize, usize)>)]) -> Vec<usize> {
    let mut costs = vec![0usize; nodes.len()];
    let mut in_scc = vec![false; nodes.len()];

    for scc in tarjan_sccs(nodes) {
        let is_cyclic = scc.len() > 1
            || (scc.len() == 1 && nodes[scc[0]].1.iter().any(|&(target, _)| target == scc[0]));

        if !is_cyclic {
            let u = scc[0];
            let mut total = nodes[u].0;
            for &(target, mult) in &nodes[u].1 {
                total = total.saturating_add(mult.saturating_mul(costs[target]));
            }
            costs[u] = total;
            continue;
        }

        // Cyclic SCC: if any node in the cycle contributes positive cost (directly
        // or via an outgoing acyclic edge), unrolling the cycle has unbounded cost.
        for &u in &scc {
            in_scc[u] = true;
        }

        let mut has_positive_cost = false;
        for &u in &scc {
            if nodes[u].0 > 0 {
                has_positive_cost = true;
            }
            for &(target, mult) in &nodes[u].1 {
                if !in_scc[target] && mult.saturating_mul(costs[target]) > 0 {
                    has_positive_cost = true;
                }
            }
        }

        let scc_cost = if has_positive_cost { usize::MAX } else { 0 };
        for &u in &scc {
            costs[u] = scc_cost;
            in_scc[u] = false;
        }
    }

    costs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins [`timing_transition`] to `Transition(p, ev)` in `spec/FieldTiming.tla`.
    #[test]
    fn timing_transition_agrees_with_spec_on_every_pair() {
        use TimingAction as A;
        use TimingEvent as E;
        use TimingPhase as P;

        for phase in [P::Absent, P::Recording] {
            for event in [
                E::ExecuteStart,
                E::FieldEnd,
                E::ExecuteEnd,
                E::ExecuteCancelled,
            ] {
                let expected = match (phase, event) {
                    (_, E::ExecuteStart) => (P::Recording, A::Open),
                    (P::Recording, E::FieldEnd) => (P::Recording, A::Record),
                    (_, E::ExecuteEnd) => (P::Absent, A::Publish),
                    (P::Recording, E::ExecuteCancelled) => (P::Absent, A::Discard),
                    (P::Absent, E::FieldEnd | E::ExecuteCancelled) => (P::Absent, A::Ignore),
                };
                assert_eq!(
                    timing_transition(phase, event),
                    expected,
                    "mismatch for ({phase:?}, {event:?})"
                );
            }
        }
    }
}
