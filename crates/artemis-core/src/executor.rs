//! GraphQL execution engine (Section 6 of the GraphQL specification):
//! field collection, variable & argument coercion, parallel query & serial
//! mutation execution, async resolvers, null propagation, error paths,
//! introspection, instrumentation, and executor-driven `DataLoader` dispatch.

use std::any::Any;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use artemis_parser as ast;

use crate::coerce::{
    coerce_argument_values, coerce_variable_values, serialize_leaf_value,
    serialize_leaf_value_owned,
};
use crate::dispatch::{BatchDispatcher, DispatchDriver, JoinAll};
use crate::error::{ErrorLocation, GraphQLError, PathSegment};
use crate::instrumentation::{
    ExecutionId, ExecutionInfo, FieldInstrumentationContext, Instrumentation,
};
use crate::introspection::{
    IntroFieldOp, IntroObjKind, IntroSchemaObjs, IntrospectionTarget, format_input_default_value,
    resolve_introspection_field,
};
use crate::map::OrderedMap;
use crate::resolver::{
    BoxFuture, FieldResolver, RequestData, ResolveContext, ResolveFuture, ResolverRegistry,
    default_type_resolver,
};
use crate::types::{FieldDef, ObjectType, Schema, TypeDef, TypeRef, is_introspection_type};
use crate::validation::validate_with_source;
use crate::value::{Value, write_json_string};

/// Shared static `Value::Null` for zero-allocation borrowed default field lookups.
const NULL_VALUE: Value = Value::Null;

/// Request parameters for executing a GraphQL document against a [`Schema`].
pub struct ExecutionRequest {
    /// GraphQL document source text (ignored when calling [`execute_document`] directly).
    pub query: String,
    /// Optional operation name (required when the document contains multiple operations).
    pub operation_name: Option<String>,
    /// Raw variable values (coerced against the operation's variable definitions).
    pub variables: OrderedMap<String, Value>,
    /// Root value passed as `parent` to top-level resolvers (defaults to `Value::Null`).
    pub root_value: Value,
    /// Request-scoped context / dependency injection container.
    pub data: RequestData,
    /// Optional per-request resolver overrides (falls back to `schema.resolvers()`).
    pub resolvers: Option<Arc<ResolverRegistry>>,
    /// Optional batch dispatcher hook (e.g. wrapping `artemis_dataloader::LoaderRegistry`).
    pub dispatcher: Option<Arc<dyn BatchDispatcher>>,
    /// Optional instrumentation hooks (empty = zero-overhead fast path).
    pub instrumentations: Vec<Arc<dyn Instrumentation>>,
    /// Whether to validate the document before execution (default `true`).
    pub validate: bool,
}

impl ExecutionRequest {
    /// Create a new execution request from a GraphQL query string.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            operation_name: None,
            variables: OrderedMap::new(),
            root_value: Value::Null,
            data: RequestData::new(),
            resolvers: None,
            dispatcher: None,
            instrumentations: Vec::new(),
            validate: true,
        }
    }

    /// Select a specific named operation to execute.
    pub fn operation_name(mut self, name: impl Into<String>) -> Self {
        self.operation_name = Some(name.into());
        self
    }

    /// Set the full variables map.
    pub fn variables(mut self, variables: OrderedMap<String, Value>) -> Self {
        self.variables = variables;
        self
    }

    /// Insert a single variable value.
    pub fn variable(mut self, name: impl Into<String>, value: Value) -> Self {
        self.variables.insert(name.into(), value);
        self
    }

    /// Set the root value passed to top-level resolvers.
    pub fn root_value(mut self, root_value: Value) -> Self {
        self.root_value = root_value;
        self
    }

    /// Insert a request-scoped context value.
    pub fn with_data<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.data.insert(value);
        self
    }

    /// Insert an `Arc`-wrapped request-scoped context value.
    pub fn with_data_arc<T: Send + Sync + 'static>(mut self, value: Arc<T>) -> Self {
        self.data.insert_arc(value);
        self
    }

    /// Supply a per-request [`ResolverRegistry`] override.
    pub fn with_resolvers(mut self, resolvers: Arc<ResolverRegistry>) -> Self {
        self.resolvers = Some(resolvers);
        self
    }

    /// Attach a [`BatchDispatcher`] hook for executor-driven batching.
    pub fn with_dispatcher(mut self, dispatcher: Arc<dyn BatchDispatcher>) -> Self {
        self.dispatcher = Some(dispatcher);
        self
    }

    /// Attach an [`Instrumentation`] hook.
    pub fn with_instrumentation(mut self, inst: Arc<dyn Instrumentation>) -> Self {
        self.instrumentations.push(inst);
        self
    }

    /// Enable or disable document validation before execution (default `true`).
    ///
    /// Disabling validation also skips the [`Instrumentation::on_validate_start`]
    /// and [`Instrumentation::on_validate_end`] hooks, so validation-time guards
    /// such as [`MaxDepthInstrumentation`](crate::MaxDepthInstrumentation) and
    /// [`MaxComplexityInstrumentation`](crate::MaxComplexityInstrumentation) do
    /// not run. Only disable it for documents that have already passed
    /// validation *and* those guards (e.g. from a persisted-query cache).
    pub fn validate(mut self, validate: bool) -> Self {
        self.validate = validate;
        self
    }
}

/// GraphQL execution response conforming to Section 7.1 of the GraphQL spec.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionResponse {
    /// Execution data payload:
    /// - `None` if execution never started (parse, validation, operation selection,
    ///   or variable coercion errors)
    /// - `Some(Value::Null)` if a non-null error bubbled to the root
    /// - `Some(Value::Object(_))` on normal execution
    pub data: Option<Value>,
    /// Execution, validation, or parse errors.
    pub errors: Vec<GraphQLError>,
    /// Optional response extensions map.
    pub extensions: OrderedMap<String, Value>,
}

impl ExecutionResponse {
    /// Create an error-only response (where execution did not start).
    pub fn from_errors(errors: Vec<GraphQLError>) -> Self {
        Self {
            data: None,
            errors,
            extensions: OrderedMap::new(),
        }
    }

    /// Return `true` if `errors` is empty.
    #[inline]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Convert this response into its spec-compliant GraphQL JSON [`Value`].
    pub fn to_value(&self) -> Value {
        let mut obj = OrderedMap::with_capacity(3);
        if !self.errors.is_empty() {
            obj.push_unique(
                "errors".to_owned(),
                Value::List(self.errors.iter().map(GraphQLError::to_value).collect()),
            );
        }
        if let Some(data) = &self.data {
            obj.push_unique("data".to_owned(), data.clone());
        }
        if !self.extensions.is_empty() {
            obj.push_unique(
                "extensions".to_owned(),
                Value::Object(self.extensions.clone()),
            );
        }
        Value::Object(obj)
    }

    /// Render this response as compact JSON text without cloning the response tree.
    pub fn to_json_string(&self) -> String {
        let mut est = 2usize;
        if !self.errors.is_empty() {
            est += 12 + self.errors.len() * 64;
        }
        if let Some(data) = &self.data {
            est += 9 + data.estimate_json_size();
        }
        if !self.extensions.is_empty() {
            est += 16;
            for (k, v) in &self.extensions {
                est += k.len() + 4 + v.estimate_json_size();
            }
        }
        let mut out = String::with_capacity(est);
        self.write_json(&mut out);
        out
    }

    /// Append this response as compact JSON directly into `out`.
    pub(crate) fn write_json(&self, out: &mut String) {
        out.push('{');
        let mut first = true;
        if !self.errors.is_empty() {
            first = false;
            out.push_str("\"errors\":[");
            for (i, err) in self.errors.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                err.write_json(out);
            }
            out.push(']');
        }
        if let Some(data) = &self.data {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("\"data\":");
            data.write_json(out);
        }
        if !self.extensions.is_empty() {
            if !first {
                out.push(',');
            }
            out.push_str("\"extensions\":{");
            for (i, (k, v)) in self.extensions.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(k, out);
                out.push(':');
                v.write_json(out);
            }
            out.push('}');
        }
        out.push('}');
    }
}

/// Zero-allocation instrumentation state container for the common 0–1
/// instrumentation cases.
enum InstStates {
    None,
    One(Option<Box<dyn Any + Send>>),
    Many(Vec<Option<Box<dyn Any + Send>>>),
}

impl InstStates {
    #[inline]
    fn start(
        instrumentations: &[Arc<dyn Instrumentation>],
        ctx: &FieldInstrumentationContext<'_>,
    ) -> Self {
        match instrumentations {
            [] => Self::None,
            [inst] => Self::One(inst.on_field_start(ctx)),
            many => {
                let mut states = Vec::with_capacity(many.len());
                for inst in many {
                    states.push(inst.on_field_start(ctx));
                }
                Self::Many(states)
            }
        }
    }

    #[inline]
    fn end(
        self,
        instrumentations: &[Arc<dyn Instrumentation>],
        ctx: &FieldInstrumentationContext<'_>,
        result: Result<&Value, &GraphQLError>,
    ) {
        match self {
            Self::None => {}
            Self::One(state) => {
                if let Some(inst) = instrumentations.first() {
                    inst.on_field_end(ctx, state, result);
                }
            }
            Self::Many(states) => {
                for (inst, state) in instrumentations.iter().zip(states) {
                    inst.on_field_end(ctx, state, result);
                }
            }
        }
    }
}

/// Internal sentinel indicating a non-null error bubbled up from a child.
struct NullBubble;

/// Explicit outcome of executing a single response field.
enum FieldOutcome {
    /// Field resolved and completed to a response value.
    Value(Value),
    /// Unknown field selected on an unvalidated query; omit from response map.
    Omit,
    /// Non-null field failed or received null; bubble null up to parent.
    NullBubble,
}

/// Result of an execution step that completes synchronously whenever possible
/// and only boxes an async future when a resolver or child actually suspends.
enum StepResult<'a, T> {
    Ready(T),
    Pending(BoxFuture<'a, T>),
}

/// Borrowed or owned runtime value passed into `CompleteValue`, avoiding
/// intermediate cloning of subtrees and leaf strings on default property reads.
enum ValueInput<'v> {
    Borrowed(&'v Value),
    Owned(Value),
}

impl ValueInput<'_> {
    #[inline]
    const fn is_null(&self) -> bool {
        match self {
            Self::Borrowed(v) => v.is_null(),
            Self::Owned(v) => v.is_null(),
        }
    }

    #[inline]
    const fn as_ref(&self) -> &Value {
        match self {
            Self::Borrowed(v) => v,
            Self::Owned(v) => v,
        }
    }
}

/// Compact representation of merged AST field nodes (avoids allocating a `Vec`
/// in the 99.9% case where a response name appears once).
enum FieldNodes<'a> {
    One(&'a ast::Field),
    Many(Vec<&'a ast::Field>),
}

impl<'a> FieldNodes<'a> {
    #[inline]
    fn first(&self) -> &'a ast::Field {
        match self {
            Self::One(f) => f,
            Self::Many(v) => v[0],
        }
    }

    #[inline]
    fn as_slice(&self) -> &[&'a ast::Field] {
        match self {
            Self::One(f) => std::slice::from_ref(f),
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    fn push(&mut self, field: &'a ast::Field) {
        match self {
            Self::One(first) => {
                *self = Self::Many(vec![*first, field]);
            }
            Self::Many(v) => v.push(field),
        }
    }

    #[inline]
    fn clone_ref(&self) -> Self {
        match self {
            Self::One(f) => Self::One(f),
            Self::Many(v) => Self::Many(v.clone()),
        }
    }
}

/// Stack-allocated lazy response path chain (zero heap allocations on the
/// synchronous fast path until materialized for an error, custom resolver,
/// instrumentation callback, or async continuation).
#[derive(Clone, Copy)]
enum PathNode<'a> {
    Root,
    Prefix(&'a [PathSegment]),
    Field(&'a PathNode<'a>, &'a str),
    Index(&'a PathNode<'a>, usize),
}

impl PathNode<'_> {
    fn to_vec(self) -> Vec<PathSegment> {
        let mut extra = 0usize;
        let mut cur = self;
        let prefix: &[PathSegment] = loop {
            match cur {
                Self::Root => break &[],
                Self::Prefix(slice) => break slice,
                Self::Field(parent, _) | Self::Index(parent, _) => {
                    extra += 1;
                    cur = *parent;
                }
            }
        };
        let mut out = Vec::with_capacity(prefix.len() + extra);
        out.extend_from_slice(prefix);
        let start = out.len();
        cur = self;
        loop {
            match cur {
                Self::Root | Self::Prefix(_) => break,
                Self::Field(parent, name) => {
                    out.push(PathSegment::Field((*name).to_owned()));
                    cur = *parent;
                }
                Self::Index(parent, idx) => {
                    out.push(PathSegment::Index(idx));
                    cur = *parent;
                }
            }
        }
        out[start..].reverse();
        out
    }
}

/// Execution path handle: zero-allocation [`PathNode`] when no instrumentation
/// is active, or a single reusable `Vec<PathSegment>` buffer when instrumentation
/// inspects every field path.
enum ExecPath<'p, 'b> {
    Lazy(PathNode<'p>),
    Active(&'b mut Vec<PathSegment>),
}

impl ExecPath<'_, '_> {
    #[inline]
    fn to_vec(&self) -> Vec<PathSegment> {
        match self {
            Self::Lazy(node) => node.to_vec(),
            Self::Active(buf) => (*buf).clone(),
        }
    }

    #[inline]
    fn as_cow(&self) -> Cow<'_, [PathSegment]> {
        match self {
            Self::Lazy(node) => Cow::Owned(node.to_vec()),
            Self::Active(buf) => Cow::Borrowed(buf.as_slice()),
        }
    }

    #[inline]
    fn with_field<R>(
        &mut self,
        response_name: &str,
        f: impl FnOnce(&mut ExecPath<'_, '_>) -> R,
    ) -> R {
        match self {
            Self::Lazy(node) => {
                let mut child = ExecPath::Lazy(PathNode::Field(node, response_name));
                f(&mut child)
            }
            Self::Active(buf) => {
                buf.push(PathSegment::Field(response_name.to_owned()));
                let res = {
                    let mut child = ExecPath::Active(buf);
                    f(&mut child)
                };
                buf.pop();
                res
            }
        }
    }

    #[inline]
    fn with_index<R>(&mut self, idx: usize, f: impl FnOnce(&mut ExecPath<'_, '_>) -> R) -> R {
        match self {
            Self::Lazy(node) => {
                let mut child = ExecPath::Lazy(PathNode::Index(node, idx));
                f(&mut child)
            }
            Self::Active(buf) => {
                buf.push(PathSegment::Index(idx));
                let res = {
                    let mut child = ExecPath::Active(buf);
                    f(&mut child)
                };
                buf.pop();
                res
            }
        }
    }
}

/// Pre-resolved collected field metadata for a concrete [`ObjectType`].
///
/// Built once per selection set and reused across every element of a list of
/// objects, amortizing field collection, schema field lookup, resolver lookup,
/// and return-type lookup.
struct CollectedField<'a> {
    response_name: &'a str,
    field_name: &'a str,
    nodes: FieldNodes<'a>,
    field_def: Option<&'a FieldDef>,
    resolver: Option<&'a Arc<dyn FieldResolver>>,
    /// Pre-resolved `TypeDef` when `field_def.ty.nullable_type()` is `TypeRef::Named`.
    named_return_type: Option<&'a TypeDef>,
    is_introspection: bool,
    /// Pre-compiled child fields when `named_return_type` is `TypeDef::Object`
    /// inside a list selection set (eliminates per-element child collection).
    child_collected: Option<Box<[CollectedField<'a>]>>,
    /// Whether `child_collected` satisfies [`can_consume_owned_parent`].
    child_can_consume: bool,
}

/// Per-type field resolver map reference.
type TypeFieldResolvers<'a> = &'a OrderedMap<String, Arc<dyn FieldResolver>>;

/// Pair of `(request_override, schema_default)` resolver maps for a single GraphQL type.
#[derive(Clone, Copy)]
struct TypeResolvers<'a> {
    request: Option<TypeFieldResolvers<'a>>,
    schema: Option<TypeFieldResolvers<'a>>,
}

impl<'a> TypeResolvers<'a> {
    #[inline]
    fn get(self, field_name: &str) -> Option<&'a Arc<dyn FieldResolver>> {
        self.request
            .and_then(|m| m.get(field_name))
            .or_else(|| self.schema.and_then(|m| m.get(field_name)))
    }
}

/// Shared immutable execution state for a single operation execution.
struct ExecCtx<'a> {
    schema: &'a Schema,
    source: Option<&'a str>,
    operation: &'a ast::OperationDefinition,
    fragments: HashMap<String, &'a ast::FragmentDefinition>,
    variables: OrderedMap<String, Value>,
    data: &'a RequestData,
    request_resolvers: Option<&'a ResolverRegistry>,
    instrumentations: &'a [Arc<dyn Instrumentation>],
    execution_id: ExecutionId,
    errors: Mutex<Vec<GraphQLError>>,
}

/// Execute-level hook lifecycle of one execution, as a typestate: constructing
/// it runs `on_execute_start`; [`ExecuteHooks::finish`] consumes it and runs
/// `on_execute_end`; dropping it unfinished (the execution future was dropped or
/// a resolver panicked) runs `on_execute_cancelled`. Exactly one of the two
/// closing hooks follows every start.
struct ExecuteHooks<'i, 'a> {
    info: &'i ExecutionInfo<'a>,
    instrumentations: &'i [Arc<dyn Instrumentation>],
}

impl<'i, 'a> ExecuteHooks<'i, 'a> {
    fn start(
        info: &'i ExecutionInfo<'a>,
        instrumentations: &'i [Arc<dyn Instrumentation>],
    ) -> Self {
        for inst in instrumentations {
            inst.on_execute_start(info);
        }
        Self {
            info,
            instrumentations,
        }
    }

    fn finish(self, response: &mut ExecutionResponse) {
        for inst in self.instrumentations {
            inst.on_execute_end(self.info, response);
        }
        // Finished: the cancellation hook must not run. `Self` owns only
        // borrows, so forgetting it leaks nothing.
        std::mem::forget(self);
    }
}

impl Drop for ExecuteHooks<'_, '_> {
    fn drop(&mut self) {
        for inst in self.instrumentations {
            inst.on_execute_cancelled(self.info);
        }
    }
}

impl<'a> ExecCtx<'a> {
    fn push_error(&self, err: GraphQLError) {
        self.errors
            .lock()
            .expect("execution error mutex poisoned")
            .push(err);
    }

    fn location(&self, span: ast::Span) -> Option<ErrorLocation> {
        self.source.map(|s| ErrorLocation::from_span(s, span))
    }

    #[inline]
    fn get_type_resolvers(&self, type_name: &str) -> TypeResolvers<'a> {
        TypeResolvers {
            request: self
                .request_resolvers
                .and_then(|r| r.get_type_fields(type_name)),
            schema: self.schema.resolvers().get_type_fields(type_name),
        }
    }

    fn resolve_abstract_type(&self, abstract_type: &str, value: &Value) -> Option<String> {
        if let Some(req_reg) = self.request_resolvers
            && let Some(tr) = req_reg.get_type_resolver(abstract_type)
            && let Some(name) = tr.resolve_type(value, abstract_type, self.data)
        {
            return Some(name);
        }
        if let Some(tr) = self.schema.resolvers().get_type_resolver(abstract_type)
            && let Some(name) = tr.resolve_type(value, abstract_type, self.data)
        {
            return Some(name);
        }
        default_type_resolver(value).map(str::to_owned)
    }
}

/// Parse, validate, and execute a GraphQL [`ExecutionRequest`] against a [`Schema`].
pub async fn execute(schema: &Schema, request: ExecutionRequest) -> ExecutionResponse {
    let has_inst = !request.instrumentations.is_empty();
    if has_inst {
        for inst in &request.instrumentations {
            inst.on_parse_start(&request.query);
        }
    }

    let doc = match ast::parse(&request.query).into_result() {
        Ok(doc) => {
            if has_inst {
                for inst in &request.instrumentations {
                    inst.on_parse_end(&[]);
                }
            }
            doc
        }
        Err(parse_errs) => {
            let errors: Vec<GraphQLError> = parse_errs
                .iter()
                .map(GraphQLError::from_parse_error)
                .collect();
            if has_inst {
                for inst in &request.instrumentations {
                    inst.on_parse_end(&errors);
                }
            }
            return ExecutionResponse::from_errors(errors);
        }
    };

    execute_document_with_source(schema, &doc, Some(&request.query), &request).await
}

/// Execute an already-parsed [`ast::Document`] against a [`Schema`].
///
/// Useful when the caller caches parsed ASTs (or in benchmarks measuring
/// validation and execution separately from parsing).
pub async fn execute_document(
    schema: &Schema,
    document: &ast::Document,
    request: &ExecutionRequest,
) -> ExecutionResponse {
    execute_document_with_source(schema, document, None, request).await
}

#[allow(clippy::too_many_lines)]
async fn execute_document_with_source(
    schema: &Schema,
    document: &ast::Document,
    source: Option<&str>,
    request: &ExecutionRequest,
) -> ExecutionResponse {
    let has_inst = !request.instrumentations.is_empty();

    // 1. Validate document (if enabled).
    if request.validate {
        if has_inst {
            for inst in &request.instrumentations {
                inst.on_validate_start(schema, document);
            }
        }
        let mut val_errors = validate_with_source(schema, document, source);
        if has_inst {
            for inst in &request.instrumentations {
                inst.on_validate_end(schema, document, &mut val_errors);
            }
        }
        if !val_errors.is_empty() {
            return ExecutionResponse::from_errors(val_errors);
        }
    }

    // 2. Select operation & index fragments (fast path for single-operation documents).
    let mut fragments: HashMap<String, &ast::FragmentDefinition> = HashMap::new();
    let mut single_op: Option<&ast::OperationDefinition> = None;
    let mut multi_ops: Option<Vec<&ast::OperationDefinition>> = None;
    for def in &document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                if let Some(ops) = &mut multi_ops {
                    ops.push(op);
                } else if let Some(first) = single_op {
                    multi_ops = Some(vec![first, op]);
                } else {
                    single_op = Some(op);
                }
            }
            ast::Definition::Fragment(frag) => {
                fragments.insert(frag.name.as_str().to_owned(), frag);
            }
            _ => {}
        }
    }

    let op_res = if let Some(ops) = &multi_ops {
        select_operation(ops, request.operation_name.as_deref())
    } else if let Some(op) = single_op {
        select_operation(&[op], request.operation_name.as_deref())
    } else {
        select_operation(&[], request.operation_name.as_deref())
    };
    let operation = match op_res {
        Ok(op) => op,
        Err(err) => return ExecutionResponse::from_errors(vec![*err]),
    };

    let Some(root_type) = schema.root_type(operation.operation_type) else {
        return ExecutionResponse::from_errors(vec![GraphQLError::new(format!(
            "Schema is not configured for {} operations.",
            operation.operation_type.as_str()
        ))]);
    };

    // 3. Coerce operation variables.
    let variables = if operation.variable_definitions.is_empty() {
        OrderedMap::new()
    } else {
        match coerce_variable_values(schema, operation, &request.variables, source) {
            Ok(vars) => vars,
            Err(errs) => return ExecutionResponse::from_errors(errs),
        }
    };

    let execution_id = ExecutionId::next();
    let exec_info = ExecutionInfo {
        execution_id,
        schema,
        document,
        operation_name: request.operation_name.as_deref(),
        operation_type: operation.operation_type,
    };

    let hooks = has_inst.then(|| ExecuteHooks::start(&exec_info, &request.instrumentations));

    let ctx = ExecCtx {
        schema,
        source,
        operation,
        fragments,
        variables,
        data: &request.data,
        request_resolvers: request.resolvers.as_deref(),
        instrumentations: &request.instrumentations,
        execution_id,
        errors: Mutex::new(Vec::new()),
    };

    // 4. Execute root selection set (serial for mutations, concurrent for queries).
    let serial = operation.operation_type == ast::OperationType::Mutation;
    let data_result = {
        let step = if has_inst {
            let mut path_buf = Vec::with_capacity(8);
            let mut path = ExecPath::Active(&mut path_buf);
            execute_selection_set_step(
                &ctx,
                root_type,
                ValueInput::Borrowed(&request.root_value),
                &[&operation.selection_set],
                &mut path,
                serial,
            )
        } else {
            let mut path = ExecPath::Lazy(PathNode::Root);
            execute_selection_set_step(
                &ctx,
                root_type,
                ValueInput::Borrowed(&request.root_value),
                &[&operation.selection_set],
                &mut path,
                serial,
            )
        };

        match step {
            StepResult::Ready(res) => res,
            StepResult::Pending(exec_fut) => {
                if let Some(dispatcher) = &request.dispatcher {
                    DispatchDriver::new(exec_fut, Arc::clone(dispatcher)).await
                } else {
                    exec_fut.await
                }
            }
        }
    };

    let data = match data_result {
        Ok(val) => Some(val),
        Err(NullBubble) => Some(Value::Null),
    };

    let errors = ctx
        .errors
        .into_inner()
        .expect("execution error mutex poisoned");

    let mut response = ExecutionResponse {
        data,
        errors,
        extensions: OrderedMap::new(),
    };

    if let Some(hooks) = hooks {
        hooks.finish(&mut response);
    }

    response
}

fn select_operation<'a>(
    operations: &[&'a ast::OperationDefinition],
    operation_name: Option<&str>,
) -> Result<&'a ast::OperationDefinition, Box<GraphQLError>> {
    match operation_name {
        None => match operations.len() {
            0 => Err(Box::new(GraphQLError::new("Must provide an operation."))),
            1 => Ok(operations[0]),
            _ => Err(Box::new(GraphQLError::new(
                "Must provide operation name if query contains multiple operations.",
            ))),
        },
        Some(name) => operations
            .iter()
            .copied()
            .find(|op| op.name.as_ref().is_some_and(|n| n.as_str() == name))
            .ok_or_else(|| {
                Box::new(GraphQLError::new(format!(
                    "Unknown operation named \"{name}\"."
                )))
            }),
    }
}

/// Evaluate `@skip` and `@include` directives on a selection node (Section 6.3.2).
#[inline]
fn should_include_directives(
    schema: &Schema,
    variables: &OrderedMap<String, Value>,
    source: Option<&str>,
    directives: &[ast::Directive],
) -> bool {
    if directives.is_empty() {
        return true;
    }
    should_include_directives_slow(schema, variables, source, directives)
}

fn should_include_directives_slow(
    schema: &Schema,
    variables: &OrderedMap<String, Value>,
    source: Option<&str>,
    directives: &[ast::Directive],
) -> bool {
    for dir in directives {
        let name = dir.name.as_str();
        if name == "skip" {
            if let Some(b) = fast_bool_if_arg(&dir.arguments, variables) {
                if b {
                    return false;
                }
                continue;
            }
            if let Some(skip_def) = schema.get_directive("skip")
                && let Ok(args) = coerce_argument_values(
                    schema,
                    &skip_def.arguments,
                    &dir.arguments,
                    variables,
                    source,
                )
                && args.get("if").and_then(Value::as_bool) == Some(true)
            {
                return false;
            }
        } else if name == "include" {
            if let Some(b) = fast_bool_if_arg(&dir.arguments, variables) {
                if !b {
                    return false;
                }
                continue;
            }
            if let Some(inc_def) = schema.get_directive("include")
                && let Ok(args) = coerce_argument_values(
                    schema,
                    &inc_def.arguments,
                    &dir.arguments,
                    variables,
                    source,
                )
                && args.get("if").and_then(Value::as_bool) == Some(false)
            {
                return false;
            }
        }
    }
    true
}

#[inline]
fn fast_bool_if_arg(args: &[ast::Argument], variables: &OrderedMap<String, Value>) -> Option<bool> {
    if args.len() != 1 || args[0].name.as_str() != "if" {
        return None;
    }
    match &args[0].value.kind {
        ast::ValueKind::Boolean(b) => Some(*b),
        ast::ValueKind::Variable(v) => variables.get(v.as_str()).and_then(Value::as_bool),
        _ => None,
    }
}

/// Determine whether a fragment type condition applies to a concrete `object_type`.
#[inline]
fn does_fragment_type_apply(
    schema: &Schema,
    object_type: &ObjectType,
    fragment_type: &str,
) -> bool {
    if object_type.name == fragment_type {
        return true;
    }
    schema.is_possible_type(fragment_type, &object_type.name)
}

/// GraphQL spec Section 6.3.2 `CollectFields`: collects and groups fields across
/// one or more merged selection sets for a concrete `object_type`.
pub fn collect_fields<'a, S: std::hash::BuildHasher>(
    schema: &Schema,
    fragments: &HashMap<String, &'a ast::FragmentDefinition, S>,
    variables: &OrderedMap<String, Value>,
    object_type: &ObjectType,
    selection_sets: &[&'a ast::SelectionSet],
) -> OrderedMap<&'a str, Vec<&'a ast::Field>> {
    let est = selection_sets.first().map_or(0, |ss| ss.selections.len());
    let mut grouped: OrderedMap<&'a str, Vec<&'a ast::Field>> = OrderedMap::with_capacity(est);
    let mut visited_frags: HashSet<&'a str> = HashSet::new();
    for ss in selection_sets {
        collect_fields_inner(
            schema,
            fragments,
            variables,
            None,
            object_type,
            ss,
            &mut visited_frags,
            &mut grouped,
        );
    }
    grouped
}

#[allow(clippy::too_many_arguments)]
fn collect_fields_inner<'a, S: std::hash::BuildHasher>(
    schema: &Schema,
    fragments: &HashMap<String, &'a ast::FragmentDefinition, S>,
    variables: &OrderedMap<String, Value>,
    source: Option<&str>,
    object_type: &ObjectType,
    selection_set: &'a ast::SelectionSet,
    visited_frags: &mut HashSet<&'a str>,
    grouped: &mut OrderedMap<&'a str, Vec<&'a ast::Field>>,
) {
    for sel in &selection_set.selections {
        match sel {
            ast::Selection::Field(field) => {
                if !should_include_directives(schema, variables, source, &field.directives) {
                    continue;
                }
                let response_name = field
                    .alias
                    .as_ref()
                    .map_or_else(|| field.name.as_str(), ast::Name::as_str);
                if let Some(list) = grouped.get_mut(response_name) {
                    list.push(field);
                } else {
                    grouped.push_unique(response_name, vec![field]);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                if !should_include_directives(schema, variables, source, &inline.directives) {
                    continue;
                }
                if let Some(tc) = &inline.type_condition
                    && !does_fragment_type_apply(schema, object_type, tc.as_str())
                {
                    continue;
                }
                collect_fields_inner(
                    schema,
                    fragments,
                    variables,
                    source,
                    object_type,
                    &inline.selection_set,
                    visited_frags,
                    grouped,
                );
            }
            ast::Selection::FragmentSpread(spread) => {
                if !should_include_directives(schema, variables, source, &spread.directives) {
                    continue;
                }
                let fname = spread.fragment_name.as_str();
                if !visited_frags.insert(fname) {
                    continue;
                }
                if let Some(&frag) = fragments.get(fname)
                    && does_fragment_type_apply(schema, object_type, frag.type_condition.as_str())
                {
                    collect_fields_inner(
                        schema,
                        fragments,
                        variables,
                        source,
                        object_type,
                        &frag.selection_set,
                        visited_frags,
                        grouped,
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Compiled field collection (zero per-field Vec, pre-resolved schema/resolvers)
// ---------------------------------------------------------------------------

#[inline]
fn build_collected_field<'a>(
    ctx: &'a ExecCtx<'a>,
    object_type: &'a ObjectType,
    type_resolvers: TypeResolvers<'a>,
    is_intro_obj: bool,
    is_query_root: bool,
    response_name: &'a str,
    field: &'a ast::Field,
) -> CollectedField<'a> {
    let field_name = field.name.as_str();
    let field_def = ctx.schema.get_object_field_def(object_type, field_name);
    let is_introspection = is_intro_obj
        || field_name == "__typename"
        || (is_query_root && (field_name == "__schema" || field_name == "__type"));
    let resolver = if is_introspection {
        None
    } else {
        type_resolvers.get(field_name)
    };
    let named_return_type = field_def.and_then(|fd| match fd.ty.nullable_type() {
        TypeRef::Named(tname) => ctx.schema.get_type(tname),
        _ => None,
    });
    CollectedField {
        response_name,
        field_name,
        nodes: FieldNodes::One(field),
        field_def,
        resolver,
        named_return_type,
        is_introspection,
        child_collected: None,
        child_can_consume: false,
    }
}

/// Return `true` when every field in `collected` is a known, argument-free,
/// non-introspection default-resolved field with pairwise distinct schema
/// `field_name`s, so an owned `Value::Object` parent can be consumed in place
/// or drained without cloning keys or values.
fn can_consume_owned_parent(collected: &[CollectedField<'_>]) -> bool {
    for (i, cf) in collected.iter().enumerate() {
        if cf.resolver.is_some()
            || cf.is_introspection
            || cf.field_def.is_none_or(|fd| !fd.arguments.is_empty())
        {
            return false;
        }
        for prev in &collected[..i] {
            if prev.field_name == cf.field_name {
                return false;
            }
        }
    }
    true
}

/// Pre-compile nested concrete-object selection sets inside a list element's
/// collected fields (bounded by `max_depth` to guarantee termination even on
/// unvalidated cyclic fragments).
fn precompile_object_children<'a>(
    ctx: &'a ExecCtx<'a>,
    collected: &mut [CollectedField<'a>],
    max_depth: usize,
) {
    if max_depth == 0 {
        return;
    }
    for cf in collected.iter_mut() {
        if let Some(TypeDef::Object(child_obj)) = cf.named_return_type
            && !cf.is_introspection
        {
            let mut children = with_sub_selection_sets(cf.nodes.as_slice(), |sub_sets| {
                collect_compiled_fields(ctx, child_obj, sub_sets)
            });
            precompile_object_children(ctx, &mut children, max_depth - 1);
            cf.child_can_consume = can_consume_owned_parent(&children);
            cf.child_collected = Some(children.into_boxed_slice());
        }
    }
}

/// Zero-allocation visited fragment tracker for the common 0–1 fragment spread case.
enum VisitedFrags<'a> {
    Empty,
    One(&'a str),
    Many(HashSet<&'a str>),
}

impl<'a> VisitedFrags<'a> {
    #[inline]
    fn insert(&mut self, name: &'a str) -> bool {
        match self {
            Self::Empty => {
                *self = Self::One(name);
                true
            }
            Self::One(first) => {
                if *first == name {
                    false
                } else {
                    let mut set = HashSet::with_capacity(4);
                    set.insert(*first);
                    set.insert(name);
                    *self = Self::Many(set);
                    true
                }
            }
            Self::Many(set) => set.insert(name),
        }
    }
}

fn collect_compiled_fields<'a>(
    ctx: &'a ExecCtx<'a>,
    object_type: &'a ObjectType,
    selection_sets: &[&'a ast::SelectionSet],
) -> Vec<CollectedField<'a>> {
    let est = selection_sets.first().map_or(0, |ss| ss.selections.len());
    let mut out: Vec<CollectedField<'a>> = Vec::with_capacity(est);
    let mut index: Option<HashMap<&'a str, usize>> = None;
    let mut visited_frags = VisitedFrags::Empty;

    let type_resolvers = ctx.get_type_resolvers(&object_type.name);
    let is_intro_obj = is_introspection_type(&object_type.name);
    let is_query_root = object_type.name == ctx.schema.query_type_name();

    for ss in selection_sets {
        collect_compiled_fields_inner(
            ctx,
            object_type,
            type_resolvers,
            is_intro_obj,
            is_query_root,
            ss,
            &mut visited_frags,
            &mut out,
            &mut index,
        );
    }
    out
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn collect_compiled_fields_inner<'a>(
    ctx: &'a ExecCtx<'a>,
    object_type: &'a ObjectType,
    type_resolvers: TypeResolvers<'a>,
    is_intro_obj: bool,
    is_query_root: bool,
    selection_set: &'a ast::SelectionSet,
    visited_frags: &mut VisitedFrags<'a>,
    out: &mut Vec<CollectedField<'a>>,
    index: &mut Option<HashMap<&'a str, usize>>,
) {
    const LINEAR_LIMIT: usize = 12;

    for sel in &selection_set.selections {
        match sel {
            ast::Selection::Field(field) => {
                if !should_include_directives(
                    ctx.schema,
                    &ctx.variables,
                    ctx.source,
                    &field.directives,
                ) {
                    continue;
                }
                let response_name = field
                    .alias
                    .as_ref()
                    .map_or_else(|| field.name.as_str(), ast::Name::as_str);

                let existing_idx = if let Some(map) = index.as_ref() {
                    map.get(response_name).copied()
                } else {
                    out.iter().position(|c| c.response_name == response_name)
                };

                if let Some(idx) = existing_idx {
                    out[idx].nodes.push(field);
                } else {
                    let pos = out.len();
                    out.push(build_collected_field(
                        ctx,
                        object_type,
                        type_resolvers,
                        is_intro_obj,
                        is_query_root,
                        response_name,
                        field,
                    ));
                    if let Some(map) = index.as_mut() {
                        map.insert(response_name, pos);
                    } else if out.len() > LINEAR_LIMIT {
                        let mut map = HashMap::with_capacity(out.len() * 2);
                        for (i, c) in out.iter().enumerate() {
                            map.insert(c.response_name, i);
                        }
                        *index = Some(map);
                    }
                }
            }
            ast::Selection::InlineFragment(inline) => {
                if !should_include_directives(
                    ctx.schema,
                    &ctx.variables,
                    ctx.source,
                    &inline.directives,
                ) {
                    continue;
                }
                if let Some(tc) = &inline.type_condition
                    && !does_fragment_type_apply(ctx.schema, object_type, tc.as_str())
                {
                    continue;
                }
                collect_compiled_fields_inner(
                    ctx,
                    object_type,
                    type_resolvers,
                    is_intro_obj,
                    is_query_root,
                    &inline.selection_set,
                    visited_frags,
                    out,
                    index,
                );
            }
            ast::Selection::FragmentSpread(spread) => {
                if !should_include_directives(
                    ctx.schema,
                    &ctx.variables,
                    ctx.source,
                    &spread.directives,
                ) {
                    continue;
                }
                let fname = spread.fragment_name.as_str();
                if !visited_frags.insert(fname) {
                    continue;
                }
                if let Some(&frag) = ctx.fragments.get(fname)
                    && does_fragment_type_apply(
                        ctx.schema,
                        object_type,
                        frag.type_condition.as_str(),
                    )
                {
                    collect_compiled_fields_inner(
                        ctx,
                        object_type,
                        type_resolvers,
                        is_intro_obj,
                        is_query_root,
                        &frag.selection_set,
                        visited_frags,
                        out,
                        index,
                    );
                }
            }
        }
    }
}

/// Extract sub-selection sets from a [`FieldNodes`] slice, avoiding `Vec`
/// allocation in the common single-field case.
#[inline]
fn with_sub_selection_sets<'a, R>(
    field_nodes: &[&'a ast::Field],
    f: impl FnOnce(&[&'a ast::SelectionSet]) -> R,
) -> R {
    if field_nodes.len() == 1 {
        if let Some(sub) = field_nodes[0].selection_set.as_ref() {
            f(std::slice::from_ref(&sub))
        } else {
            f(&[])
        }
    } else {
        let sub_sets: Vec<&'a ast::SelectionSet> = field_nodes
            .iter()
            .filter_map(|node| node.selection_set.as_ref())
            .collect();
        f(&sub_sets)
    }
}

// ---------------------------------------------------------------------------
// Selection set & field execution (sync fast-path + async fallback)
// ---------------------------------------------------------------------------

fn execute_selection_set_step<'a>(
    ctx: &'a ExecCtx<'a>,
    object_type: &'a ObjectType,
    parent_value: ValueInput<'_>,
    selection_sets: &[&'a ast::SelectionSet],
    path: &mut ExecPath<'_, '_>,
    serial: bool,
) -> StepResult<'a, Result<Value, NullBubble>> {
    // Fast path for a single-field selection set with no directives (e.g. `detail { label }`):
    // avoids allocating `Vec<CollectedField>` entirely.
    if selection_sets.len() == 1
        && selection_sets[0].selections.len() == 1
        && let ast::Selection::Field(field) = &selection_sets[0].selections[0]
        && field.directives.is_empty()
    {
        let type_resolvers = ctx.get_type_resolvers(&object_type.name);
        let is_intro_obj = is_introspection_type(&object_type.name);
        let is_query_root = object_type.name == ctx.schema.query_type_name();
        let response_name = field
            .alias
            .as_ref()
            .map_or_else(|| field.name.as_str(), ast::Name::as_str);
        let cf = build_collected_field(
            ctx,
            object_type,
            type_resolvers,
            is_intro_obj,
            is_query_root,
            response_name,
            field,
        );
        let can_consume = cf.resolver.is_none()
            && !cf.is_introspection
            && cf.field_def.is_some_and(|fd| fd.arguments.is_empty());
        return execute_compiled_fields_step(
            ctx,
            object_type,
            parent_value,
            std::slice::from_ref(&cf),
            can_consume,
            path,
            serial,
        );
    }

    let collected = collect_compiled_fields(ctx, object_type, selection_sets);
    let can_consume = can_consume_owned_parent(&collected);
    execute_compiled_fields_step(
        ctx,
        object_type,
        parent_value,
        &collected,
        can_consume,
        path,
        serial,
    )
}

#[allow(clippy::too_many_lines)]
fn execute_compiled_fields_step<'a>(
    ctx: &'a ExecCtx<'a>,
    object_type: &'a ObjectType,
    parent_value: ValueInput<'_>,
    collected: &[CollectedField<'a>],
    can_consume: bool,
    path: &mut ExecPath<'_, '_>,
    serial: bool,
) -> StepResult<'a, Result<Value, NullBubble>> {
    if !serial
        && can_consume
        && let ValueInput::Owned(Value::Object(parent_map)) = parent_value
    {
        return execute_compiled_fields_owned(ctx, object_type, parent_map, collected, path);
    }

    let parent_value = parent_value.as_ref();
    if serial || collected.len() <= 1 {
        let mut result_map = OrderedMap::with_capacity(collected.len());
        for (idx, cf) in collected.iter().enumerate() {
            let step = path.with_field(cf.response_name, |field_path| {
                execute_field_step(ctx, object_type, parent_value, cf, field_path)
            });
            match step {
                StepResult::Ready(FieldOutcome::Value(val)) => {
                    result_map.push_unique(cf.response_name.to_owned(), val);
                }
                StepResult::Ready(FieldOutcome::Omit) => {}
                StepResult::Ready(FieldOutcome::NullBubble) => {
                    return StepResult::Ready(Err(NullBubble));
                }
                StepResult::Pending(fut) => {
                    let response_name = cf.response_name;
                    let has_remaining = idx + 1 < collected.len();
                    if !has_remaining {
                        return StepResult::Pending(Box::pin(async move {
                            match fut.await {
                                FieldOutcome::Value(val) => {
                                    result_map.push_unique(response_name.to_owned(), val);
                                    Ok(Value::Object(result_map))
                                }
                                FieldOutcome::Omit => Ok(Value::Object(result_map)),
                                FieldOutcome::NullBubble => Err(NullBubble),
                            }
                        }));
                    }

                    // Serial mutation with remaining fields after a pending field:
                    // capture the remaining collected fields and continue serially.
                    let remaining: Vec<OwnedCollectedField<'a>> = collected[(idx + 1)..]
                        .iter()
                        .map(OwnedCollectedField::from_ref)
                        .collect();
                    let owned_parent = parent_value.clone();
                    let owned_path = path.to_vec();
                    return StepResult::Pending(Box::pin(async move {
                        match fut.await {
                            FieldOutcome::Value(val) => {
                                result_map.push_unique(response_name.to_owned(), val);
                            }
                            FieldOutcome::Omit => {}
                            FieldOutcome::NullBubble => return Err(NullBubble),
                        }
                        for rem in remaining {
                            let rem_cf = rem.as_collected();
                            let mut p = ExecPath::Lazy(PathNode::Prefix(&owned_path));
                            let next_step = p.with_field(rem_cf.response_name, |fp| {
                                execute_field_step(ctx, object_type, &owned_parent, &rem_cf, fp)
                            });
                            let outcome = match next_step {
                                StepResult::Ready(o) => o,
                                StepResult::Pending(f) => f.await,
                            };
                            match outcome {
                                FieldOutcome::Value(val) => {
                                    result_map.push_unique(rem_cf.response_name.to_owned(), val);
                                }
                                FieldOutcome::Omit => {}
                                FieldOutcome::NullBubble => return Err(NullBubble),
                            }
                        }
                        Ok(Value::Object(result_map))
                    }));
                }
            }
        }
        return StepResult::Ready(Ok(Value::Object(result_map)));
    }

    // Parallel execution (queries & nested object selection sets):
    // execute all synchronous fields inline without boxing, and only box/join
    // fields that genuinely suspend.
    let mut result_map = OrderedMap::with_capacity(collected.len());
    let mut bubbled = false;
    let mut pending_slots: Vec<usize> = Vec::new();
    let mut pending_futs: Vec<BoxFuture<'a, FieldOutcome>> = Vec::new();

    for cf in collected {
        let step = path.with_field(cf.response_name, |field_path| {
            execute_field_step(ctx, object_type, parent_value, cf, field_path)
        });
        match step {
            StepResult::Ready(FieldOutcome::Value(val)) => {
                result_map.push_unique(cf.response_name.to_owned(), val);
            }
            StepResult::Ready(FieldOutcome::Omit) => {}
            StepResult::Ready(FieldOutcome::NullBubble) => {
                bubbled = true;
            }
            StepResult::Pending(fut) => {
                // Reserve exact field order in `result_map` with a placeholder.
                let slot_idx = result_map.len();
                result_map.push_unique(cf.response_name.to_owned(), Value::Null);
                pending_slots.push(slot_idx);
                pending_futs.push(fut);
            }
        }
    }

    if pending_futs.is_empty() {
        return StepResult::Ready(if bubbled {
            Err(NullBubble)
        } else {
            Ok(Value::Object(result_map))
        });
    }

    // Single pending sibling (e.g. `Item` with sync scalar fields + 1 async field):
    // await directly without allocating `JoinAll`.
    if pending_futs.len() == 1 {
        let slot_idx = pending_slots[0];
        let fut = pending_futs.pop().expect("len == 1");
        return StepResult::Pending(Box::pin(async move {
            match fut.await {
                FieldOutcome::Value(val) => {
                    if bubbled {
                        Err(NullBubble)
                    } else {
                        result_map.set_value_at(slot_idx, val);
                        Ok(Value::Object(result_map))
                    }
                }
                FieldOutcome::Omit => {
                    if bubbled {
                        Err(NullBubble)
                    } else {
                        Ok(Value::Object(result_map))
                    }
                }
                FieldOutcome::NullBubble => Err(NullBubble),
            }
        }));
    }

    StepResult::Pending(Box::pin(async move {
        let results = JoinAll::new(pending_futs).await;
        for (slot_idx, res) in pending_slots.into_iter().zip(results) {
            match res {
                FieldOutcome::Value(val) => {
                    result_map.set_value_at(slot_idx, val);
                }
                FieldOutcome::Omit => {}
                FieldOutcome::NullBubble => {
                    bubbled = true;
                }
            }
        }
        if bubbled {
            Err(NullBubble)
        } else {
            Ok(Value::Object(result_map))
        }
    }))
}

struct OwnedCollectedField<'a> {
    response_name: &'a str,
    field_name: &'a str,
    nodes: FieldNodes<'a>,
    field_def: Option<&'a FieldDef>,
    resolver: Option<&'a Arc<dyn FieldResolver>>,
    named_return_type: Option<&'a TypeDef>,
    is_introspection: bool,
}

impl<'a> OwnedCollectedField<'a> {
    fn from_ref(cf: &CollectedField<'a>) -> Self {
        Self {
            response_name: cf.response_name,
            field_name: cf.field_name,
            nodes: cf.nodes.clone_ref(),
            field_def: cf.field_def,
            resolver: cf.resolver,
            named_return_type: cf.named_return_type,
            is_introspection: cf.is_introspection,
        }
    }

    fn as_collected(&self) -> CollectedField<'a> {
        CollectedField {
            response_name: self.response_name,
            field_name: self.field_name,
            nodes: self.nodes.clone_ref(),
            field_def: self.field_def,
            resolver: self.resolver,
            named_return_type: self.named_return_type,
            is_introspection: self.is_introspection,
            child_collected: None,
            child_can_consume: false,
        }
    }
}

/// Zero-clone execution path when `parent_map` is owned and all collected fields
/// are unique, argument-free, default-resolved fields.
///
/// - When `parent_map`'s keys match `collected` in order and length (common when
///   resolvers construct objects in schema order), fields are completed IN PLACE
///   with zero `OrderedMap`, key `String`, or leaf `String` allocations.
/// - Otherwise, matching `(key, value)` entries are drained out of `parent_map`
///   without cloning values or unaliased keys.
#[allow(clippy::too_many_lines)]
fn execute_compiled_fields_owned<'a>(
    ctx: &'a ExecCtx<'a>,
    object_type: &'a ObjectType,
    mut parent_map: OrderedMap<String, Value>,
    collected: &[CollectedField<'a>],
    path: &mut ExecPath<'_, '_>,
) -> StepResult<'a, Result<Value, NullBubble>> {
    let has_inst = !ctx.instrumentations.is_empty();
    let in_place = parent_map.len() == collected.len()
        && parent_map
            .as_slice()
            .iter()
            .zip(collected.iter())
            .all(|((k, _), cf)| cf.response_name == cf.field_name && k == cf.field_name);

    let mut bubbled = false;
    let mut pending_slots: Vec<usize> = Vec::new();
    let mut pending_futs: Vec<BoxFuture<'a, FieldOutcome>> = Vec::new();

    if in_place {
        for (idx, cf) in collected.iter().enumerate() {
            let field_def = cf.field_def.expect("can_consume guarantees field_def");
            let raw_val = parent_map.replace_value_at(idx, Value::Null);
            let step = path.with_field(cf.response_name, |field_path| {
                let inst_states = if has_inst {
                    let p = field_path.as_cow();
                    let inst_ctx = FieldInstrumentationContext {
                        execution_id: ctx.execution_id,
                        parent_type: object_type,
                        field_def,
                        response_name: cf.response_name,
                        path: p.as_ref(),
                    };
                    InstStates::start(ctx.instrumentations, &inst_ctx)
                } else {
                    InstStates::None
                };
                finish_resolved_value_step(
                    ctx,
                    object_type,
                    field_def,
                    cf,
                    field_path,
                    inst_states,
                    Ok(ValueInput::Owned(raw_val)),
                )
            });
            match step {
                StepResult::Ready(FieldOutcome::Value(val)) => {
                    parent_map.set_value_at(idx, val);
                }
                StepResult::Ready(FieldOutcome::Omit) => {}
                StepResult::Ready(FieldOutcome::NullBubble) => {
                    bubbled = true;
                }
                StepResult::Pending(fut) => {
                    pending_slots.push(idx);
                    pending_futs.push(fut);
                }
            }
        }
        return finalize_object_results(parent_map, bubbled, pending_slots, pending_futs);
    }

    let mut entries: Vec<(String, Value)> = Vec::with_capacity(collected.len());
    for (idx, cf) in collected.iter().enumerate() {
        let field_def = cf.field_def.expect("can_consume guarantees field_def");
        let (owned_key, raw_val) =
            match parent_map.take_entry_draining(cf.field_name, idx, Value::Null) {
                Some((k, v)) if cf.response_name == cf.field_name => (k, v),
                Some((_, v)) => (cf.response_name.to_owned(), v),
                None => (cf.response_name.to_owned(), Value::Null),
            };
        let step = path.with_field(cf.response_name, |field_path| {
            let inst_states = if has_inst {
                let p = field_path.as_cow();
                let inst_ctx = FieldInstrumentationContext {
                    execution_id: ctx.execution_id,
                    parent_type: object_type,
                    field_def,
                    response_name: cf.response_name,
                    path: p.as_ref(),
                };
                InstStates::start(ctx.instrumentations, &inst_ctx)
            } else {
                InstStates::None
            };
            finish_resolved_value_step(
                ctx,
                object_type,
                field_def,
                cf,
                field_path,
                inst_states,
                Ok(ValueInput::Owned(raw_val)),
            )
        });
        match step {
            StepResult::Ready(FieldOutcome::Value(val)) => {
                entries.push((owned_key, val));
            }
            StepResult::Ready(FieldOutcome::Omit) => {}
            StepResult::Ready(FieldOutcome::NullBubble) => {
                bubbled = true;
            }
            StepResult::Pending(fut) => {
                let slot_idx = entries.len();
                entries.push((owned_key, Value::Null));
                pending_slots.push(slot_idx);
                pending_futs.push(fut);
            }
        }
    }

    let result_map = OrderedMap::from_unique_entries(entries);
    finalize_object_results(result_map, bubbled, pending_slots, pending_futs)
}

#[inline]
fn finalize_object_results(
    mut result_map: OrderedMap<String, Value>,
    mut bubbled: bool,
    pending_slots: Vec<usize>,
    mut pending_futs: Vec<BoxFuture<'_, FieldOutcome>>,
) -> StepResult<'_, Result<Value, NullBubble>> {
    if pending_futs.is_empty() {
        return StepResult::Ready(if bubbled {
            Err(NullBubble)
        } else {
            Ok(Value::Object(result_map))
        });
    }

    if pending_futs.len() == 1 {
        let slot_idx = pending_slots[0];
        let fut = pending_futs.pop().expect("len == 1");
        return StepResult::Pending(Box::pin(async move {
            match fut.await {
                FieldOutcome::Value(val) => {
                    if bubbled {
                        Err(NullBubble)
                    } else {
                        result_map.set_value_at(slot_idx, val);
                        Ok(Value::Object(result_map))
                    }
                }
                FieldOutcome::Omit => {
                    if bubbled {
                        Err(NullBubble)
                    } else {
                        Ok(Value::Object(result_map))
                    }
                }
                FieldOutcome::NullBubble => Err(NullBubble),
            }
        }));
    }

    StepResult::Pending(Box::pin(async move {
        let results = JoinAll::new(pending_futs).await;
        for (slot_idx, res) in pending_slots.into_iter().zip(results) {
            match res {
                FieldOutcome::Value(val) => {
                    result_map.set_value_at(slot_idx, val);
                }
                FieldOutcome::Omit => {}
                FieldOutcome::NullBubble => {
                    bubbled = true;
                }
            }
        }
        if bubbled {
            Err(NullBubble)
        } else {
            Ok(Value::Object(result_map))
        }
    }))
}

#[allow(clippy::too_many_lines)]
fn execute_field_step<'a>(
    ctx: &'a ExecCtx<'a>,
    parent_type: &'a ObjectType,
    parent_value: &Value,
    cf: &CollectedField<'a>,
    path: &mut ExecPath<'_, '_>,
) -> StepResult<'a, FieldOutcome> {
    let Some(field_def) = cf.field_def else {
        // Unvalidated query selecting unknown field: omit it from the response
        // (GraphQL spec Section 6.3 `ExecuteSelectionSet`).
        return StepResult::Ready(FieldOutcome::Omit);
    };
    let field_node = cf.nodes.first();
    let field_name = cf.field_name;
    let response_name = cf.response_name;
    let has_inst = !ctx.instrumentations.is_empty();

    // Zero-allocation borrowed introspection fast path (when no instrumentation needs raw descriptors).
    if cf.is_introspection && !has_inst {
        if field_name == "__typename" {
            return StepResult::Ready(FieldOutcome::Value(Value::String(parent_type.name.clone())));
        }
        if parent_type.name == ctx.schema.query_type_name() {
            if field_name == "__schema" {
                let Some(objs) = IntroSchemaObjs::from_schema(ctx.schema) else {
                    return StepResult::Ready(FieldOutcome::Value(Value::Null));
                };
                let mut plan = IntrospectionPlan::new(objs);
                let root_set = with_sub_selection_sets(cf.nodes.as_slice(), |sub_sets| {
                    plan.compile(ctx, IntroObjKind::Schema, sub_sets)
                });
                let path_node = match path {
                    ExecPath::Lazy(node) => *node,
                    ExecPath::Active(buf) => PathNode::Prefix(buf.as_slice()),
                };
                let outcome = execute_introspection_plan_node(
                    ctx,
                    &plan,
                    root_set,
                    IntrospectionTarget::Schema,
                    path_node,
                );
                return StepResult::Ready(match outcome {
                    Ok(v) => FieldOutcome::Value(v),
                    Err(NullBubble) => FieldOutcome::NullBubble,
                });
            }
            if field_name == "__type" {
                return StepResult::Ready(execute_root_type_introspection(
                    ctx, field_def, cf, path,
                ));
            }
        }
    }

    // Coerce arguments (0 allocations when `field_def.arguments` is empty).
    let arguments = if field_def.arguments.is_empty() {
        OrderedMap::new()
    } else {
        match coerce_argument_values(
            ctx.schema,
            &field_def.arguments,
            &field_node.arguments,
            &ctx.variables,
            ctx.source,
        ) {
            Ok(args) => args,
            Err(mut err) => {
                err.path = path.to_vec();
                if err.locations.is_empty()
                    && let Some(loc) = ctx.location(field_node.span)
                {
                    err.locations.push(loc);
                }
                ctx.push_error(*err);
                return StepResult::Ready(if field_def.ty.is_non_null() {
                    FieldOutcome::NullBubble
                } else {
                    FieldOutcome::Value(Value::Null)
                });
            }
        }
    };

    // Instrumentation: field start.
    let inst_states = if has_inst {
        let p = path.as_cow();
        let inst_ctx = FieldInstrumentationContext {
            execution_id: ctx.execution_id,
            parent_type,
            field_def,
            response_name,
            path: p.as_ref(),
        };
        InstStates::start(ctx.instrumentations, &inst_ctx)
    } else {
        InstStates::None
    };

    // 1. Introspection (when instrumentation is active).
    if cf.is_introspection
        && let Some(intro_val) = resolve_introspection_field(
            ctx.schema,
            &parent_type.name,
            field_name,
            parent_value,
            &arguments,
        )
    {
        return finish_resolved_value_step(
            ctx,
            parent_type,
            field_def,
            cf,
            path,
            inst_states,
            Ok(ValueInput::Owned(intro_val)),
        );
    }

    // 2. Custom resolver (if registered).
    if let Some(resolver) = cf.resolver {
        let p_cow = path.as_cow();
        let rctx = ResolveContext {
            schema: ctx.schema,
            parent: parent_value,
            parent_type,
            field_def,
            field_node,
            field_nodes: cf.nodes.as_slice(),
            arguments: &arguments,
            variables: &ctx.variables,
            path: p_cow.as_ref(),
            data: ctx.data,
            operation: ctx.operation,
            fragments: &ctx.fragments,
        };

        if let Some(detached) = resolver.resolve_detached(rctx) {
            match detached {
                ResolveFuture::Ready(res) => {
                    return finish_resolved_value_step(
                        ctx,
                        parent_type,
                        field_def,
                        cf,
                        path,
                        inst_states,
                        res.map(ValueInput::Owned),
                    );
                }
                ResolveFuture::Pending(fut) => {
                    let owned_path = p_cow.into_owned();
                    let owned_nodes = cf.nodes.clone_ref();
                    let named_return_type = cf.named_return_type;
                    return StepResult::Pending(Box::pin(async move {
                        let resolved = fut.await;
                        finish_resolved_async(
                            ctx,
                            parent_type,
                            field_def,
                            response_name,
                            field_name,
                            owned_nodes,
                            named_return_type,
                            owned_path,
                            inst_states,
                            resolved,
                        )
                        .await
                    }));
                }
            }
        }

        // Fallback for custom `FieldResolver` implementations whose `resolve()` future
        // may borrow from `ResolveContext` (e.g. `parent`, `arguments`, `path`).
        let owned_parent = parent_value.clone();
        let owned_path = p_cow.into_owned();
        let owned_nodes = cf.nodes.clone_ref();
        let named_return_type = cf.named_return_type;
        return StepResult::Pending(Box::pin(async move {
            let rctx = ResolveContext {
                schema: ctx.schema,
                parent: &owned_parent,
                parent_type,
                field_def,
                field_node: owned_nodes.first(),
                field_nodes: owned_nodes.as_slice(),
                arguments: &arguments,
                variables: &ctx.variables,
                path: &owned_path,
                data: ctx.data,
                operation: ctx.operation,
                fragments: &ctx.fragments,
            };
            let resolved = match resolver.resolve(rctx) {
                ResolveFuture::Ready(res) => res,
                ResolveFuture::Pending(fut) => fut.await,
            };
            finish_resolved_async(
                ctx,
                parent_type,
                field_def,
                response_name,
                field_name,
                owned_nodes,
                named_return_type,
                owned_path,
                inst_states,
                resolved,
            )
            .await
        }));
    }

    // 3. Default property resolver (zero-clone borrowed lookup!).
    let borrowed = match parent_value {
        Value::Object(map) => map.get(field_name).unwrap_or(&NULL_VALUE),
        _ => &NULL_VALUE,
    };
    finish_resolved_value_step(
        ctx,
        parent_type,
        field_def,
        cf,
        path,
        inst_states,
        Ok(ValueInput::Borrowed(borrowed)),
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_resolved_value_step<'a>(
    ctx: &'a ExecCtx<'a>,
    parent_type: &'a ObjectType,
    field_def: &'a FieldDef,
    cf: &CollectedField<'a>,
    path: &mut ExecPath<'_, '_>,
    inst_states: InstStates,
    resolved: Result<ValueInput<'_>, crate::error::FieldError>,
) -> StepResult<'a, FieldOutcome> {
    let field_node = cf.nodes.first();
    match resolved {
        Err(field_err) => {
            let err_path = path.to_vec();
            let gql_err = field_err.into_graphql_error(ctx.location(field_node.span), err_path);
            if !matches!(inst_states, InstStates::None) {
                let inst_ctx = FieldInstrumentationContext {
                    execution_id: ctx.execution_id,
                    parent_type,
                    field_def,
                    response_name: cf.response_name,
                    path: &gql_err.path,
                };
                inst_states.end(ctx.instrumentations, &inst_ctx, Err(&gql_err));
            }
            ctx.push_error(gql_err);
            StepResult::Ready(if field_def.ty.is_non_null() {
                FieldOutcome::NullBubble
            } else {
                FieldOutcome::Value(Value::Null)
            })
        }
        Ok(raw_value) => {
            if !matches!(inst_states, InstStates::None) {
                let p = path.as_cow();
                let inst_ctx = FieldInstrumentationContext {
                    execution_id: ctx.execution_id,
                    parent_type,
                    field_def,
                    response_name: cf.response_name,
                    path: p.as_ref(),
                };
                inst_states.end(ctx.instrumentations, &inst_ctx, Ok(raw_value.as_ref()));
            }

            // Ultra-fast path for leaf scalars & enums (most fields in any query!).
            if let Some(type_def @ (TypeDef::Scalar(_) | TypeDef::Enum(_))) = cf.named_return_type {
                if raw_value.is_null() {
                    if field_def.ty.is_non_null() {
                        push_non_null_error(
                            ctx,
                            &parent_type.name,
                            cf.field_name,
                            field_node.span,
                            path.to_vec(),
                        );
                        return StepResult::Ready(FieldOutcome::NullBubble);
                    }
                    return StepResult::Ready(FieldOutcome::Value(Value::Null));
                }
                let serialized = match raw_value {
                    ValueInput::Owned(v) => serialize_leaf_value_owned(type_def, v),
                    ValueInput::Borrowed(v) => serialize_leaf_value(type_def, v),
                };
                return StepResult::Ready(match serialized {
                    Ok(v) => FieldOutcome::Value(v),
                    Err(err) => {
                        let gql_err =
                            err.into_graphql_error(ctx.location(field_node.span), path.to_vec());
                        ctx.push_error(gql_err);
                        if field_def.ty.is_non_null() {
                            FieldOutcome::NullBubble
                        } else {
                            FieldOutcome::Value(Value::Null)
                        }
                    }
                });
            }

            let precompiled_children = cf
                .child_collected
                .as_deref()
                .map(|c| (c, cf.child_can_consume));
            match complete_value_step(
                ctx,
                &field_def.ty,
                &parent_type.name,
                cf.field_name,
                cf.nodes.as_slice(),
                cf.named_return_type,
                precompiled_children,
                path,
                raw_value,
            ) {
                StepResult::Ready(Ok(val)) => StepResult::Ready(FieldOutcome::Value(val)),
                StepResult::Ready(Err(NullBubble)) => StepResult::Ready(FieldOutcome::NullBubble),
                StepResult::Pending(fut) => StepResult::Pending(Box::pin(async move {
                    match fut.await {
                        Ok(val) => FieldOutcome::Value(val),
                        Err(NullBubble) => FieldOutcome::NullBubble,
                    }
                })),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_resolved_async<'a>(
    ctx: &'a ExecCtx<'a>,
    parent_type: &'a ObjectType,
    field_def: &'a FieldDef,
    response_name: &'a str,
    field_name: &'a str,
    field_nodes: FieldNodes<'a>,
    named_return_type: Option<&'a TypeDef>,
    path: Vec<PathSegment>,
    inst_states: InstStates,
    resolved: Result<Value, crate::error::FieldError>,
) -> FieldOutcome {
    let field_node = field_nodes.first();
    match resolved {
        Err(field_err) => {
            let gql_err = field_err.into_graphql_error(ctx.location(field_node.span), path);
            if !matches!(inst_states, InstStates::None) {
                let inst_ctx = FieldInstrumentationContext {
                    execution_id: ctx.execution_id,
                    parent_type,
                    field_def,
                    response_name,
                    path: &gql_err.path,
                };
                inst_states.end(ctx.instrumentations, &inst_ctx, Err(&gql_err));
            }
            ctx.push_error(gql_err);
            if field_def.ty.is_non_null() {
                FieldOutcome::NullBubble
            } else {
                FieldOutcome::Value(Value::Null)
            }
        }
        Ok(raw_value) => {
            if !matches!(inst_states, InstStates::None) {
                let inst_ctx = FieldInstrumentationContext {
                    execution_id: ctx.execution_id,
                    parent_type,
                    field_def,
                    response_name,
                    path: &path,
                };
                inst_states.end(ctx.instrumentations, &inst_ctx, Ok(&raw_value));
            }
            let mut path = path;
            let step = {
                let mut exec_path = if ctx.instrumentations.is_empty() {
                    ExecPath::Lazy(PathNode::Prefix(&path))
                } else {
                    ExecPath::Active(&mut path)
                };
                complete_value_step(
                    ctx,
                    &field_def.ty,
                    &parent_type.name,
                    field_name,
                    field_nodes.as_slice(),
                    named_return_type,
                    None,
                    &mut exec_path,
                    ValueInput::Owned(raw_value),
                )
            };
            match step {
                StepResult::Ready(Ok(val)) => FieldOutcome::Value(val),
                StepResult::Ready(Err(NullBubble)) => FieldOutcome::NullBubble,
                StepResult::Pending(fut) => match fut.await {
                    Ok(val) => FieldOutcome::Value(val),
                    Err(NullBubble) => FieldOutcome::NullBubble,
                },
            }
        }
    }
}

#[inline]
fn push_non_null_error(
    ctx: &ExecCtx<'_>,
    parent_type_name: &str,
    field_name: &str,
    span: ast::Span,
    path: Vec<PathSegment>,
) {
    let mut err = GraphQLError::new(format!(
        "Cannot return null for non-nullable field {parent_type_name}.{field_name}."
    ))
    .with_path(path);
    if let Some(loc) = ctx.location(span) {
        err = err.with_location(loc);
    }
    ctx.push_error(err);
}

/// GraphQL spec Section 6.4.3 `CompleteValue`.
#[allow(clippy::too_many_arguments)]
fn complete_value_step<'a>(
    ctx: &'a ExecCtx<'a>,
    return_type: &'a TypeRef,
    parent_type_name: &'a str,
    field_name: &'a str,
    field_nodes: &[&'a ast::Field],
    pre_resolved_named: Option<&'a TypeDef>,
    precompiled_children: Option<(&[CollectedField<'a>], bool)>,
    path: &mut ExecPath<'_, '_>,
    result: ValueInput<'_>,
) -> StepResult<'a, Result<Value, NullBubble>> {
    if let TypeRef::NonNull(inner) = return_type {
        if result.is_null() {
            push_non_null_error(
                ctx,
                parent_type_name,
                field_name,
                field_nodes[0].span,
                path.to_vec(),
            );
            return StepResult::Ready(Err(NullBubble));
        }
        return complete_non_null_value_step(
            ctx,
            inner,
            parent_type_name,
            field_name,
            field_nodes,
            pre_resolved_named,
            precompiled_children,
            path,
            result,
        );
    }

    if result.is_null() {
        return StepResult::Ready(Ok(Value::Null));
    }

    match complete_non_null_value_step(
        ctx,
        return_type,
        parent_type_name,
        field_name,
        field_nodes,
        pre_resolved_named,
        precompiled_children,
        path,
        result,
    ) {
        StepResult::Ready(Ok(val)) => StepResult::Ready(Ok(val)),
        StepResult::Ready(Err(NullBubble)) => StepResult::Ready(Ok(Value::Null)),
        StepResult::Pending(fut) => StepResult::Pending(Box::pin(async move {
            match fut.await {
                Ok(val) => Ok(val),
                Err(NullBubble) => Ok(Value::Null),
            }
        })),
    }
}

/// Complete a known-non-null runtime `result` against a nullable `List` or `Named`
/// type. Returns `Err(NullBubble)` when an error occurs (already recorded in `ctx`)
/// or when a non-null child bubbles up.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn complete_non_null_value_step<'a>(
    ctx: &'a ExecCtx<'a>,
    return_type: &'a TypeRef,
    parent_type_name: &'a str,
    field_name: &'a str,
    field_nodes: &[&'a ast::Field],
    pre_resolved_named: Option<&'a TypeDef>,
    precompiled_children: Option<(&[CollectedField<'a>], bool)>,
    path: &mut ExecPath<'_, '_>,
    result: ValueInput<'_>,
) -> StepResult<'a, Result<Value, NullBubble>> {
    match return_type {
        TypeRef::NonNull(inner) => complete_non_null_value_step(
            ctx,
            inner,
            parent_type_name,
            field_name,
            field_nodes,
            pre_resolved_named,
            precompiled_children,
            path,
            result,
        ),
        TypeRef::List(inner) => complete_list_step(
            ctx,
            inner,
            parent_type_name,
            field_name,
            field_nodes,
            path,
            result,
        ),
        TypeRef::Named(type_name) => {
            let type_def = match pre_resolved_named {
                Some(td) => td,
                None => match ctx.schema.get_type(type_name) {
                    Some(td) => td,
                    None => return StepResult::Ready(Ok(Value::Null)),
                },
            };
            match type_def {
                TypeDef::Scalar(_) | TypeDef::Enum(_) => {
                    let serialized = match result {
                        ValueInput::Owned(v) => serialize_leaf_value_owned(type_def, v),
                        ValueInput::Borrowed(v) => serialize_leaf_value(type_def, v),
                    };
                    match serialized {
                        Ok(s) => StepResult::Ready(Ok(s)),
                        Err(err) => {
                            let gql_err = err.into_graphql_error(
                                ctx.location(field_nodes[0].span),
                                path.to_vec(),
                            );
                            ctx.push_error(gql_err);
                            StepResult::Ready(Err(NullBubble))
                        }
                    }
                }
                TypeDef::Object(obj_ty) => {
                    if let Some((children, child_can_consume)) = precompiled_children {
                        execute_compiled_fields_step(
                            ctx,
                            obj_ty,
                            result,
                            children,
                            child_can_consume,
                            path,
                            false,
                        )
                    } else {
                        with_sub_selection_sets(field_nodes, |sub_sets| {
                            execute_selection_set_step(ctx, obj_ty, result, sub_sets, path, false)
                        })
                    }
                }
                TypeDef::Interface(_) | TypeDef::Union(_) => {
                    let concrete_name = {
                        let val_ref = result.as_ref();
                        let Some(concrete_name) = ctx.resolve_abstract_type(type_name, val_ref)
                        else {
                            let mut err = GraphQLError::new(format!(
                                "Abstract type \"{type_name}\" must resolve to an Object type at runtime for field \"{parent_type_name}.{field_name}\"."
                            ))
                            .with_path(path.to_vec());
                            if let Some(loc) = ctx.location(field_nodes[0].span) {
                                err = err.with_location(loc);
                            }
                            ctx.push_error(err);
                            return StepResult::Ready(Err(NullBubble));
                        };
                        concrete_name
                    };

                    if !ctx.schema.is_possible_type(type_name, &concrete_name) {
                        let mut err = GraphQLError::new(format!(
                            "Runtime Object type \"{concrete_name}\" is not a possible type for \"{type_name}\"."
                        ))
                        .with_path(path.to_vec());
                        if let Some(loc) = ctx.location(field_nodes[0].span) {
                            err = err.with_location(loc);
                        }
                        ctx.push_error(err);
                        return StepResult::Ready(Err(NullBubble));
                    }

                    let Some(concrete_obj) = ctx
                        .schema
                        .get_type(&concrete_name)
                        .and_then(TypeDef::as_object)
                    else {
                        return StepResult::Ready(Ok(Value::Null));
                    };

                    with_sub_selection_sets(field_nodes, |sub_sets| {
                        execute_selection_set_step(ctx, concrete_obj, result, sub_sets, path, false)
                    })
                }
                TypeDef::InputObject(_) => StepResult::Ready(Ok(Value::Null)),
            }
        }
    }
}

/// Complete a list value, collecting object sub-selection fields ONCE across
/// all elements when the list's item type is a concrete [`ObjectType`].
#[allow(clippy::too_many_lines)]
fn complete_list_step<'a>(
    ctx: &'a ExecCtx<'a>,
    inner: &'a TypeRef,
    parent_type_name: &'a str,
    field_name: &'a str,
    field_nodes: &[&'a ast::Field],
    path: &mut ExecPath<'_, '_>,
    result: ValueInput<'_>,
) -> StepResult<'a, Result<Value, NullBubble>> {
    let is_list = matches!(result.as_ref(), Value::List(_));
    if !is_list {
        let mut err = GraphQLError::new(format!(
            "Expected Iterable, but did not find one for field \"{parent_type_name}.{field_name}\"."
        ))
        .with_path(path.to_vec());
        if let Some(loc) = ctx.location(field_nodes[0].span) {
            err = err.with_location(loc);
        }
        ctx.push_error(err);
        return StepResult::Ready(Err(NullBubble));
    }

    let len = match result.as_ref() {
        Value::List(items) => items.len(),
        _ => unreachable!(),
    };
    if len == 0 {
        return StepResult::Ready(Ok(Value::List(Vec::new())));
    }

    // Fast path: list of concrete Object items (`[Item]` or `[Item!]`) —
    // collect & pre-resolve the item's fields (and nested Object children) ONCE
    // for all `len` elements!
    let item_non_null = inner.is_non_null();
    let item_nullable_type = inner.nullable_type();
    if let TypeRef::Named(item_type_name) = item_nullable_type
        && let Some(TypeDef::Object(item_obj)) = ctx.schema.get_type(item_type_name)
    {
        let mut collected = with_sub_selection_sets(field_nodes, |sub_sets| {
            collect_compiled_fields(ctx, item_obj, sub_sets)
        });
        precompile_object_children(ctx, &mut collected, 8);
        let can_consume = can_consume_owned_parent(&collected);

        let mut bubbled = false;
        let mut pending_slots: Vec<usize> = Vec::new();
        let mut pending_futs: Vec<BoxFuture<'a, Result<Value, NullBubble>>> = Vec::new();

        match result {
            ValueInput::Owned(Value::List(mut items)) => {
                // Reuse the owned `Vec<Value>` in place (zero list buffer allocation).
                for (idx, slot) in items.iter_mut().enumerate() {
                    let item = std::mem::replace(slot, Value::Null);
                    let item_step = path.with_index(idx, |item_path| {
                        if item.is_null() {
                            if item_non_null {
                                push_non_null_error(
                                    ctx,
                                    parent_type_name,
                                    field_name,
                                    field_nodes[0].span,
                                    item_path.to_vec(),
                                );
                                return StepResult::Ready(Err(NullBubble));
                            }
                            return StepResult::Ready(Ok(Value::Null));
                        }
                        let step = execute_compiled_fields_step(
                            ctx,
                            item_obj,
                            ValueInput::Owned(item),
                            &collected,
                            can_consume,
                            item_path,
                            false,
                        );
                        if item_non_null {
                            step
                        } else {
                            match step {
                                StepResult::Ready(Ok(v)) => StepResult::Ready(Ok(v)),
                                StepResult::Ready(Err(NullBubble)) => {
                                    StepResult::Ready(Ok(Value::Null))
                                }
                                StepResult::Pending(fut) => {
                                    StepResult::Pending(Box::pin(async move {
                                        match fut.await {
                                            Ok(v) => Ok(v),
                                            Err(NullBubble) => Ok(Value::Null),
                                        }
                                    }))
                                }
                            }
                        }
                    });

                    match item_step {
                        StepResult::Ready(Ok(val)) => *slot = val,
                        StepResult::Ready(Err(NullBubble)) => {
                            bubbled = true;
                        }
                        StepResult::Pending(fut) => {
                            pending_slots.push(idx);
                            pending_futs.push(fut);
                        }
                    }
                }
                return finalize_list_results(items, bubbled, pending_slots, pending_futs);
            }
            ValueInput::Borrowed(Value::List(items_slice)) => {
                let mut out = Vec::with_capacity(len);
                for (idx, item) in items_slice.iter().enumerate() {
                    let item_step = path.with_index(idx, |item_path| {
                        if item.is_null() {
                            if item_non_null {
                                push_non_null_error(
                                    ctx,
                                    parent_type_name,
                                    field_name,
                                    field_nodes[0].span,
                                    item_path.to_vec(),
                                );
                                return StepResult::Ready(Err(NullBubble));
                            }
                            return StepResult::Ready(Ok(Value::Null));
                        }
                        let step = execute_compiled_fields_step(
                            ctx,
                            item_obj,
                            ValueInput::Borrowed(item),
                            &collected,
                            can_consume,
                            item_path,
                            false,
                        );
                        if item_non_null {
                            step
                        } else {
                            match step {
                                StepResult::Ready(Ok(v)) => StepResult::Ready(Ok(v)),
                                StepResult::Ready(Err(NullBubble)) => {
                                    StepResult::Ready(Ok(Value::Null))
                                }
                                StepResult::Pending(fut) => {
                                    StepResult::Pending(Box::pin(async move {
                                        match fut.await {
                                            Ok(v) => Ok(v),
                                            Err(NullBubble) => Ok(Value::Null),
                                        }
                                    }))
                                }
                            }
                        }
                    });

                    match item_step {
                        StepResult::Ready(Ok(val)) => out.push(val),
                        StepResult::Ready(Err(NullBubble)) => {
                            bubbled = true;
                            out.push(Value::Null);
                        }
                        StepResult::Pending(fut) => {
                            pending_slots.push(out.len());
                            out.push(Value::Null);
                            pending_futs.push(fut);
                        }
                    }
                }
                return finalize_list_results(out, bubbled, pending_slots, pending_futs);
            }
            _ => unreachable!(),
        }
    }

    // General list completion (scalars, enums, nested lists, interfaces, unions).
    let pre_resolved_item = match item_nullable_type {
        TypeRef::Named(tname) => ctx.schema.get_type(tname),
        _ => None,
    };
    let mut out = Vec::with_capacity(len);
    let mut bubbled = false;
    let mut pending_slots: Vec<usize> = Vec::new();
    let mut pending_futs: Vec<BoxFuture<'a, Result<Value, NullBubble>>> = Vec::new();

    match result {
        ValueInput::Owned(Value::List(items)) => {
            for (idx, item) in items.into_iter().enumerate() {
                let item_step = path.with_index(idx, |item_path| {
                    complete_value_step(
                        ctx,
                        inner,
                        parent_type_name,
                        field_name,
                        field_nodes,
                        pre_resolved_item,
                        None,
                        item_path,
                        ValueInput::Owned(item),
                    )
                });
                match item_step {
                    StepResult::Ready(Ok(val)) => out.push(val),
                    StepResult::Ready(Err(NullBubble)) => {
                        bubbled = true;
                        out.push(Value::Null);
                    }
                    StepResult::Pending(fut) => {
                        pending_slots.push(out.len());
                        out.push(Value::Null);
                        pending_futs.push(fut);
                    }
                }
            }
        }
        ValueInput::Borrowed(Value::List(items)) => {
            for (idx, item) in items.iter().enumerate() {
                let item_step = path.with_index(idx, |item_path| {
                    complete_value_step(
                        ctx,
                        inner,
                        parent_type_name,
                        field_name,
                        field_nodes,
                        pre_resolved_item,
                        None,
                        item_path,
                        ValueInput::Borrowed(item),
                    )
                });
                match item_step {
                    StepResult::Ready(Ok(val)) => out.push(val),
                    StepResult::Ready(Err(NullBubble)) => {
                        bubbled = true;
                        out.push(Value::Null);
                    }
                    StepResult::Pending(fut) => {
                        pending_slots.push(out.len());
                        out.push(Value::Null);
                        pending_futs.push(fut);
                    }
                }
            }
        }
        _ => unreachable!(),
    }

    finalize_list_results(out, bubbled, pending_slots, pending_futs)
}

#[inline]
fn finalize_list_results(
    mut out: Vec<Value>,
    mut bubbled: bool,
    pending_slots: Vec<usize>,
    mut pending_futs: Vec<BoxFuture<'_, Result<Value, NullBubble>>>,
) -> StepResult<'_, Result<Value, NullBubble>> {
    if pending_futs.is_empty() {
        return StepResult::Ready(if bubbled {
            Err(NullBubble)
        } else {
            Ok(Value::List(out))
        });
    }

    if pending_futs.len() == 1 {
        let slot = pending_slots[0];
        let fut = pending_futs.pop().expect("len == 1");
        return StepResult::Pending(Box::pin(async move {
            match fut.await {
                Ok(val) => {
                    if bubbled {
                        Err(NullBubble)
                    } else {
                        out[slot] = val;
                        Ok(Value::List(out))
                    }
                }
                Err(NullBubble) => Err(NullBubble),
            }
        }));
    }

    StepResult::Pending(Box::pin(async move {
        let completed = JoinAll::new(pending_futs).await;
        for (slot, res) in pending_slots.into_iter().zip(completed) {
            match res {
                Ok(val) => out[slot] = val,
                Err(NullBubble) => bubbled = true,
            }
        }
        if bubbled {
            Err(NullBubble)
        } else {
            Ok(Value::List(out))
        }
    }))
}

// ---------------------------------------------------------------------------
// Zero-allocation borrowed introspection execution fast path
// ---------------------------------------------------------------------------

fn execute_root_type_introspection<'a>(
    ctx: &'a ExecCtx<'a>,
    field_def: &'a FieldDef,
    cf: &CollectedField<'a>,
    path: &mut ExecPath<'_, '_>,
) -> FieldOutcome {
    let field_node = cf.nodes.first();
    // Fast path for `__type(name: "TypeName")` without allocating an arguments map.
    let fast_name =
        if field_node.arguments.len() == 1 && field_node.arguments[0].name.as_str() == "name" {
            match &field_node.arguments[0].value.kind {
                ast::ValueKind::String(s) => Some(s.value.as_str()),
                _ => None,
            }
        } else {
            None
        };

    let target_def = if let Some(name) = fast_name {
        ctx.schema.get_type(name)
    } else {
        let args = match coerce_argument_values(
            ctx.schema,
            &field_def.arguments,
            &field_node.arguments,
            &ctx.variables,
            ctx.source,
        ) {
            Ok(args) => args,
            Err(mut err) => {
                err.path = path.to_vec();
                if err.locations.is_empty()
                    && let Some(loc) = ctx.location(field_node.span)
                {
                    err.locations.push(loc);
                }
                ctx.push_error(*err);
                return FieldOutcome::Value(Value::Null);
            }
        };
        args.get("name")
            .and_then(Value::as_str)
            .and_then(|n| ctx.schema.get_type(n))
    };

    let Some(td) = target_def else {
        return FieldOutcome::Value(Value::Null);
    };
    let Some(objs) = IntroSchemaObjs::from_schema(ctx.schema) else {
        return FieldOutcome::Value(Value::Null);
    };

    let mut plan = IntrospectionPlan::new(objs);
    let root_set = with_sub_selection_sets(cf.nodes.as_slice(), |sub_sets| {
        plan.compile(ctx, IntroObjKind::Type, sub_sets)
    });
    let path_node = match path {
        ExecPath::Lazy(node) => *node,
        ExecPath::Active(buf) => PathNode::Prefix(buf.as_slice()),
    };
    let res = execute_introspection_plan_node(
        ctx,
        &plan,
        root_set,
        IntrospectionTarget::NamedType(td),
        path_node,
    );
    match res {
        Ok(val) => FieldOutcome::Value(val),
        // `__type` is nullable, so a NullBubble inside `__Type` resolves `__type` to `null`.
        Err(NullBubble) => FieldOutcome::Value(Value::Null),
    }
}

/// Pre-evaluated `includeDeprecated` argument for an introspection field.
#[derive(Clone, Copy)]
enum IncludeDeprecatedPlan<'a> {
    Static(bool),
    Dynamic(&'a FieldDef, &'a ast::Field),
}

/// Pre-compiled introspection field plan node (built once per unique
/// `(SelectionSet, IntroObjKind)` pair in the query).
struct CompiledIntroField<'a> {
    response_name: &'a str,
    field_name: &'a str,
    op: IntroFieldOp,
    is_non_null: bool,
    span: ast::Span,
    include_deprecated: IncludeDeprecatedPlan<'a>,
    child_plan: Option<usize>,
}

/// Flat arena of pre-compiled introspection selection sets for one `__schema` or
/// `__type` execution. Eliminates per-object field-cache lookups, `Rc` refcount
/// traffic, `schema.get_type("__Type")` lookups, `CompactStr::as_str()` UTF-8
/// checks, string-matched field dispatch, and temporary target list `Vec`s.
struct IntrospectionPlan<'a> {
    objs: IntroSchemaObjs<'a>,
    sets: Vec<Vec<CompiledIntroField<'a>>>,
    index: OrderedMap<(usize, u8), usize>,
}

impl<'a> IntrospectionPlan<'a> {
    fn new(objs: IntroSchemaObjs<'a>) -> Self {
        Self {
            objs,
            sets: Vec::with_capacity(12),
            index: OrderedMap::with_capacity(12),
        }
    }

    fn compile(
        &mut self,
        ctx: &'a ExecCtx<'a>,
        obj_kind: IntroObjKind,
        selection_sets: &[&'a ast::SelectionSet],
    ) -> usize {
        if selection_sets.len() == 1 {
            let key = (
                std::ptr::from_ref(selection_sets[0]) as usize,
                obj_kind as u8,
            );
            if let Some(&cached_idx) = self.index.get(&key) {
                return cached_idx;
            }
            let slot_idx = self.sets.len();
            self.sets.push(Vec::new());
            self.index.push_unique(key, slot_idx);
            let fields = self.compile_fields(ctx, obj_kind, selection_sets);
            self.sets[slot_idx] = fields;
            slot_idx
        } else {
            let slot_idx = self.sets.len();
            self.sets.push(Vec::new());
            let fields = self.compile_fields(ctx, obj_kind, selection_sets);
            self.sets[slot_idx] = fields;
            slot_idx
        }
    }

    fn compile_fields(
        &mut self,
        ctx: &'a ExecCtx<'a>,
        obj_kind: IntroObjKind,
        selection_sets: &[&'a ast::SelectionSet],
    ) -> Vec<CompiledIntroField<'a>> {
        let obj_type = self.objs.get(obj_kind);
        let collected = collect_compiled_fields(ctx, obj_type, selection_sets);
        let mut out = Vec::with_capacity(collected.len());
        for cf in collected {
            let Some(field_def) = cf.field_def else {
                continue;
            };
            let field_node = cf.nodes.first();
            let op = IntroFieldOp::resolve(obj_kind, cf.field_name);
            let include_deprecated = precompile_include_deprecated(ctx, field_def, field_node);
            let child_plan = op.child_obj_kind().map(|child_kind| {
                with_sub_selection_sets(cf.nodes.as_slice(), |sub_sets| {
                    self.compile(ctx, child_kind, sub_sets)
                })
            });
            out.push(CompiledIntroField {
                response_name: cf.response_name,
                field_name: cf.field_name,
                op,
                is_non_null: field_def.ty.is_non_null(),
                span: field_node.span,
                include_deprecated,
                child_plan,
            });
        }
        out
    }
}

fn precompile_include_deprecated<'a>(
    ctx: &ExecCtx<'a>,
    field_def: &'a FieldDef,
    field_node: &'a ast::Field,
) -> IncludeDeprecatedPlan<'a> {
    if field_def.arguments.is_empty() || field_node.arguments.is_empty() {
        return IncludeDeprecatedPlan::Static(false);
    }
    if field_node.arguments.len() == 1
        && field_node.arguments[0].name.as_str() == "includeDeprecated"
    {
        match &field_node.arguments[0].value.kind {
            ast::ValueKind::Boolean(b) => return IncludeDeprecatedPlan::Static(*b),
            ast::ValueKind::Null => return IncludeDeprecatedPlan::Static(false),
            ast::ValueKind::Variable(v) => match ctx.variables.get(v.as_str()) {
                None | Some(Value::Null) => return IncludeDeprecatedPlan::Static(false),
                Some(Value::Boolean(b)) => return IncludeDeprecatedPlan::Static(*b),
                Some(_) => {}
            },
            _ => {}
        }
    }
    IncludeDeprecatedPlan::Dynamic(field_def, field_node)
}

#[cold]
#[inline(never)]
fn eval_dynamic_include_deprecated(
    ctx: &ExecCtx<'_>,
    field_def: &FieldDef,
    field_node: &ast::Field,
    path: PathNode<'_>,
) -> Result<bool, Option<NullBubble>> {
    match coerce_argument_values(
        ctx.schema,
        &field_def.arguments,
        &field_node.arguments,
        &ctx.variables,
        ctx.source,
    ) {
        Ok(args) => Ok(args
            .get("includeDeprecated")
            .and_then(Value::as_bool)
            .unwrap_or(false)),
        Err(mut err) => {
            err.path = path.to_vec();
            if err.locations.is_empty()
                && let Some(loc) = ctx.location(field_node.span)
            {
                err.locations.push(loc);
            }
            ctx.push_error(*err);
            if field_def.ty.is_non_null() {
                Err(Some(NullBubble))
            } else {
                Err(None)
            }
        }
    }
}

#[inline]
fn finish_intro_child(
    res: Result<Value, NullBubble>,
    is_non_null: bool,
) -> Result<Value, NullBubble> {
    match res {
        Ok(v) => Ok(v),
        Err(NullBubble) => {
            if is_non_null {
                Err(NullBubble)
            } else {
                Ok(Value::Null)
            }
        }
    }
}

#[inline]
fn exec_intro_list<'a, I>(
    ctx: &'a ExecCtx<'a>,
    plan: &IntrospectionPlan<'a>,
    child_set: usize,
    is_non_null: bool,
    path: PathNode<'_>,
    cap_hint: usize,
    iter: I,
) -> Result<Value, NullBubble>
where
    I: Iterator<Item = IntrospectionTarget<'a>>,
{
    let mut list_out = Vec::with_capacity(cap_hint);
    let mut list_bubbled = false;
    for (idx, child_target) in iter.enumerate() {
        let elem_path = PathNode::Index(&path, idx);
        match execute_introspection_plan_node(ctx, plan, child_set, child_target, elem_path) {
            Ok(v) => list_out.push(v),
            Err(NullBubble) => list_bubbled = true,
        }
    }
    if list_bubbled {
        if is_non_null {
            Err(NullBubble)
        } else {
            Ok(Value::Null)
        }
    } else {
        Ok(Value::List(list_out))
    }
}

#[allow(clippy::too_many_lines)]
fn execute_introspection_plan_node<'a>(
    ctx: &'a ExecCtx<'a>,
    plan: &IntrospectionPlan<'a>,
    set_idx: usize,
    target: IntrospectionTarget<'a>,
    path: PathNode<'_>,
) -> Result<Value, NullBubble> {
    let fields = &plan.sets[set_idx];
    let mut entries: Vec<(String, Value)> = Vec::with_capacity(fields.len());
    let mut bubbled = false;

    for cf in fields {
        let field_path = PathNode::Field(&path, cf.response_name);
        let include_deprecated = match cf.include_deprecated {
            IncludeDeprecatedPlan::Static(b) => b,
            IncludeDeprecatedPlan::Dynamic(fdef, fnode) => {
                match eval_dynamic_include_deprecated(ctx, fdef, fnode, field_path) {
                    Ok(b) => b,
                    Err(Some(NullBubble)) => {
                        bubbled = true;
                        continue;
                    }
                    Err(None) => {
                        entries.push((cf.response_name.to_owned(), Value::Null));
                        continue;
                    }
                }
            }
        };

        let field_res: Result<Value, NullBubble> = match (target, cf.op) {
            (_, IntroFieldOp::Typename(tname)) => Ok(Value::String(tname.to_owned())),

            // ---- __Schema ----
            (IntrospectionTarget::Schema, IntroFieldOp::SchemaDescription) => Ok(ctx
                .schema
                .description()
                .map_or(Value::Null, |d| Value::String(d.to_owned()))),
            (IntrospectionTarget::Schema, IntroFieldOp::SchemaTypes) => {
                let Some(child_set) = cf.child_plan else {
                    return Err(NullBubble);
                };
                exec_intro_list(
                    ctx,
                    plan,
                    child_set,
                    cf.is_non_null,
                    field_path,
                    ctx.schema.types().len(),
                    ctx.schema
                        .types()
                        .values()
                        .map(IntrospectionTarget::NamedType),
                )
            }
            (IntrospectionTarget::Schema, IntroFieldOp::SchemaQueryType) => {
                if let (Some(td), Some(child_set)) = (
                    ctx.schema.get_type(ctx.schema.query_type_name()),
                    cf.child_plan,
                ) {
                    finish_intro_child(
                        execute_introspection_plan_node(
                            ctx,
                            plan,
                            child_set,
                            IntrospectionTarget::NamedType(td),
                            field_path,
                        ),
                        cf.is_non_null,
                    )
                } else {
                    Ok(Value::Null)
                }
            }
            (IntrospectionTarget::Schema, IntroFieldOp::SchemaMutationType) => {
                if let (Some(td), Some(child_set)) = (
                    ctx.schema
                        .mutation_type_name()
                        .and_then(|n| ctx.schema.get_type(n)),
                    cf.child_plan,
                ) {
                    finish_intro_child(
                        execute_introspection_plan_node(
                            ctx,
                            plan,
                            child_set,
                            IntrospectionTarget::NamedType(td),
                            field_path,
                        ),
                        cf.is_non_null,
                    )
                } else {
                    Ok(Value::Null)
                }
            }
            (IntrospectionTarget::Schema, IntroFieldOp::SchemaSubscriptionType) => {
                if let (Some(td), Some(child_set)) = (
                    ctx.schema
                        .subscription_type_name()
                        .and_then(|n| ctx.schema.get_type(n)),
                    cf.child_plan,
                ) {
                    finish_intro_child(
                        execute_introspection_plan_node(
                            ctx,
                            plan,
                            child_set,
                            IntrospectionTarget::NamedType(td),
                            field_path,
                        ),
                        cf.is_non_null,
                    )
                } else {
                    Ok(Value::Null)
                }
            }
            (IntrospectionTarget::Schema, IntroFieldOp::SchemaDirectives) => {
                let Some(child_set) = cf.child_plan else {
                    return Err(NullBubble);
                };
                exec_intro_list(
                    ctx,
                    plan,
                    child_set,
                    cf.is_non_null,
                    field_path,
                    ctx.schema.directives().len(),
                    ctx.schema
                        .directives()
                        .values()
                        .map(IntrospectionTarget::Directive),
                )
            }

            // ---- __Type (wrapper TypeRef: LIST / NON_NULL) ----
            (IntrospectionTarget::TypeRef(ty), IntroFieldOp::TypeKind) => match ty {
                TypeRef::List(_) => Ok(Value::Enum("LIST".to_owned())),
                TypeRef::NonNull(_) => Ok(Value::Enum("NON_NULL".to_owned())),
                TypeRef::Named(_) => Ok(Value::Null),
            },
            (IntrospectionTarget::TypeRef(ty), IntroFieldOp::TypeOfType) => {
                if let (TypeRef::List(inner) | TypeRef::NonNull(inner), Some(child_set)) =
                    (ty, cf.child_plan)
                    && let Some(next) = IntrospectionTarget::from_type_ref(ctx.schema, inner)
                {
                    finish_intro_child(
                        execute_introspection_plan_node(ctx, plan, child_set, next, field_path),
                        cf.is_non_null,
                    )
                } else {
                    Ok(Value::Null)
                }
            }

            // ---- __Type (NamedType) ----
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeKind) => {
                Ok(Value::Enum(ty.kind_name().to_owned()))
            }
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeName) => {
                Ok(Value::String(ty.name().to_owned()))
            }
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeDescription) => Ok(ty
                .description()
                .map_or(Value::Null, |d| Value::String(d.to_owned()))),
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeSpecifiedByUrl) => {
                Ok(match ty {
                    TypeDef::Scalar(s) => s
                        .specified_by_url
                        .as_ref()
                        .map_or(Value::Null, |u| Value::String(u.clone())),
                    _ => Value::Null,
                })
            }
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeIsOneOf) => Ok(match ty {
                TypeDef::InputObject(io) => Value::Boolean(io.is_one_of),
                _ => Value::Null,
            }),
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeFields) => {
                match (ty, cf.child_plan) {
                    (TypeDef::Object(o), Some(child_set)) => {
                        let cap = if include_deprecated {
                            o.fields.len()
                        } else {
                            o.fields
                                .values()
                                .filter(|f| f.deprecation.is_none())
                                .count()
                        };
                        exec_intro_list(
                            ctx,
                            plan,
                            child_set,
                            cf.is_non_null,
                            field_path,
                            cap,
                            o.fields
                                .values()
                                .filter(|f| include_deprecated || f.deprecation.is_none())
                                .map(IntrospectionTarget::Field),
                        )
                    }
                    (TypeDef::Interface(i), Some(child_set)) => {
                        let cap = if include_deprecated {
                            i.fields.len()
                        } else {
                            i.fields
                                .values()
                                .filter(|f| f.deprecation.is_none())
                                .count()
                        };
                        exec_intro_list(
                            ctx,
                            plan,
                            child_set,
                            cf.is_non_null,
                            field_path,
                            cap,
                            i.fields
                                .values()
                                .filter(|f| include_deprecated || f.deprecation.is_none())
                                .map(IntrospectionTarget::Field),
                        )
                    }
                    _ => Ok(Value::Null),
                }
            }
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeInterfaces) => {
                match (ty, cf.child_plan) {
                    (TypeDef::Object(o), Some(child_set)) => exec_intro_list(
                        ctx,
                        plan,
                        child_set,
                        cf.is_non_null,
                        field_path,
                        o.interfaces.len(),
                        o.interfaces
                            .iter()
                            .filter_map(|n| ctx.schema.get_type(n))
                            .map(IntrospectionTarget::NamedType),
                    ),
                    (TypeDef::Interface(i), Some(child_set)) => exec_intro_list(
                        ctx,
                        plan,
                        child_set,
                        cf.is_non_null,
                        field_path,
                        i.interfaces.len(),
                        i.interfaces
                            .iter()
                            .filter_map(|n| ctx.schema.get_type(n))
                            .map(IntrospectionTarget::NamedType),
                    ),
                    _ => Ok(Value::Null),
                }
            }
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypePossibleTypes) => {
                if ty.is_abstract_type()
                    && let Some(child_set) = cf.child_plan
                {
                    let pts = ctx.schema.possible_types(ty.name());
                    exec_intro_list(
                        ctx,
                        plan,
                        child_set,
                        cf.is_non_null,
                        field_path,
                        pts.len(),
                        pts.iter()
                            .filter_map(|n| ctx.schema.get_type(n))
                            .map(IntrospectionTarget::NamedType),
                    )
                } else {
                    Ok(Value::Null)
                }
            }
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeEnumValues) => {
                if let (TypeDef::Enum(e), Some(child_set)) = (ty, cf.child_plan) {
                    let cap = if include_deprecated {
                        e.values.len()
                    } else {
                        e.values
                            .values()
                            .filter(|v| v.deprecation.is_none())
                            .count()
                    };
                    exec_intro_list(
                        ctx,
                        plan,
                        child_set,
                        cf.is_non_null,
                        field_path,
                        cap,
                        e.values
                            .values()
                            .filter(|v| include_deprecated || v.deprecation.is_none())
                            .map(IntrospectionTarget::EnumValue),
                    )
                } else {
                    Ok(Value::Null)
                }
            }
            (IntrospectionTarget::NamedType(ty), IntroFieldOp::TypeInputFields) => {
                if let (TypeDef::InputObject(io), Some(child_set)) = (ty, cf.child_plan) {
                    let cap = if include_deprecated {
                        io.fields.len()
                    } else {
                        io.fields
                            .values()
                            .filter(|f| f.deprecation.is_none())
                            .count()
                    };
                    exec_intro_list(
                        ctx,
                        plan,
                        child_set,
                        cf.is_non_null,
                        field_path,
                        cap,
                        io.fields
                            .values()
                            .filter(|f| include_deprecated || f.deprecation.is_none())
                            .map(IntrospectionTarget::InputValue),
                    )
                } else {
                    Ok(Value::Null)
                }
            }

            // ---- __Field ----
            (IntrospectionTarget::Field(def), IntroFieldOp::FieldName) => {
                Ok(Value::String(def.name.clone()))
            }
            (IntrospectionTarget::Field(def), IntroFieldOp::FieldDescription) => Ok(def
                .description
                .as_ref()
                .map_or(Value::Null, |d| Value::String(d.clone()))),
            (IntrospectionTarget::Field(def), IntroFieldOp::FieldArgs) => {
                let Some(child_set) = cf.child_plan else {
                    return Err(NullBubble);
                };
                if def.arguments.is_empty() {
                    Ok(Value::List(Vec::new()))
                } else {
                    let cap = if include_deprecated {
                        def.arguments.len()
                    } else {
                        def.arguments
                            .values()
                            .filter(|a| a.deprecation.is_none())
                            .count()
                    };
                    exec_intro_list(
                        ctx,
                        plan,
                        child_set,
                        cf.is_non_null,
                        field_path,
                        cap,
                        def.arguments
                            .values()
                            .filter(|a| include_deprecated || a.deprecation.is_none())
                            .map(IntrospectionTarget::InputValue),
                    )
                }
            }
            (IntrospectionTarget::Field(def), IntroFieldOp::FieldType) => {
                if let (Some(next), Some(child_set)) = (
                    IntrospectionTarget::from_type_ref(ctx.schema, &def.ty),
                    cf.child_plan,
                ) {
                    finish_intro_child(
                        execute_introspection_plan_node(ctx, plan, child_set, next, field_path),
                        cf.is_non_null,
                    )
                } else {
                    Ok(Value::Null)
                }
            }
            (IntrospectionTarget::Field(def), IntroFieldOp::FieldIsDeprecated) => {
                Ok(Value::Boolean(def.deprecation.is_some()))
            }
            (IntrospectionTarget::Field(def), IntroFieldOp::FieldDeprecationReason) => Ok(def
                .deprecation
                .as_ref()
                .and_then(|d| d.reason.as_ref())
                .map_or(Value::Null, |r| Value::String(r.clone()))),

            // ---- __InputValue ----
            (IntrospectionTarget::InputValue(def), IntroFieldOp::InputValueName) => {
                Ok(Value::String(def.name.clone()))
            }
            (IntrospectionTarget::InputValue(def), IntroFieldOp::InputValueDescription) => Ok(def
                .description
                .as_ref()
                .map_or(Value::Null, |d| Value::String(d.clone()))),
            (IntrospectionTarget::InputValue(def), IntroFieldOp::InputValueType) => {
                if let (Some(next), Some(child_set)) = (
                    IntrospectionTarget::from_type_ref(ctx.schema, &def.ty),
                    cf.child_plan,
                ) {
                    finish_intro_child(
                        execute_introspection_plan_node(ctx, plan, child_set, next, field_path),
                        cf.is_non_null,
                    )
                } else {
                    Ok(Value::Null)
                }
            }
            (IntrospectionTarget::InputValue(def), IntroFieldOp::InputValueDefaultValue) => {
                Ok(format_input_default_value(def))
            }
            (IntrospectionTarget::InputValue(def), IntroFieldOp::InputValueIsDeprecated) => {
                Ok(Value::Boolean(def.deprecation.is_some()))
            }
            (IntrospectionTarget::InputValue(def), IntroFieldOp::InputValueDeprecationReason) => {
                Ok(def
                    .deprecation
                    .as_ref()
                    .and_then(|d| d.reason.as_ref())
                    .map_or(Value::Null, |r| Value::String(r.clone())))
            }

            // ---- __EnumValue ----
            (IntrospectionTarget::EnumValue(def), IntroFieldOp::EnumValueName) => {
                Ok(Value::String(def.name.clone()))
            }
            (IntrospectionTarget::EnumValue(def), IntroFieldOp::EnumValueDescription) => Ok(def
                .description
                .as_ref()
                .map_or(Value::Null, |d| Value::String(d.clone()))),
            (IntrospectionTarget::EnumValue(def), IntroFieldOp::EnumValueIsDeprecated) => {
                Ok(Value::Boolean(def.deprecation.is_some()))
            }
            (IntrospectionTarget::EnumValue(def), IntroFieldOp::EnumValueDeprecationReason) => {
                Ok(def
                    .deprecation
                    .as_ref()
                    .and_then(|d| d.reason.as_ref())
                    .map_or(Value::Null, |r| Value::String(r.clone())))
            }

            // ---- __Directive ----
            (IntrospectionTarget::Directive(def), IntroFieldOp::DirectiveName) => {
                Ok(Value::String(def.name.clone()))
            }
            (IntrospectionTarget::Directive(def), IntroFieldOp::DirectiveDescription) => Ok(def
                .description
                .as_ref()
                .map_or(Value::Null, |d| Value::String(d.clone()))),
            (IntrospectionTarget::Directive(def), IntroFieldOp::DirectiveIsRepeatable) => {
                Ok(Value::Boolean(def.is_repeatable))
            }
            (IntrospectionTarget::Directive(def), IntroFieldOp::DirectiveLocations) => {
                Ok(Value::List(
                    def.locations
                        .iter()
                        .map(|loc| Value::Enum(loc.as_str().to_owned()))
                        .collect(),
                ))
            }
            (IntrospectionTarget::Directive(def), IntroFieldOp::DirectiveArgs) => {
                let Some(child_set) = cf.child_plan else {
                    return Err(NullBubble);
                };
                if def.arguments.is_empty() {
                    Ok(Value::List(Vec::new()))
                } else {
                    let cap = if include_deprecated {
                        def.arguments.len()
                    } else {
                        def.arguments
                            .values()
                            .filter(|a| a.deprecation.is_none())
                            .count()
                    };
                    exec_intro_list(
                        ctx,
                        plan,
                        child_set,
                        cf.is_non_null,
                        field_path,
                        cap,
                        def.arguments
                            .values()
                            .filter(|a| include_deprecated || a.deprecation.is_none())
                            .map(IntrospectionTarget::InputValue),
                    )
                }
            }

            _ => Ok(Value::Null),
        };

        match field_res {
            Ok(val) => {
                if val.is_null() && cf.is_non_null {
                    let parent_type_name = match target {
                        IntrospectionTarget::Schema => "__Schema",
                        IntrospectionTarget::NamedType(_) | IntrospectionTarget::TypeRef(_) => {
                            "__Type"
                        }
                        IntrospectionTarget::Field(_) => "__Field",
                        IntrospectionTarget::InputValue(_) => "__InputValue",
                        IntrospectionTarget::EnumValue(_) => "__EnumValue",
                        IntrospectionTarget::Directive(_) => "__Directive",
                    };
                    push_non_null_error(
                        ctx,
                        parent_type_name,
                        cf.field_name,
                        cf.span,
                        field_path.to_vec(),
                    );
                    bubbled = true;
                } else {
                    entries.push((cf.response_name.to_owned(), val));
                }
            }
            Err(NullBubble) => bubbled = true,
        }
    }

    if bubbled {
        Err(NullBubble)
    } else {
        Ok(Value::Object(OrderedMap::from_unique_entries(entries)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_direct_json_matches_to_value_json() {
        let mut extensions = OrderedMap::new();
        extensions.insert(
            "traceId".to_owned(),
            Value::String("abc\n\t\"\\\u{0007}".to_owned()),
        );
        extensions.insert("neg".to_owned(), Value::Int(-42));
        extensions.insert("zero".to_owned(), Value::Int(0));
        extensions.insert("min".to_owned(), Value::Int(i64::MIN));

        let err = GraphQLError::new("boom \"quoted\"\nline2")
            .with_location(ErrorLocation::new(3, 17))
            .with_path(vec![
                PathSegment::Field("items".to_owned()),
                PathSegment::Index(2),
                PathSegment::Field("name".to_owned()),
            ])
            .with_extension("code", Value::String("INTERNAL".to_owned()));

        let resp = ExecutionResponse {
            data: Some(Value::object([
                ("ok", Value::Boolean(true)),
                ("empty", Value::Null),
                (
                    "nums",
                    Value::List(vec![Value::Int(0), Value::Int(-1), Value::Int(123_456_789)]),
                ),
            ])),
            errors: vec![err],
            extensions,
        };

        assert_eq!(resp.to_json_string(), resp.to_value().to_json_string());
    }
}
