//! GraphQL execution engine (Section 6 of the GraphQL specification):
//! field collection, variable & argument coercion, parallel query & serial
//! mutation execution, async resolvers, null propagation, error paths,
//! introspection, instrumentation, and executor-driven `DataLoader` dispatch.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use artemis_parser as ast;

use crate::coerce::{coerce_argument_values, coerce_variable_values, serialize_leaf_value};
use crate::dispatch::{BatchDispatcher, DispatchDriver, JoinAll};
use crate::error::{ErrorLocation, GraphQLError, PathSegment};
use crate::instrumentation::{ExecutionInfo, FieldInstrumentationContext, Instrumentation};
use crate::introspection::resolve_introspection_field;
use crate::map::OrderedMap;
use crate::resolver::{
    BoxFuture, RequestData, ResolveContext, ResolveFuture, ResolverRegistry,
    default_field_resolver, default_type_resolver,
};
use crate::types::{ObjectType, Schema, TypeDef, TypeRef};
use crate::validation::validate_with_source;
use crate::value::Value;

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
            obj.insert(
                "errors".to_owned(),
                Value::List(self.errors.iter().map(GraphQLError::to_value).collect()),
            );
        }
        if let Some(data) = &self.data {
            obj.insert("data".to_owned(), data.clone());
        }
        if !self.extensions.is_empty() {
            obj.insert(
                "extensions".to_owned(),
                Value::Object(self.extensions.clone()),
            );
        }
        Value::Object(obj)
    }

    /// Render this response as compact JSON text.
    pub fn to_json_string(&self) -> String {
        self.to_value().to_json_string()
    }
}

/// Internal sentinel indicating a non-null error bubbled up from a child.
struct NullBubble;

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
    errors: Mutex<Vec<GraphQLError>>,
}

impl ExecCtx<'_> {
    fn push_error(&self, err: GraphQLError) {
        self.errors
            .lock()
            .expect("execution error mutex poisoned")
            .push(err);
    }

    fn location(&self, span: ast::Span) -> Option<ErrorLocation> {
        self.source.map(|s| ErrorLocation::from_span(s, span))
    }

    fn get_field_resolver(
        &self,
        type_name: &str,
        field_name: &str,
    ) -> Option<&Arc<dyn crate::resolver::FieldResolver>> {
        if let Some(req_reg) = self.request_resolvers
            && let Some(r) = req_reg.get_field(type_name, field_name)
        {
            return Some(r);
        }
        self.schema.resolvers().get_field(type_name, field_name)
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

    // 2. Select operation & index fragments.
    let mut fragments: HashMap<String, &ast::FragmentDefinition> = HashMap::new();
    let mut operations: Vec<&ast::OperationDefinition> = Vec::new();
    for def in &document.definitions {
        match def {
            ast::Definition::Operation(op) => operations.push(op),
            ast::Definition::Fragment(frag) => {
                fragments.insert(frag.name.value.clone(), frag);
            }
            _ => {}
        }
    }

    let operation = match select_operation(&operations, request.operation_name.as_deref()) {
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
    let variables = match coerce_variable_values(schema, operation, &request.variables, source) {
        Ok(vars) => vars,
        Err(errs) => return ExecutionResponse::from_errors(errs),
    };

    let exec_info = ExecutionInfo {
        schema,
        document,
        operation_name: request.operation_name.as_deref(),
        operation_type: operation.operation_type,
    };

    if has_inst {
        for inst in &request.instrumentations {
            inst.on_execute_start(&exec_info);
        }
    }

    let ctx = ExecCtx {
        schema,
        source,
        operation,
        fragments,
        variables,
        data: &request.data,
        request_resolvers: request.resolvers.as_deref(),
        instrumentations: &request.instrumentations,
        errors: Mutex::new(Vec::new()),
    };

    // 4. Execute root selection set (serial for mutations, concurrent for queries).
    let serial = operation.operation_type == ast::OperationType::Mutation;
    let exec_fut = execute_selection_set(
        &ctx,
        root_type,
        &request.root_value,
        &[&operation.selection_set],
        Vec::new(),
        serial,
    );

    let data_result = if let Some(dispatcher) = &request.dispatcher {
        DispatchDriver::new(exec_fut, Arc::clone(dispatcher)).await
    } else {
        exec_fut.await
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

    if has_inst {
        for inst in &request.instrumentations {
            inst.on_execute_end(&exec_info, &mut response);
        }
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
fn should_include_node(ctx: &ExecCtx<'_>, directives: &[ast::Directive]) -> bool {
    for dir in directives {
        let name = dir.name.as_str();
        if name == "skip"
            && let Some(skip_def) = ctx.schema.get_directive("skip")
            && let Ok(args) = coerce_argument_values(
                ctx.schema,
                &skip_def.arguments,
                &dir.arguments,
                &ctx.variables,
                ctx.source,
            )
            && args.get("if").and_then(Value::as_bool) == Some(true)
        {
            return false;
        }
        if name == "include"
            && let Some(inc_def) = ctx.schema.get_directive("include")
            && let Ok(args) = coerce_argument_values(
                ctx.schema,
                &inc_def.arguments,
                &dir.arguments,
                &ctx.variables,
                ctx.source,
            )
            && args.get("if").and_then(Value::as_bool) == Some(false)
        {
            return false;
        }
    }
    true
}

/// Determine whether a fragment type condition applies to a concrete `object_type`.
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
    let mut grouped: OrderedMap<&'a str, Vec<&'a ast::Field>> = OrderedMap::new();
    let mut visited_frags: HashSet<&'a str> = HashSet::new();
    for ss in selection_sets {
        collect_fields_inner(
            schema,
            fragments,
            variables,
            object_type,
            ss,
            &mut visited_frags,
            &mut grouped,
        );
    }
    grouped
}

fn should_include_standalone(
    schema: &Schema,
    variables: &OrderedMap<String, Value>,
    directives: &[ast::Directive],
) -> bool {
    for dir in directives {
        let name = dir.name.as_str();
        if name == "skip"
            && let Some(skip_def) = schema.get_directive("skip")
            && let Ok(args) =
                coerce_argument_values(schema, &skip_def.arguments, &dir.arguments, variables, None)
            && args.get("if").and_then(Value::as_bool) == Some(true)
        {
            return false;
        }
        if name == "include"
            && let Some(inc_def) = schema.get_directive("include")
            && let Ok(args) =
                coerce_argument_values(schema, &inc_def.arguments, &dir.arguments, variables, None)
            && args.get("if").and_then(Value::as_bool) == Some(false)
        {
            return false;
        }
    }
    true
}

fn collect_fields_inner<'a, S: std::hash::BuildHasher>(
    schema: &Schema,
    fragments: &HashMap<String, &'a ast::FragmentDefinition, S>,
    variables: &OrderedMap<String, Value>,
    object_type: &ObjectType,
    selection_set: &'a ast::SelectionSet,
    visited_frags: &mut HashSet<&'a str>,
    grouped: &mut OrderedMap<&'a str, Vec<&'a ast::Field>>,
) {
    for sel in &selection_set.selections {
        match sel {
            ast::Selection::Field(field) => {
                if !should_include_standalone(schema, variables, &field.directives) {
                    continue;
                }
                let response_name = field
                    .alias
                    .as_ref()
                    .map_or_else(|| field.name.as_str(), ast::Name::as_str);
                if let Some(list) = grouped.get_mut(response_name) {
                    list.push(field);
                } else {
                    grouped.insert(response_name, vec![field]);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                if !should_include_standalone(schema, variables, &inline.directives) {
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
                    object_type,
                    &inline.selection_set,
                    visited_frags,
                    grouped,
                );
            }
            ast::Selection::FragmentSpread(spread) => {
                if !should_include_standalone(schema, variables, &spread.directives) {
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

fn collect_fields_ctx<'a>(
    ctx: &ExecCtx<'a>,
    object_type: &ObjectType,
    selection_sets: &[&'a ast::SelectionSet],
) -> OrderedMap<&'a str, Vec<&'a ast::Field>> {
    let mut grouped: OrderedMap<&'a str, Vec<&'a ast::Field>> = OrderedMap::new();
    let mut visited_frags: HashSet<&'a str> = HashSet::new();
    for ss in selection_sets {
        collect_fields_ctx_inner(ctx, object_type, ss, &mut visited_frags, &mut grouped);
    }
    grouped
}

fn collect_fields_ctx_inner<'a>(
    ctx: &ExecCtx<'a>,
    object_type: &ObjectType,
    selection_set: &'a ast::SelectionSet,
    visited_frags: &mut HashSet<&'a str>,
    grouped: &mut OrderedMap<&'a str, Vec<&'a ast::Field>>,
) {
    for sel in &selection_set.selections {
        match sel {
            ast::Selection::Field(field) => {
                if !should_include_node(ctx, &field.directives) {
                    continue;
                }
                let response_name = field
                    .alias
                    .as_ref()
                    .map_or_else(|| field.name.as_str(), ast::Name::as_str);
                if let Some(list) = grouped.get_mut(response_name) {
                    list.push(field);
                } else {
                    grouped.insert(response_name, vec![field]);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                if !should_include_node(ctx, &inline.directives) {
                    continue;
                }
                if let Some(tc) = &inline.type_condition
                    && !does_fragment_type_apply(ctx.schema, object_type, tc.as_str())
                {
                    continue;
                }
                collect_fields_ctx_inner(
                    ctx,
                    object_type,
                    &inline.selection_set,
                    visited_frags,
                    grouped,
                );
            }
            ast::Selection::FragmentSpread(spread) => {
                if !should_include_node(ctx, &spread.directives) {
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
                    collect_fields_ctx_inner(
                        ctx,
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

fn execute_selection_set<'a>(
    ctx: &'a ExecCtx<'a>,
    object_type: &'a ObjectType,
    parent_value: &'a Value,
    selection_sets: &[&'a ast::SelectionSet],
    path: Vec<PathSegment>,
    serial: bool,
) -> BoxFuture<'a, Result<Value, NullBubble>> {
    let grouped = collect_fields_ctx(ctx, object_type, selection_sets);
    Box::pin(async move {
        if serial || grouped.len() <= 1 {
            let mut result_map = OrderedMap::with_capacity(grouped.len());
            for (response_name, field_nodes) in grouped {
                let mut field_path = path.clone();
                field_path.push(PathSegment::Field(response_name.to_owned()));
                let val = execute_field(
                    ctx,
                    object_type,
                    parent_value,
                    response_name,
                    field_nodes,
                    field_path,
                )
                .await?;
                if let Some(val) = val {
                    result_map.insert(response_name.to_owned(), val);
                }
            }
            return Ok(Value::Object(result_map));
        }

        // Parallel execution for queries and nested selection sets.
        let mut names: Vec<&'a str> = Vec::with_capacity(grouped.len());
        let mut futs: Vec<BoxFuture<'a, Result<Option<Value>, NullBubble>>> =
            Vec::with_capacity(grouped.len());

        for (response_name, field_nodes) in grouped {
            names.push(response_name);
            let mut field_path = path.clone();
            field_path.push(PathSegment::Field(response_name.to_owned()));
            futs.push(Box::pin(execute_field(
                ctx,
                object_type,
                parent_value,
                response_name,
                field_nodes,
                field_path,
            )));
        }

        let results = JoinAll::new(futs).await;
        let mut result_map = OrderedMap::with_capacity(names.len());
        let mut bubbled = false;
        for (name, res) in names.into_iter().zip(results) {
            match res {
                Ok(Some(val)) => {
                    result_map.insert(name.to_owned(), val);
                }
                Ok(None) => {}
                Err(NullBubble) => {
                    bubbled = true;
                }
            }
        }
        if bubbled {
            Err(NullBubble)
        } else {
            Ok(Value::Object(result_map))
        }
    })
}

#[allow(clippy::too_many_lines)]
async fn execute_field<'a>(
    ctx: &'a ExecCtx<'a>,
    parent_type: &'a ObjectType,
    parent_value: &'a Value,
    response_name: &'a str,
    field_nodes: Vec<&'a ast::Field>,
    path: Vec<PathSegment>,
) -> Result<Option<Value>, NullBubble> {
    let field_node = field_nodes[0];
    let field_name = field_node.name.as_str();

    let Some(field_def_ref) = ctx.schema.get_field_def(&parent_type.name, field_name) else {
        // Unvalidated query selecting unknown field: omit it from the response
        // (GraphQL spec Section 6.3 `ExecuteSelectionSet`).
        return Ok(None);
    };
    let field_def = field_def_ref.as_def();

    // Coerce arguments.
    let arguments = match coerce_argument_values(
        ctx.schema,
        &field_def.arguments,
        &field_node.arguments,
        &ctx.variables,
        ctx.source,
    ) {
        Ok(args) => args,
        Err(mut err) => {
            err.path = path;
            if err.locations.is_empty()
                && let Some(loc) = ctx.location(field_node.span)
            {
                err.locations.push(loc);
            }
            ctx.push_error(*err);
            return if field_def.ty.is_non_null() {
                Err(NullBubble)
            } else {
                Ok(Some(Value::Null))
            };
        }
    };

    // Instrumentation: field start.
    let has_inst = !ctx.instrumentations.is_empty();
    let inst_states = if has_inst {
        let inst_ctx = FieldInstrumentationContext {
            parent_type,
            field_def,
            response_name,
            path: &path,
        };
        let mut states = Vec::with_capacity(ctx.instrumentations.len());
        for inst in ctx.instrumentations {
            states.push(inst.on_field_start(&inst_ctx));
        }
        Some(states)
    } else {
        None
    };

    // Resolve value (introspection -> custom resolver -> default property resolver).
    let resolved = if let Some(intro_val) = resolve_introspection_field(
        ctx.schema,
        &parent_type.name,
        field_name,
        parent_value,
        &arguments,
    ) {
        Ok(intro_val)
    } else if let Some(resolver) = ctx.get_field_resolver(&parent_type.name, field_name) {
        let rctx = ResolveContext {
            schema: ctx.schema,
            parent: parent_value,
            parent_type,
            field_def,
            field_node,
            field_nodes: &field_nodes,
            arguments: &arguments,
            variables: &ctx.variables,
            path: &path,
            data: ctx.data,
            operation: ctx.operation,
            fragments: &ctx.fragments,
        };
        match resolver.resolve(rctx) {
            ResolveFuture::Ready(res) => res,
            ResolveFuture::Pending(fut) => fut.await,
        }
    } else {
        default_field_resolver(parent_value, field_name)
    };

    match resolved {
        Err(field_err) => {
            let gql_err = field_err.into_graphql_error(ctx.location(field_node.span), path.clone());
            if let Some(states) = inst_states {
                let inst_ctx = FieldInstrumentationContext {
                    parent_type,
                    field_def,
                    response_name,
                    path: &path,
                };
                for (inst, state) in ctx.instrumentations.iter().zip(states) {
                    inst.on_field_end(&inst_ctx, state, Err(&gql_err));
                }
            }
            ctx.push_error(gql_err);
            if field_def.ty.is_non_null() {
                Err(NullBubble)
            } else {
                Ok(Some(Value::Null))
            }
        }
        Ok(raw_value) => {
            if let Some(states) = inst_states {
                let inst_ctx = FieldInstrumentationContext {
                    parent_type,
                    field_def,
                    response_name,
                    path: &path,
                };
                for (inst, state) in ctx.instrumentations.iter().zip(states) {
                    inst.on_field_end(&inst_ctx, state, Ok(&raw_value));
                }
            }
            complete_value(
                ctx,
                &field_def.ty,
                &parent_type.name,
                field_name,
                &field_nodes,
                path,
                raw_value,
            )
            .await
            .map(Some)
        }
    }
}

/// GraphQL spec Section 6.4.3 `CompleteValue`.
fn complete_value<'a>(
    ctx: &'a ExecCtx<'a>,
    return_type: &'a TypeRef,
    parent_type_name: &'a str,
    field_name: &'a str,
    field_nodes: &'a [&'a ast::Field],
    path: Vec<PathSegment>,
    result: Value,
) -> BoxFuture<'a, Result<Value, NullBubble>> {
    Box::pin(async move {
        if let TypeRef::NonNull(inner) = return_type {
            if result.is_null() {
                let mut err = GraphQLError::new(format!(
                    "Cannot return null for non-nullable field {parent_type_name}.{field_name}."
                ))
                .with_path(path);
                if let Some(loc) = ctx.location(field_nodes[0].span) {
                    err = err.with_location(loc);
                }
                ctx.push_error(err);
                return Err(NullBubble);
            }
            return complete_non_null_value(
                ctx,
                inner,
                parent_type_name,
                field_name,
                field_nodes,
                path,
                result,
            )
            .await;
        }

        if result.is_null() {
            return Ok(Value::Null);
        }

        match complete_non_null_value(
            ctx,
            return_type,
            parent_type_name,
            field_name,
            field_nodes,
            path,
            result,
        )
        .await
        {
            Ok(val) => Ok(val),
            Err(NullBubble) => Ok(Value::Null),
        }
    })
}

/// Complete a known-non-null runtime `result` against a nullable `List` or `Named`
/// type. Returns `Err(NullBubble)` when an error occurs (already recorded in `ctx`)
/// or when a non-null child bubbles up, allowing [`complete_value`] to either
/// absorb it as `Value::Null` (for nullable types) or bubble it further (for
/// `NonNull` types) without emitting duplicate errors.
#[allow(clippy::too_many_lines)]
fn complete_non_null_value<'a>(
    ctx: &'a ExecCtx<'a>,
    return_type: &'a TypeRef,
    parent_type_name: &'a str,
    field_name: &'a str,
    field_nodes: &'a [&'a ast::Field],
    path: Vec<PathSegment>,
    result: Value,
) -> BoxFuture<'a, Result<Value, NullBubble>> {
    Box::pin(async move {
        match return_type {
            TypeRef::NonNull(inner) => {
                complete_non_null_value(
                    ctx,
                    inner,
                    parent_type_name,
                    field_name,
                    field_nodes,
                    path,
                    result,
                )
                .await
            }
            TypeRef::List(inner) => {
                let Value::List(items) = result else {
                    let mut err = GraphQLError::new(format!(
                        "Expected Iterable, but did not find one for field \"{parent_type_name}.{field_name}\"."
                    ))
                    .with_path(path);
                    if let Some(loc) = ctx.location(field_nodes[0].span) {
                        err = err.with_location(loc);
                    }
                    ctx.push_error(err);
                    return Err(NullBubble);
                };

                if items.is_empty() {
                    return Ok(Value::List(Vec::new()));
                }

                // Complete all list elements concurrently so DataLoaders batch across items.
                let mut futs: Vec<BoxFuture<'a, Result<Value, NullBubble>>> =
                    Vec::with_capacity(items.len());
                for (idx, item) in items.into_iter().enumerate() {
                    let mut item_path = path.clone();
                    item_path.push(PathSegment::Index(idx));
                    futs.push(complete_value(
                        ctx,
                        inner,
                        parent_type_name,
                        field_name,
                        field_nodes,
                        item_path,
                        item,
                    ));
                }

                let completed_items = JoinAll::new(futs).await;
                let mut out = Vec::with_capacity(completed_items.len());
                let mut bubbled = false;
                for res in completed_items {
                    match res {
                        Ok(val) => out.push(val),
                        Err(NullBubble) => bubbled = true,
                    }
                }
                if bubbled {
                    Err(NullBubble)
                } else {
                    Ok(Value::List(out))
                }
            }
            TypeRef::Named(type_name) => {
                let Some(type_def) = ctx.schema.get_type(type_name) else {
                    return Ok(Value::Null);
                };
                match type_def {
                    TypeDef::Scalar(_) | TypeDef::Enum(_) => {
                        match serialize_leaf_value(type_def, &result) {
                            Ok(serialized) => Ok(serialized),
                            Err(err) => {
                                let gql_err =
                                    err.into_graphql_error(ctx.location(field_nodes[0].span), path);
                                ctx.push_error(gql_err);
                                Err(NullBubble)
                            }
                        }
                    }
                    TypeDef::Object(obj_ty) => {
                        let sub_sets: Vec<&ast::SelectionSet> = field_nodes
                            .iter()
                            .filter_map(|f| f.selection_set.as_ref())
                            .collect();
                        execute_selection_set(ctx, obj_ty, &result, &sub_sets, path, false).await
                    }
                    TypeDef::Interface(_) | TypeDef::Union(_) => {
                        let Some(concrete_name) = ctx.resolve_abstract_type(type_name, &result)
                        else {
                            let mut err = GraphQLError::new(format!(
                                "Abstract type \"{type_name}\" must resolve to an Object type at runtime for field \"{parent_type_name}.{field_name}\"."
                            ))
                            .with_path(path);
                            if let Some(loc) = ctx.location(field_nodes[0].span) {
                                err = err.with_location(loc);
                            }
                            ctx.push_error(err);
                            return Err(NullBubble);
                        };

                        if !ctx.schema.is_possible_type(type_name, &concrete_name) {
                            let mut err = GraphQLError::new(format!(
                                "Runtime Object type \"{concrete_name}\" is not a possible type for \"{type_name}\"."
                            ))
                            .with_path(path);
                            if let Some(loc) = ctx.location(field_nodes[0].span) {
                                err = err.with_location(loc);
                            }
                            ctx.push_error(err);
                            return Err(NullBubble);
                        }

                        let Some(concrete_obj) = ctx
                            .schema
                            .get_type(&concrete_name)
                            .and_then(TypeDef::as_object)
                        else {
                            return Ok(Value::Null);
                        };

                        let sub_sets: Vec<&ast::SelectionSet> = field_nodes
                            .iter()
                            .filter_map(|f| f.selection_set.as_ref())
                            .collect();
                        execute_selection_set(ctx, concrete_obj, &result, &sub_sets, path, false)
                            .await
                    }
                    TypeDef::InputObject(_) => Ok(Value::Null),
                }
            }
        }
    })
}
