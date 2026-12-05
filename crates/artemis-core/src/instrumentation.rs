//! Execution & validation instrumentation hooks plus built-in depth, complexity,
//! and field timing instrumentations.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use artemis_parser as ast;

use crate::error::{GraphQLError, PathSegment};
use crate::executor::ExecutionResponse;
use crate::map::OrderedMap;
use crate::types::{FieldDef, ObjectType, Schema, TypeDef};
use crate::value::Value;

/// High-level execution metadata passed to [`Instrumentation::on_execute_start`]
/// and [`Instrumentation::on_execute_end`].
pub struct ExecutionInfo<'a> {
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

/// Records per-field resolution durations and optionally attaches a `tracing`
/// summary to `response.extensions`.
#[derive(Debug, Default)]
pub struct FieldTimingInstrumentation {
    attach_extensions: bool,
    timings: Mutex<Vec<FieldTiming>>,
}

impl FieldTimingInstrumentation {
    /// Create a new `FieldTimingInstrumentation`.
    pub fn new(attach_extensions: bool) -> Self {
        Self {
            attach_extensions,
            timings: Mutex::new(Vec::new()),
        }
    }

    /// Return a snapshot of all recorded [`FieldTiming`] entries.
    pub fn timings(&self) -> Vec<FieldTiming> {
        self.timings
            .lock()
            .expect("FieldTimingInstrumentation lock poisoned")
            .clone()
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
        self.timings
            .lock()
            .expect("FieldTimingInstrumentation lock poisoned")
            .push(FieldTiming {
                parent_type: ctx.parent_type.name.clone(),
                field_name: ctx.field_def.name.clone(),
                path: ctx.path.to_vec(),
                duration,
            });
    }

    fn on_execute_start(&self, _info: &ExecutionInfo<'_>) {
        // Start each execution with a fresh sample set so a reused instance does not
        // grow without bound or attach a previous request's timings to this response.
        self.timings
            .lock()
            .expect("FieldTimingInstrumentation lock poisoned")
            .clear();
    }

    fn on_execute_end(&self, _info: &ExecutionInfo<'_>, response: &mut ExecutionResponse) {
        if !self.attach_extensions {
            return;
        }
        let entries = self.timings();
        let resolvers: Vec<Value> = entries
            .into_iter()
            .map(|t| {
                let mut m = OrderedMap::with_capacity(4);
                m.insert("parentType".to_owned(), Value::String(t.parent_type));
                m.insert("fieldName".to_owned(), Value::String(t.field_name));
                let path_vals = t
                    .path
                    .into_iter()
                    .map(|seg| match seg {
                        PathSegment::Field(s) => Value::String(s),
                        PathSegment::Index(i) => Value::Int(i64::try_from(i).unwrap_or(i64::MAX)),
                    })
                    .collect();
                m.insert("path".to_owned(), Value::List(path_vals));
                m.insert(
                    "durationNs".to_owned(),
                    Value::Int(i64::try_from(t.duration.as_nanos()).unwrap_or(i64::MAX)),
                );
                Value::Object(m)
            })
            .collect();
        let mut tracing = OrderedMap::with_capacity(1);
        tracing.insert("resolvers".to_owned(), Value::List(resolvers));
        response
            .extensions
            .insert("tracing".to_owned(), Value::Object(tracing));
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
