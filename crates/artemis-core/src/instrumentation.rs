//! Execution & validation instrumentation hooks plus built-in depth, complexity,
//! and field timing instrumentations.

use std::any::Any;
use std::collections::{HashMap, HashSet};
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
        let fragments = index_fragments(document);
        let mut max_seen = 0;
        for def in &document.definitions {
            if let ast::Definition::Operation(op) = def {
                let mut active = HashSet::new();
                let depth = self.selection_set_depth(&op.selection_set, &fragments, &mut active, 0);
                max_seen = max_seen.max(depth);
            }
        }
        max_seen
    }

    fn selection_set_depth<'a>(
        &self,
        ss: &'a ast::SelectionSet,
        fragments: &HashMap<&'a str, &'a ast::FragmentDefinition>,
        active_frags: &mut HashSet<&'a str>,
        current_depth: usize,
    ) -> usize {
        let mut max_depth = current_depth;
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    if self.ignore_introspection && field.name.as_str().starts_with("__") {
                        continue;
                    }
                    let next = current_depth + 1;
                    let branch = match &field.selection_set {
                        Some(sub) => self.selection_set_depth(sub, fragments, active_frags, next),
                        None => next,
                    };
                    max_depth = max_depth.max(branch);
                }
                ast::Selection::InlineFragment(inline) => {
                    let branch = self.selection_set_depth(
                        &inline.selection_set,
                        fragments,
                        active_frags,
                        current_depth,
                    );
                    max_depth = max_depth.max(branch);
                }
                ast::Selection::FragmentSpread(spread) => {
                    let fname = spread.fragment_name.as_str();
                    if active_frags.insert(fname) {
                        if let Some(&frag) = fragments.get(fname) {
                            let branch = self.selection_set_depth(
                                &frag.selection_set,
                                fragments,
                                active_frags,
                                current_depth,
                            );
                            max_depth = max_depth.max(branch);
                        }
                        active_frags.remove(fname);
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
#[derive(Debug, Clone, Copy)]
pub struct MaxComplexityInstrumentation {
    max_complexity: usize,
    default_field_cost: usize,
    default_list_multiplier: usize,
}

impl MaxComplexityInstrumentation {
    /// Create a complexity limiter rejecting operations exceeding `max_complexity`.
    pub const fn new(max_complexity: usize) -> Self {
        Self {
            max_complexity,
            default_field_cost: 1,
            default_list_multiplier: 1,
        }
    }

    /// Configure the default list-field multiplier (default `1`).
    pub const fn with_list_multiplier(mut self, multiplier: usize) -> Self {
        self.default_list_multiplier = multiplier;
        self
    }

    /// Compute the maximum static complexity across all operations in `document`.
    pub fn measure_document(&self, schema: &Schema, document: &ast::Document) -> usize {
        let fragments = index_fragments(document);
        let mut max_seen = 0;
        for def in &document.definitions {
            if let ast::Definition::Operation(op) = def {
                let parent = schema.root_type(op.operation_type).map(|o| o.name.as_str());
                let mut active = HashSet::new();
                let cost = self.selection_set_cost(
                    schema,
                    parent,
                    &op.selection_set,
                    &fragments,
                    &mut active,
                );
                max_seen = max_seen.max(cost);
            }
        }
        max_seen
    }

    fn selection_set_cost<'a>(
        &self,
        schema: &Schema,
        parent_type: Option<&str>,
        ss: &'a ast::SelectionSet,
        fragments: &HashMap<&'a str, &'a ast::FragmentDefinition>,
        active_frags: &mut HashSet<&'a str>,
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

                    let child_cost = match &field.selection_set {
                        Some(sub) => self.selection_set_cost(
                            schema,
                            child_parent,
                            sub,
                            fragments,
                            active_frags,
                        ),
                        None => 0,
                    };

                    let multiplier = if is_list {
                        extract_limit_arg(field).unwrap_or(self.default_list_multiplier)
                    } else {
                        1
                    };

                    let field_total = self
                        .default_field_cost
                        .saturating_add(child_cost.saturating_mul(multiplier));
                    total = total.saturating_add(field_total);
                }
                ast::Selection::InlineFragment(inline) => {
                    let next_parent = inline
                        .type_condition
                        .as_ref()
                        .map_or(parent_type, |tc| Some(tc.as_str()));
                    let sub = self.selection_set_cost(
                        schema,
                        next_parent,
                        &inline.selection_set,
                        fragments,
                        active_frags,
                    );
                    total = total.saturating_add(sub);
                }
                ast::Selection::FragmentSpread(spread) => {
                    let fname = spread.fragment_name.as_str();
                    if active_frags.insert(fname) {
                        if let Some(&frag) = fragments.get(fname) {
                            let sub = self.selection_set_cost(
                                schema,
                                Some(frag.type_condition.as_str()),
                                &frag.selection_set,
                                fragments,
                                active_frags,
                            );
                            total = total.saturating_add(sub);
                        }
                        active_frags.remove(fname);
                    }
                }
            }
        }
        total
    }
}

fn extract_limit_arg(field: &ast::Field) -> Option<usize> {
    for arg in &field.arguments {
        if matches!(arg.name.as_str(), "first" | "last" | "limit")
            && let ast::ValueKind::Int(s) = &arg.value.kind
            && let Ok(n) = s.parse::<usize>()
        {
            return Some(n);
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

fn index_fragments(document: &ast::Document) -> HashMap<&str, &ast::FragmentDefinition> {
    let mut map = HashMap::new();
    for def in &document.definitions {
        if let ast::Definition::Fragment(frag) = def {
            map.entry(frag.name.as_str()).or_insert(frag);
        }
    }
    map
}
