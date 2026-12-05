//! SDL and programmatic [`Schema`] construction plus GraphQL specification
//! schema validation (`validate_schema`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use artemis_parser as ast;

use crate::coerce::{
    coerce_ast_value, coerce_ast_value_with_default_resolver, coerce_input_value,
    coerce_input_value_with_default_resolver,
};
use crate::error::{GraphQLError, SchemaError};
use crate::introspection::introspection_types;
use crate::map::OrderedMap;
use crate::resolver::{FieldResolver, ResolverRegistry, TypeResolver};
use crate::types::{
    AppliedDirective, Deprecation, DirectiveDef, EnumType, EnumValueDef, FieldDef, InputObjectType,
    InputValueDef, InterfaceType, ObjectType, ScalarCoercer, ScalarType, Schema, TypeDef, TypeRef,
    UnionType, builtin_directive_defs, builtin_scalar_defs, is_builtin_scalar,
    is_introspection_type,
};
use crate::value::Value;

/// Build and validate a [`Schema`] from a GraphQL SDL source string.
pub fn build_schema_from_sdl(sdl: &str) -> Result<Schema, SchemaError> {
    let doc = ast::parse_type_system(sdl).into_result().map_err(|errs| {
        SchemaError::new(errs.iter().map(GraphQLError::from_parse_error).collect())
    })?;
    SchemaBuilder::new().add_ast_owned(doc).build()
}

/// Build and validate a [`Schema`] from a parsed [`ast::Document`].
pub fn build_schema_from_ast(document: &ast::Document) -> Result<Schema, SchemaError> {
    SchemaBuilder::new().add_ast(document).build()
}

/// Programmatic and SDL-driven builder for constructing a validated [`Schema`].
#[derive(Default)]
pub struct SchemaBuilder {
    sdl_docs: Vec<ast::Document>,
    parse_errors: Vec<GraphQLError>,
    description: Option<String>,
    query_type: Option<String>,
    mutation_type: Option<String>,
    subscription_type: Option<String>,
    programmatic_types: Vec<TypeDef>,
    programmatic_directives: Vec<DirectiveDef>,
    scalar_coercers: HashMap<String, Arc<dyn ScalarCoercer>>,
    resolvers: ResolverRegistry,
}

impl SchemaBuilder {
    /// Create an empty `SchemaBuilder`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a GraphQL SDL document string (may be called multiple times for multi-file schemas).
    pub fn add_sdl(mut self, sdl: &str) -> Self {
        match ast::parse_type_system(sdl).into_result() {
            Ok(doc) => self.sdl_docs.push(doc),
            Err(errs) => {
                self.parse_errors
                    .extend(errs.iter().map(GraphQLError::from_parse_error));
            }
        }
        self
    }

    /// Add an already-parsed [`ast::Document`] containing type system definitions/extensions.
    pub fn add_ast(mut self, doc: &ast::Document) -> Self {
        self.sdl_docs.push(doc.clone());
        self
    }

    fn add_ast_owned(mut self, doc: ast::Document) -> Self {
        self.sdl_docs.push(doc);
        self
    }

    /// Set the schema description programmatically.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set the root query object type name programmatically.
    pub fn query_type(mut self, name: impl Into<String>) -> Self {
        self.query_type = Some(name.into());
        self
    }

    /// Set the root mutation object type name programmatically.
    pub fn mutation_type(mut self, name: impl Into<String>) -> Self {
        self.mutation_type = Some(name.into());
        self
    }

    /// Set the root subscription object type name programmatically.
    pub fn subscription_type(mut self, name: impl Into<String>) -> Self {
        self.subscription_type = Some(name.into());
        self
    }

    /// Add a type definition programmatically.
    pub fn add_type(mut self, type_def: TypeDef) -> Self {
        self.programmatic_types.push(type_def);
        self
    }

    /// Add a directive definition programmatically.
    pub fn add_directive(mut self, directive: DirectiveDef) -> Self {
        self.programmatic_directives.push(directive);
        self
    }

    /// Register a custom [`ScalarCoercer`] for the named scalar type.
    pub fn scalar_coercer(
        mut self,
        scalar_name: impl Into<String>,
        coercer: impl ScalarCoercer + 'static,
    ) -> Self {
        self.scalar_coercers
            .insert(scalar_name.into(), Arc::new(coercer));
        self
    }

    /// Register a [`FieldResolver`] for `type_name.field_name`.
    pub fn field_resolver(
        mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: impl FieldResolver + 'static,
    ) -> Self {
        self.resolvers
            .register_field(type_name, field_name, resolver);
        self
    }

    /// Register a synchronous field resolver closure for `type_name.field_name`.
    pub fn sync_resolver<F>(
        mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(crate::resolver::ResolveContext<'_>) -> Result<Value, crate::error::FieldError>
            + Send
            + Sync
            + 'static,
    {
        self.resolvers.register_sync(type_name, field_name, f);
        self
    }

    /// Register an async field resolver closure for `type_name.field_name`.
    pub fn async_resolver<F, Fut>(
        mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(crate::resolver::ResolveContext<'_>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Value, crate::error::FieldError>> + Send + 'static,
    {
        self.resolvers.register_async(type_name, field_name, f);
        self
    }

    /// Register a [`TypeResolver`] for an abstract type (interface or union).
    pub fn type_resolver(
        mut self,
        abstract_type: impl Into<String>,
        resolver: impl TypeResolver + 'static,
    ) -> Self {
        self.resolvers
            .register_type_resolver(abstract_type, resolver);
        self
    }

    /// Attach a pre-populated [`ResolverRegistry`].
    pub fn resolvers(mut self, resolvers: ResolverRegistry) -> Self {
        self.resolvers = resolvers;
        self
    }

    /// Assemble and validate the [`Schema`].
    #[allow(clippy::too_many_lines)]
    pub fn build(self) -> Result<Schema, SchemaError> {
        let mut errors = self.parse_errors;
        if !errors.is_empty() {
            return Err(SchemaError::new(errors));
        }

        let mut description = self.description;
        let mut explicit_schema_def = false;
        let mut query_type = self.query_type;
        let mut mutation_type = self.mutation_type;
        let mut subscription_type = self.subscription_type;
        let mut schema_directives: Vec<AppliedDirective> = Vec::new();
        let mut raw_schema_ast_directives: Vec<ast::Directive> = Vec::new();

        let estimated_defs: usize = self
            .sdl_docs
            .iter()
            .map(|d| d.definitions.len())
            .sum::<usize>()
            + self.programmatic_types.len()
            + 13;
        let mut types: OrderedMap<String, TypeDef> = OrderedMap::with_capacity(estimated_defs);
        let mut directives: OrderedMap<String, DirectiveDef> = OrderedMap::with_capacity(8);

        // Keep AST directives and raw locations for schema directive validation.
        let mut type_extensions: Vec<ast::TypeExtension> = Vec::new();
        let mut schema_extensions: Vec<ast::SchemaExtension> = Vec::new();

        // Collect all SDL definitions by moving out of owned AST nodes (deferring extensions until base types exist).
        for doc in self.sdl_docs {
            for def in doc.definitions {
                match def {
                    ast::Definition::Operation(_) | ast::Definition::Fragment(_) => {
                        errors.push(GraphQLError::new(
                            "Executable definitions are not allowed in a GraphQL schema document.",
                        ));
                    }
                    ast::Definition::Schema(sd) => {
                        if explicit_schema_def {
                            errors.push(GraphQLError::new(
                                "Must provide only one schema definition.",
                            ));
                            continue;
                        }
                        explicit_schema_def = true;
                        if let Some(d) = sd.description {
                            description = Some(String::from(d.value));
                        }
                        for dir in sd.directives {
                            schema_directives.push(convert_applied_directive(&dir));
                            raw_schema_ast_directives.push(dir);
                        }
                        for root in sd.root_operation_types {
                            apply_root_op_owned(
                                root,
                                &mut query_type,
                                &mut mutation_type,
                                &mut subscription_type,
                                &mut errors,
                            );
                        }
                    }
                    ast::Definition::SchemaExtension(ext) => {
                        schema_extensions.push(ext);
                    }
                    ast::Definition::Type(td) => {
                        let name = td.name().as_str();
                        if types.contains_key(name) {
                            errors.push(GraphQLError::new(format!(
                                "There can be only one type named \"{name}\"."
                            )));
                            continue;
                        }
                        if is_introspection_type(name) || name.starts_with("__") {
                            errors.push(GraphQLError::new(format!(
                                "Name \"{name}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                            )));
                        }
                        let converted = convert_type_def_owned(td, &mut errors);
                        let key = converted.name().to_owned();
                        types.push_unique(key, converted);
                    }
                    ast::Definition::TypeExtension(ext) => {
                        type_extensions.push(ext);
                    }
                    ast::Definition::Directive(dd) => {
                        let name = dd.name.as_str();
                        if directives.contains_key(name) {
                            errors.push(GraphQLError::new(format!(
                                "There can be only one directive named \"@{name}\"."
                            )));
                            continue;
                        }
                        if name.starts_with("__") {
                            errors.push(GraphQLError::new(format!(
                                "Directive name \"@{name}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                            )));
                        }
                        let converted = convert_directive_def_owned(dd, &mut errors);
                        let key = converted.name.clone();
                        directives.push_unique(key, converted);
                    }
                    ast::Definition::DirectiveExtension(_) => {}
                }
            }
        }

        // Programmatic types & directives.
        for td in self.programmatic_types {
            let name = td.name();
            if types.contains_key(name) {
                errors.push(GraphQLError::new(format!(
                    "There can be only one type named \"{name}\"."
                )));
                continue;
            }
            if is_introspection_type(name) || name.starts_with("__") {
                errors.push(GraphQLError::new(format!(
                    "Name \"{name}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                )));
                continue;
            }
            let key = td.name().to_owned();
            types.push_unique(key, td);
        }
        for dd in self.programmatic_directives {
            let name = dd.name.as_str();
            if directives.contains_key(name) {
                errors.push(GraphQLError::new(format!(
                    "There can be only one directive named \"@{name}\"."
                )));
                continue;
            }
            if name.starts_with("__") {
                errors.push(GraphQLError::new(format!(
                    "Directive name \"@{name}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                )));
                continue;
            }
            let key = dd.name.clone();
            directives.push_unique(key, dd);
        }

        // Apply schema extensions.
        for ext in schema_extensions {
            for dir in ext.directives {
                schema_directives.push(convert_applied_directive(&dir));
                raw_schema_ast_directives.push(dir);
            }
            for root in ext.root_operation_types {
                apply_root_op_owned(
                    root,
                    &mut query_type,
                    &mut mutation_type,
                    &mut subscription_type,
                    &mut errors,
                );
            }
        }

        // Apply built-in scalars (preserving user-specified descriptions/coercers if redefined).
        for scalar in builtin_scalar_defs() {
            if !types.contains_key(&scalar.name) {
                let key = scalar.name.clone();
                types.push_unique(key, TypeDef::Scalar(scalar));
            }
        }

        // Apply type extensions (after built-in scalars exist so `extend scalar` works).
        for ext in type_extensions {
            apply_type_extension(&mut types, ext, &mut errors);
        }

        // Attach custom scalar coercers.
        for (name, coercer) in self.scalar_coercers {
            match types.get_mut(&name) {
                Some(TypeDef::Scalar(s)) => s.coercer = Some(coercer),
                _ => errors.push(GraphQLError::new(format!(
                    "Cannot attach scalar coercer: \"{name}\" is not a scalar type in the schema."
                ))),
            }
        }

        // Register built-in directives if not explicitly overridden.
        for dir in builtin_directive_defs() {
            if !directives.contains_key(&dir.name) {
                let key = dir.name.clone();
                directives.push_unique(key, dir);
            }
        }

        // Register built-in introspection types.
        for intro_ty in introspection_types() {
            let name = intro_ty.name().to_owned();
            types.insert(name, intro_ty);
        }

        // Default root operation types when no explicit `schema { ... }` block was provided.
        if !explicit_schema_def {
            if query_type.is_none() && types.contains_key("Query") {
                query_type = Some("Query".to_owned());
            }
            if mutation_type.is_none() && types.contains_key("Mutation") {
                mutation_type = Some("Mutation".to_owned());
            }
            if subscription_type.is_none() && types.contains_key("Subscription") {
                subscription_type = Some("Subscription".to_owned());
            }
        }

        let Some(query_type_name) = query_type else {
            errors.push(GraphQLError::new("Query root type must be provided."));
            return Err(SchemaError::new(errors));
        };

        // Compute possible types for unions & interfaces.
        let (implementations_objects, implementations_interfaces, possible_type_sets) =
            compute_implementations(&types);

        let mut schema = Schema {
            description,
            query_type: query_type_name,
            mutation_type,
            subscription_type,
            types,
            directives,
            applied_directives: schema_directives,
            implementations_objects,
            implementations_interfaces,
            possible_type_sets,
            resolvers: self.resolvers,
        };

        // Coerce AST default values for all input values once the schema types are assembled.
        coerce_schema_defaults(&mut schema, &mut errors);

        // Run comprehensive spec schema validation.
        validate_schema(&schema, &raw_schema_ast_directives, &mut errors);

        if errors.is_empty() {
            Ok(schema)
        } else {
            Err(SchemaError::new(errors))
        }
    }
}

fn apply_root_op_owned(
    root: ast::RootOperationTypeDefinition,
    query: &mut Option<String>,
    mutation: &mut Option<String>,
    subscription: &mut Option<String>,
    errors: &mut Vec<GraphQLError>,
) {
    let slot = match root.operation_type {
        ast::OperationType::Query => query,
        ast::OperationType::Mutation => mutation,
        ast::OperationType::Subscription => subscription,
    };
    if slot.is_some() {
        errors.push(GraphQLError::new(format!(
            "Must provide only one {} type in schema.",
            root.operation_type.as_str()
        )));
    } else {
        *slot = Some(String::from(root.named_type.value));
    }
}

fn convert_applied_directive(dir: &ast::Directive) -> AppliedDirective {
    let mut arguments = OrderedMap::with_capacity(dir.arguments.len());
    for arg in &dir.arguments {
        if let Some(val) = Value::from_const_ast(&arg.value) {
            arguments.insert(arg.name.as_str().to_owned(), val);
        }
    }
    AppliedDirective {
        name: dir.name.as_str().to_owned(),
        arguments,
    }
}

fn convert_applied_directive_owned(dir: ast::Directive) -> AppliedDirective {
    let mut arguments = OrderedMap::with_capacity(dir.arguments.len());
    for arg in dir.arguments {
        if let Some(val) = Value::from_const_ast(&arg.value) {
            arguments.insert(String::from(arg.name.value), val);
        }
    }
    AppliedDirective {
        name: String::from(dir.name.value),
        arguments,
    }
}

fn extract_deprecation(directives: &[ast::Directive]) -> Option<Deprecation> {
    if directives.is_empty() {
        return None;
    }
    let dep = directives
        .iter()
        .find(|d| d.name.as_str() == "deprecated")?;
    let reason = dep
        .arguments
        .iter()
        .find(|a| a.name.as_str() == "reason")
        .and_then(|a| match &a.value.kind {
            ast::ValueKind::String(s) => Some(s.value.as_str().to_owned()),
            _ => None,
        })
        .or_else(|| Some("No longer supported".to_owned()));
    Some(Deprecation { reason })
}

fn extract_specified_by_url(directives: &[ast::Directive]) -> Option<String> {
    if directives.is_empty() {
        return None;
    }
    directives
        .iter()
        .find(|d| d.name.as_str() == "specifiedBy")
        .and_then(|d| {
            d.arguments
                .iter()
                .find(|a| a.name.as_str() == "url")
                .and_then(|a| match &a.value.kind {
                    ast::ValueKind::String(s) => Some(s.value.as_str().to_owned()),
                    _ => None,
                })
        })
}

fn convert_input_value_owned(iv: ast::InputValueDefinition) -> InputValueDef {
    let deprecation = extract_deprecation(&iv.directives);
    let directives = if iv.directives.is_empty() {
        Vec::new()
    } else {
        iv.directives
            .into_iter()
            .map(convert_applied_directive_owned)
            .collect()
    };
    InputValueDef {
        name: String::from(iv.name.value),
        description: iv.description.map(|d| String::from(d.value)),
        ty: TypeRef::from_ast_owned(iv.ty),
        // Coerced deterministically by `coerce_schema_defaults` once all types exist.
        default_value: None,
        default_value_ast: iv.default_value,
        deprecation,
        directives,
    }
}

fn convert_field_owned(
    parent_name: &str,
    f: ast::FieldDefinition,
    errors: &mut Vec<GraphQLError>,
) -> FieldDef {
    let mut arguments = OrderedMap::with_capacity(f.arguments.len());
    for arg in f.arguments {
        let aname = arg.name.as_str();
        if aname.starts_with("__") {
            errors.push(GraphQLError::new(format!(
                "Name \"{parent_name}.{}:({aname}:)\" must not begin with \"__\", which is reserved by GraphQL introspection.",
                f.name.as_str()
            )));
        }
        if arguments.contains_key(aname) {
            errors.push(GraphQLError::new(format!(
                "Field argument \"{parent_name}.{}({aname}:)\" can only be defined once.",
                f.name.as_str()
            )));
            continue;
        }
        let iv = convert_input_value_owned(arg);
        let key = iv.name.clone();
        arguments.push_unique(key, iv);
    }
    let deprecation = extract_deprecation(&f.directives);
    let directives = if f.directives.is_empty() {
        Vec::new()
    } else {
        f.directives
            .into_iter()
            .map(convert_applied_directive_owned)
            .collect()
    };
    FieldDef {
        name: String::from(f.name.value),
        description: f.description.map(|d| String::from(d.value)),
        arguments,
        ty: TypeRef::from_ast_owned(f.ty),
        deprecation,
        directives,
    }
}

#[allow(clippy::too_many_lines)]
fn convert_type_def_owned(td: ast::TypeDefinition, errors: &mut Vec<GraphQLError>) -> TypeDef {
    match td {
        ast::TypeDefinition::Scalar(s) => {
            let specified_by_url = extract_specified_by_url(&s.directives);
            let directives = if s.directives.is_empty() {
                Vec::new()
            } else {
                s.directives
                    .into_iter()
                    .map(convert_applied_directive_owned)
                    .collect()
            };
            TypeDef::Scalar(ScalarType {
                name: String::from(s.name.value),
                description: s.description.map(|d| String::from(d.value)),
                specified_by_url,
                directives,
                coercer: None,
            })
        }
        ast::TypeDefinition::Object(o) => {
            let mut fields = OrderedMap::with_capacity(o.fields.len());
            for f in o.fields {
                let fname = f.name.as_str();
                if fname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{}.{fname}\" must not begin with \"__\", which is reserved by GraphQL introspection.",
                        o.name.as_str()
                    )));
                }
                if fields.contains_key(fname) {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{}.{fname}\" can only be defined once.",
                        o.name.as_str()
                    )));
                    continue;
                }
                let fdef = convert_field_owned(o.name.as_str(), f, errors);
                let key = fdef.name.clone();
                fields.push_unique(key, fdef);
            }
            let interfaces = if o.implements.len() <= 1 {
                o.implements
                    .into_iter()
                    .map(|i| String::from(i.value))
                    .collect()
            } else {
                let mut interfaces = Vec::with_capacity(o.implements.len());
                for iface in o.implements {
                    if interfaces
                        .iter()
                        .any(|existing: &String| existing == iface.as_str())
                    {
                        errors.push(GraphQLError::new(format!(
                            "Type \"{}\" can only implement \"{}\" once.",
                            o.name.as_str(),
                            iface.as_str()
                        )));
                        continue;
                    }
                    interfaces.push(String::from(iface.value));
                }
                interfaces
            };
            let directives = if o.directives.is_empty() {
                Vec::new()
            } else {
                o.directives
                    .into_iter()
                    .map(convert_applied_directive_owned)
                    .collect()
            };
            TypeDef::Object(ObjectType {
                name: String::from(o.name.value),
                description: o.description.map(|d| String::from(d.value)),
                interfaces,
                fields,
                directives,
            })
        }
        ast::TypeDefinition::Interface(i) => {
            let mut fields = OrderedMap::with_capacity(i.fields.len());
            for f in i.fields {
                let fname = f.name.as_str();
                if fname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{}.{fname}\" must not begin with \"__\", which is reserved by GraphQL introspection.",
                        i.name.as_str()
                    )));
                }
                if fields.contains_key(fname) {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{}.{fname}\" can only be defined once.",
                        i.name.as_str()
                    )));
                    continue;
                }
                let fdef = convert_field_owned(i.name.as_str(), f, errors);
                let key = fdef.name.clone();
                fields.push_unique(key, fdef);
            }
            let interfaces = if i.implements.len() <= 1 {
                i.implements
                    .into_iter()
                    .map(|iface| String::from(iface.value))
                    .collect()
            } else {
                let mut interfaces = Vec::with_capacity(i.implements.len());
                for iface in i.implements {
                    if interfaces
                        .iter()
                        .any(|existing: &String| existing == iface.as_str())
                    {
                        errors.push(GraphQLError::new(format!(
                            "Interface \"{}\" can only implement \"{}\" once.",
                            i.name.as_str(),
                            iface.as_str()
                        )));
                        continue;
                    }
                    interfaces.push(String::from(iface.value));
                }
                interfaces
            };
            let directives = if i.directives.is_empty() {
                Vec::new()
            } else {
                i.directives
                    .into_iter()
                    .map(convert_applied_directive_owned)
                    .collect()
            };
            TypeDef::Interface(InterfaceType {
                name: String::from(i.name.value),
                description: i.description.map(|d| String::from(d.value)),
                interfaces,
                fields,
                directives,
            })
        }
        ast::TypeDefinition::Union(u) => {
            let members = if u.member_types.len() <= 1 {
                u.member_types
                    .into_iter()
                    .map(|m| String::from(m.value))
                    .collect()
            } else {
                let mut members = Vec::with_capacity(u.member_types.len());
                for m in u.member_types {
                    if members
                        .iter()
                        .any(|existing: &String| existing == m.as_str())
                    {
                        errors.push(GraphQLError::new(format!(
                            "Union type \"{}\" can only include type \"{}\" once.",
                            u.name.as_str(),
                            m.as_str()
                        )));
                        continue;
                    }
                    members.push(String::from(m.value));
                }
                members
            };
            let directives = if u.directives.is_empty() {
                Vec::new()
            } else {
                u.directives
                    .into_iter()
                    .map(convert_applied_directive_owned)
                    .collect()
            };
            TypeDef::Union(UnionType {
                name: String::from(u.name.value),
                description: u.description.map(|d| String::from(d.value)),
                possible_types: members,
                directives,
            })
        }
        ast::TypeDefinition::Enum(e) => {
            let mut values = OrderedMap::with_capacity(e.values.len());
            for v in e.values {
                let vname = v.name.as_str();
                if vname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Enum value \"{}.{vname}\" must not begin with \"__\", which is reserved by GraphQL introspection.",
                        e.name.as_str()
                    )));
                }
                if values.contains_key(vname) {
                    errors.push(GraphQLError::new(format!(
                        "Enum value \"{}.{vname}\" can only be defined once.",
                        e.name.as_str()
                    )));
                    continue;
                }
                let deprecation = extract_deprecation(&v.directives);
                let directives = if v.directives.is_empty() {
                    Vec::new()
                } else {
                    v.directives
                        .into_iter()
                        .map(convert_applied_directive_owned)
                        .collect()
                };
                let name = String::from(v.name.value);
                let key = name.clone();
                values.push_unique(
                    key,
                    EnumValueDef {
                        name,
                        description: v.description.map(|d| String::from(d.value)),
                        deprecation,
                        directives,
                    },
                );
            }
            let directives = if e.directives.is_empty() {
                Vec::new()
            } else {
                e.directives
                    .into_iter()
                    .map(convert_applied_directive_owned)
                    .collect()
            };
            TypeDef::Enum(EnumType {
                name: String::from(e.name.value),
                description: e.description.map(|d| String::from(d.value)),
                values,
                directives,
            })
        }
        ast::TypeDefinition::InputObject(io) => {
            let mut fields = OrderedMap::with_capacity(io.fields.len());
            for f in io.fields {
                let fname = f.name.as_str();
                if fname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Input field \"{}.{fname}\" must not begin with \"__\", which is reserved by GraphQL introspection.",
                        io.name.as_str()
                    )));
                }
                if fields.contains_key(fname) {
                    errors.push(GraphQLError::new(format!(
                        "Input field \"{}.{fname}\" can only be defined once.",
                        io.name.as_str()
                    )));
                    continue;
                }
                let iv = convert_input_value_owned(f);
                let key = iv.name.clone();
                fields.push_unique(key, iv);
            }
            let is_one_of = io.directives.iter().any(|d| d.name.as_str() == "oneOf");
            let directives = if io.directives.is_empty() {
                Vec::new()
            } else {
                io.directives
                    .into_iter()
                    .map(convert_applied_directive_owned)
                    .collect()
            };
            TypeDef::InputObject(InputObjectType {
                name: String::from(io.name.value),
                description: io.description.map(|d| String::from(d.value)),
                is_one_of,
                fields,
                directives,
            })
        }
    }
}

fn convert_directive_def_owned(
    dd: ast::DirectiveDefinition,
    errors: &mut Vec<GraphQLError>,
) -> DirectiveDef {
    let mut arguments = OrderedMap::with_capacity(dd.arguments.len());
    for arg in dd.arguments {
        let aname = arg.name.as_str();
        if aname.starts_with("__") {
            errors.push(GraphQLError::new(format!(
                "Argument \"@{}({aname}:)\" must not begin with \"__\", which is reserved by GraphQL introspection.",
                dd.name.as_str()
            )));
        }
        if arguments.contains_key(aname) {
            errors.push(GraphQLError::new(format!(
                "Argument \"@{}({aname}:)\" can only be defined once.",
                dd.name.as_str()
            )));
            continue;
        }
        let iv = convert_input_value_owned(arg);
        let key = iv.name.clone();
        arguments.push_unique(key, iv);
    }
    DirectiveDef {
        name: String::from(dd.name.value),
        description: dd.description.map(|d| String::from(d.value)),
        arguments,
        is_repeatable: dd.repeatable,
        locations: dd.locations.into_iter().map(|l| l.kind).collect(),
    }
}

#[allow(clippy::too_many_lines)]
fn apply_type_extension(
    types: &mut OrderedMap<String, TypeDef>,
    ext: ast::TypeExtension,
    errors: &mut Vec<GraphQLError>,
) {
    let name = ext.name().as_str().to_owned();
    let Some(existing) = types.get_mut(&name) else {
        errors.push(GraphQLError::new(format!(
            "Cannot extend type \"{name}\" because it is not defined."
        )));
        return;
    };

    match (existing, ext) {
        (TypeDef::Scalar(s), ast::TypeExtension::Scalar(e)) => {
            if s.specified_by_url.is_none() {
                s.specified_by_url = extract_specified_by_url(&e.directives);
            }
            s.directives.extend(
                e.directives
                    .into_iter()
                    .map(convert_applied_directive_owned),
            );
        }
        (TypeDef::Object(o), ast::TypeExtension::Object(e)) => {
            for iface in e.implements {
                if o.interfaces.iter().any(|i| i == iface.as_str()) {
                    errors.push(GraphQLError::new(format!(
                        "Type \"{name}\" already implements \"{}\". It cannot also be implemented in this type extension.",
                        iface.as_str()
                    )));
                } else {
                    o.interfaces.push(String::from(iface.value));
                }
            }
            for f in e.fields {
                let fname = f.name.as_str();
                if fname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{name}.{fname}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                    )));
                }
                if o.fields.contains_key(fname) {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{name}.{fname}\" already exists in the schema. It cannot also be defined in this type extension."
                    )));
                } else {
                    let fdef = convert_field_owned(&name, f, errors);
                    let key = fdef.name.clone();
                    o.fields.push_unique(key, fdef);
                }
            }
            o.directives.extend(
                e.directives
                    .into_iter()
                    .map(convert_applied_directive_owned),
            );
        }
        (TypeDef::Interface(i), ast::TypeExtension::Interface(e)) => {
            for iface in e.implements {
                if i.interfaces
                    .iter()
                    .any(|existing_i| existing_i == iface.as_str())
                {
                    errors.push(GraphQLError::new(format!(
                        "Interface \"{name}\" already implements \"{}\".",
                        iface.as_str()
                    )));
                } else {
                    i.interfaces.push(String::from(iface.value));
                }
            }
            for f in e.fields {
                let fname = f.name.as_str();
                if fname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{name}.{fname}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                    )));
                }
                if i.fields.contains_key(fname) {
                    errors.push(GraphQLError::new(format!(
                        "Field \"{name}.{fname}\" already exists in the schema."
                    )));
                } else {
                    let fdef = convert_field_owned(&name, f, errors);
                    let key = fdef.name.clone();
                    i.fields.push_unique(key, fdef);
                }
            }
            i.directives.extend(
                e.directives
                    .into_iter()
                    .map(convert_applied_directive_owned),
            );
        }
        (TypeDef::Union(u), ast::TypeExtension::Union(e)) => {
            for m in e.member_types {
                if u.possible_types
                    .iter()
                    .any(|existing_m| existing_m == m.as_str())
                {
                    errors.push(GraphQLError::new(format!(
                        "Union type \"{name}\" already includes type \"{}\".",
                        m.as_str()
                    )));
                } else {
                    u.possible_types.push(String::from(m.value));
                }
            }
            u.directives.extend(
                e.directives
                    .into_iter()
                    .map(convert_applied_directive_owned),
            );
        }
        (TypeDef::Enum(en), ast::TypeExtension::Enum(e)) => {
            for v in e.values {
                let vname = v.name.as_str();
                if vname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Enum value \"{name}.{vname}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                    )));
                }
                if en.values.contains_key(vname) {
                    errors.push(GraphQLError::new(format!(
                        "Enum value \"{name}.{vname}\" already exists in the schema."
                    )));
                } else {
                    let deprecation = extract_deprecation(&v.directives);
                    let directives = if v.directives.is_empty() {
                        Vec::new()
                    } else {
                        v.directives
                            .into_iter()
                            .map(convert_applied_directive_owned)
                            .collect()
                    };
                    let val_name = String::from(v.name.value);
                    let key = val_name.clone();
                    en.values.push_unique(
                        key,
                        EnumValueDef {
                            name: val_name,
                            description: v.description.map(|d| String::from(d.value)),
                            deprecation,
                            directives,
                        },
                    );
                }
            }
            en.directives.extend(
                e.directives
                    .into_iter()
                    .map(convert_applied_directive_owned),
            );
        }
        (TypeDef::InputObject(io), ast::TypeExtension::InputObject(e)) => {
            if e.directives.iter().any(|d| d.name.as_str() == "oneOf") {
                io.is_one_of = true;
            }
            for f in e.fields {
                let fname = f.name.as_str();
                if fname.starts_with("__") {
                    errors.push(GraphQLError::new(format!(
                        "Input field \"{name}.{fname}\" must not begin with \"__\", which is reserved by GraphQL introspection."
                    )));
                }
                if io.fields.contains_key(fname) {
                    errors.push(GraphQLError::new(format!(
                        "Input field \"{name}.{fname}\" already exists in the schema."
                    )));
                } else {
                    let iv = convert_input_value_owned(f);
                    let key = iv.name.clone();
                    io.fields.push_unique(key, iv);
                }
            }
            io.directives.extend(
                e.directives
                    .into_iter()
                    .map(convert_applied_directive_owned),
            );
        }
        (existing_ty, _) => {
            errors.push(GraphQLError::new(format!(
                "Cannot extend {} type \"{name}\" with a mismatched extension kind.",
                existing_ty.kind_name()
            )));
        }
    }
}

type ImplementationsResult = (
    HashMap<String, Vec<String>>,
    HashMap<String, Vec<String>>,
    HashMap<String, HashSet<String>>,
);

fn compute_implementations(types: &OrderedMap<String, TypeDef>) -> ImplementationsResult {
    let mut impl_objects: HashMap<String, Vec<String>> = HashMap::new();
    let mut impl_interfaces: HashMap<String, Vec<String>> = HashMap::new();
    let mut possible_sets: HashMap<String, HashSet<String>> = HashMap::new();

    for (name, ty) in types {
        match ty {
            TypeDef::Object(o) => {
                for iface in &o.interfaces {
                    impl_objects
                        .entry(iface.clone())
                        .or_default()
                        .push(name.clone());
                    possible_sets
                        .entry(iface.clone())
                        .or_default()
                        .insert(name.clone());
                }
            }
            TypeDef::Interface(i) => {
                for iface in &i.interfaces {
                    impl_interfaces
                        .entry(iface.clone())
                        .or_default()
                        .push(name.clone());
                }
            }
            TypeDef::Union(u) => {
                impl_objects.insert(name.clone(), u.possible_types.clone());
                possible_sets.insert(name.clone(), u.possible_types.iter().cloned().collect());
            }
            _ => {}
        }
    }

    (impl_objects, impl_interfaces, possible_sets)
}

/// Explicit 3-state DFS coercion state for input-object field defaults
/// (`Unvisited` [absent from map] -> `InProgress` -> `Resolved`).
///
/// Guarantees every input-object field default is coerced at most once in
/// topological order and circular defaults (e.g. `input Node { child: Node = {} }`)
/// are rejected cleanly in O(V + E) time instead of expanding exponentially.
enum DefaultCoercionState {
    InProgress,
    Resolved(Result<Option<Value>, String>),
}

fn resolve_input_field_default(
    schema: &Schema,
    type_name: &str,
    field_name: &str,
    empty_vars: &OrderedMap<String, Value>,
    states: &mut HashMap<(String, String), DefaultCoercionState>,
) -> Result<Option<Value>, String> {
    let key = (type_name.to_owned(), field_name.to_owned());
    match states.get(&key) {
        Some(DefaultCoercionState::Resolved(res)) => return res.clone(),
        Some(DefaultCoercionState::InProgress) => {
            return Err(format!(
                "Circular default value for input field \"{type_name}.{field_name}\"."
            ));
        }
        None => {}
    }

    let Some(fdef) = schema
        .get_type(type_name)
        .and_then(TypeDef::as_input_object)
        .and_then(|io| io.fields.get(field_name))
    else {
        return Ok(None);
    };

    if fdef.default_value_ast.is_none() && fdef.default_value.is_none() {
        states.insert(key, DefaultCoercionState::Resolved(Ok(None)));
        return Ok(None);
    }

    states.insert(key.clone(), DefaultCoercionState::InProgress);

    let coerced = if let Some(ast_val) = &fdef.default_value_ast {
        coerce_ast_value_with_default_resolver(
            schema,
            ast_val,
            &fdef.ty,
            empty_vars,
            &mut |dep_type, dep_field| {
                resolve_input_field_default(schema, dep_type, dep_field, empty_vars, states)
            },
        )
        .map(Some)
    } else if let Some(raw_val) = &fdef.default_value {
        let path = format!("{type_name}.{field_name}");
        coerce_input_value_with_default_resolver(
            schema,
            raw_val,
            &fdef.ty,
            &path,
            &mut |dep_type, dep_field| {
                resolve_input_field_default(schema, dep_type, dep_field, empty_vars, states)
            },
        )
        .map(Some)
        .map_err(|errs| errs.join("; "))
    } else {
        Ok(None)
    };

    states.insert(key, DefaultCoercionState::Resolved(coerced.clone()));
    coerced
}

fn coerce_input_value_def(
    schema: &Schema,
    def: &InputValueDef,
    label: &str,
    empty_vars: &OrderedMap<String, Value>,
) -> Result<Option<Value>, String> {
    if let Some(ast_val) = &def.default_value_ast {
        coerce_ast_value(schema, ast_val, &def.ty, empty_vars).map(Some)
    } else if let Some(raw_val) = &def.default_value {
        coerce_input_value(schema, raw_val, &def.ty, label)
            .map(Some)
            .map_err(|errs| errs.join("; "))
    } else {
        Ok(None)
    }
}

#[allow(clippy::too_many_lines)]
fn coerce_schema_defaults(schema: &mut Schema, errors: &mut Vec<GraphQLError>) {
    let empty_vars = OrderedMap::new();

    // 1. Coerce all InputObject field defaults in one O(V + E) topological DFS
    //    pass with explicit cycle detection (no schema cloning).
    let input_targets: Vec<(String, String)> = schema
        .types
        .iter()
        .filter(|(tname, _)| !is_introspection_type(tname) && !is_builtin_scalar(tname))
        .filter_map(|(tname, ty)| match ty {
            TypeDef::InputObject(io) => Some((tname, io)),
            _ => None,
        })
        .flat_map(|(tname, io)| {
            io.fields
                .iter()
                .filter(|(_, f)| f.default_value_ast.is_some() || f.default_value.is_some())
                .map(move |(fname, _)| (tname.clone(), fname.clone()))
        })
        .collect();

    if !input_targets.is_empty() {
        let mut states: HashMap<(String, String), DefaultCoercionState> =
            HashMap::with_capacity(input_targets.len());
        let mut resolved_input_defaults: Vec<(String, String, Result<Option<Value>, String>)> =
            Vec::with_capacity(input_targets.len());

        for (tname, fname) in input_targets {
            let res = resolve_input_field_default(schema, &tname, &fname, &empty_vars, &mut states);
            resolved_input_defaults.push((tname, fname, res));
        }

        for (tname, fname, res) in resolved_input_defaults {
            match res {
                Ok(Some(val)) => {
                    if let Some(TypeDef::InputObject(io)) = schema.types.get_mut(&tname)
                        && let Some(field) = io.fields.get_mut(&fname)
                    {
                        field.default_value = Some(val);
                    }
                }
                Ok(None) => {}
                Err(msg) => errors.push(GraphQLError::new(format!(
                    "Invalid default value for input field \"{tname}.{fname}\": {msg}"
                ))),
            }
        }
    }

    // 2. Coerce Object / Interface field argument defaults and Directive argument
    //    defaults against the finalized InputObject defaults (still no schema clone).
    let mut field_arg_updates: Vec<(String, String, String, Value)> = Vec::new();
    for (tname, ty) in schema.types.iter() {
        if is_introspection_type(tname) || is_builtin_scalar(tname) {
            continue;
        }
        let Some(fields) = ty.fields() else {
            continue;
        };
        for (fname, field) in fields {
            for (aname, arg) in &field.arguments {
                if arg.default_value_ast.is_none() && arg.default_value.is_none() {
                    continue;
                }
                let label = format!("{tname}.{fname}({aname}:)");
                match coerce_input_value_def(schema, arg, &label, &empty_vars) {
                    Ok(Some(val)) => {
                        field_arg_updates.push((tname.clone(), fname.clone(), aname.clone(), val));
                    }
                    Ok(None) => {}
                    Err(msg) => errors.push(GraphQLError::new(format!(
                        "Invalid default value for argument \"{label}\": {msg}"
                    ))),
                }
            }
        }
    }

    let mut dir_arg_updates: Vec<(String, String, Value)> = Vec::new();
    for (dname, dir) in schema.directives.iter() {
        for (aname, arg) in &dir.arguments {
            if arg.default_value_ast.is_none() && arg.default_value.is_none() {
                continue;
            }
            let label = format!("@{dname}({aname}:)");
            match coerce_input_value_def(schema, arg, &label, &empty_vars) {
                Ok(Some(val)) => {
                    dir_arg_updates.push((dname.clone(), aname.clone(), val));
                }
                Ok(None) => {}
                Err(msg) => errors.push(GraphQLError::new(format!(
                    "Invalid default value for directive argument \"{label}\": {msg}"
                ))),
            }
        }
    }

    for (tname, fname, aname, val) in field_arg_updates {
        match schema.types.get_mut(&tname) {
            Some(TypeDef::Object(o)) => {
                if let Some(arg) = o
                    .fields
                    .get_mut(&fname)
                    .and_then(|f| f.arguments.get_mut(&aname))
                {
                    arg.default_value = Some(val);
                }
            }
            Some(TypeDef::Interface(i)) => {
                if let Some(arg) = i
                    .fields
                    .get_mut(&fname)
                    .and_then(|f| f.arguments.get_mut(&aname))
                {
                    arg.default_value = Some(val);
                }
            }
            _ => {}
        }
    }

    for (dname, aname, val) in dir_arg_updates {
        if let Some(arg) = schema
            .directives
            .get_mut(&dname)
            .and_then(|d| d.arguments.get_mut(&aname))
        {
            arg.default_value = Some(val);
        }
    }
}

// ---------------------------------------------------------------------------
// Schema Validation (GraphQL spec Section 3)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn validate_schema(
    schema: &Schema,
    _schema_ast_directives: &[ast::Directive],
    errors: &mut Vec<GraphQLError>,
) {
    // 1. Validate root operation types.
    match schema.get_type(schema.query_type_name()) {
        Some(TypeDef::Object(_)) => {}
        Some(other) => errors.push(GraphQLError::new(format!(
            "Query root type must be Object type, it cannot be {} \"{}\".",
            other.kind_name(),
            other.name()
        ))),
        None => errors.push(GraphQLError::new(format!(
            "Query root type \"{}\" is not defined in the schema.",
            schema.query_type_name()
        ))),
    }

    if let Some(mname) = schema.mutation_type_name() {
        match schema.get_type(mname) {
            Some(TypeDef::Object(_)) => {}
            Some(other) => errors.push(GraphQLError::new(format!(
                "Mutation root type must be Object type if provided, it cannot be {} \"{mname}\".",
                other.kind_name()
            ))),
            None => errors.push(GraphQLError::new(format!(
                "Mutation root type \"{mname}\" is not defined in the schema."
            ))),
        }
    }

    if let Some(sname) = schema.subscription_type_name() {
        match schema.get_type(sname) {
            Some(TypeDef::Object(_)) => {}
            Some(other) => errors.push(GraphQLError::new(format!(
                "Subscription root type must be Object type if provided, it cannot be {} \"{sname}\".",
                other.kind_name()
            ))),
            None => errors.push(GraphQLError::new(format!(
                "Subscription root type \"{sname}\" is not defined in the schema."
            ))),
        }
    }

    // 2. Validate directive definitions.
    for (dname, dir) in schema.directives() {
        if dir.locations.is_empty() {
            errors.push(GraphQLError::new(format!(
                "Directive \"@{dname}\" must define one or more locations."
            )));
        }
        for (aname, arg) in &dir.arguments {
            validate_input_type_ref(schema, &arg.ty, || format!("@{dname}({aname}:)"), errors);
            validate_deprecated_input_value(
                || format!("directive argument \"@{dname}({aname}:)\""),
                arg,
                errors,
            );
        }
    }

    // 3. Validate all user-defined types.
    for (tname, ty) in schema.types() {
        if is_introspection_type(tname) {
            continue;
        }
        match ty {
            TypeDef::Scalar(_) => {}
            TypeDef::Object(o) => {
                if o.fields.is_empty() {
                    errors.push(GraphQLError::new(format!(
                        "Type \"{tname}\" must define one or more fields."
                    )));
                }
                validate_output_fields(schema, tname, &o.fields, errors);
                validate_implemented_interfaces(
                    schema,
                    tname,
                    false,
                    &o.interfaces,
                    &o.fields,
                    errors,
                );
            }
            TypeDef::Interface(i) => {
                if i.fields.is_empty() {
                    errors.push(GraphQLError::new(format!(
                        "Interface type \"{tname}\" must define one or more fields."
                    )));
                }
                validate_output_fields(schema, tname, &i.fields, errors);
                validate_implemented_interfaces(
                    schema,
                    tname,
                    true,
                    &i.interfaces,
                    &i.fields,
                    errors,
                );
            }
            TypeDef::Union(u) => {
                if u.possible_types.is_empty() {
                    errors.push(GraphQLError::new(format!(
                        "Union type \"{tname}\" must define one or more member types."
                    )));
                }
                for member in &u.possible_types {
                    match schema.get_type(member) {
                        Some(TypeDef::Object(_)) => {}
                        Some(_) => errors.push(GraphQLError::new(format!(
                            "Union type \"{tname}\" can only include Object types, it cannot include \"{member}\"."
                        ))),
                        None => errors.push(GraphQLError::new(format!(
                            "Union type \"{tname}\" includes unknown type \"{member}\"."
                        ))),
                    }
                }
            }
            TypeDef::Enum(e) => {
                if e.values.is_empty() {
                    errors.push(GraphQLError::new(format!(
                        "Enum type \"{tname}\" must define one or more values."
                    )));
                }
            }
            TypeDef::InputObject(io) => {
                if io.fields.is_empty() {
                    errors.push(GraphQLError::new(format!(
                        "Input Object type \"{tname}\" must define one or more fields."
                    )));
                }
                for (fname, field) in &io.fields {
                    validate_input_type_ref(
                        schema,
                        &field.ty,
                        || format!("{tname}.{fname}"),
                        errors,
                    );
                    validate_deprecated_input_value(
                        || format!("input field \"{tname}.{fname}\""),
                        field,
                        errors,
                    );
                    if io.is_one_of {
                        if field.ty.is_non_null() {
                            errors.push(GraphQLError::new(format!(
                                "OneOf input field \"{tname}.{fname}\" must be nullable."
                            )));
                        }
                        if field.default_value.is_some() || field.default_value_ast.is_some() {
                            errors.push(GraphQLError::new(format!(
                                "OneOf input field \"{tname}.{fname}\" cannot have a default value."
                            )));
                        }
                    }
                }
            }
        }
    }

    // 4. Detect non-null input object cycles (e.g. `input A { a: A! }`).
    validate_input_object_cycles(schema, errors);
}

fn validate_deprecated_input_value(
    label: impl FnOnce() -> String,
    iv: &InputValueDef,
    errors: &mut Vec<GraphQLError>,
) {
    if iv.deprecation.is_some()
        && iv.ty.is_non_null()
        && iv.default_value.is_none()
        && iv.default_value_ast.is_none()
    {
        errors.push(GraphQLError::new(format!(
            "Required {} cannot be deprecated.",
            label()
        )));
    }
}

fn validate_output_type_ref(
    schema: &Schema,
    ty: &TypeRef,
    location: impl FnOnce() -> String,
    errors: &mut Vec<GraphQLError>,
) {
    let named = ty.named_type();
    match schema.get_type(named) {
        Some(def) if def.is_output_type() => {}
        Some(_) => errors.push(GraphQLError::new(format!(
            "The type of {} must be Output Type but got: \"{ty}\".",
            location()
        ))),
        None => errors.push(GraphQLError::new(format!(
            "Unknown type \"{named}\" referenced by {}.",
            location()
        ))),
    }
}

fn validate_input_type_ref(
    schema: &Schema,
    ty: &TypeRef,
    location: impl FnOnce() -> String,
    errors: &mut Vec<GraphQLError>,
) {
    let named = ty.named_type();
    match schema.get_type(named) {
        Some(def) if def.is_input_type() => {}
        Some(_) => errors.push(GraphQLError::new(format!(
            "The type of {} must be Input Type but got: \"{ty}\".",
            location()
        ))),
        None => errors.push(GraphQLError::new(format!(
            "Unknown type \"{named}\" referenced by {}.",
            location()
        ))),
    }
}

fn validate_output_fields(
    schema: &Schema,
    owner_name: &str,
    fields: &OrderedMap<String, FieldDef>,
    errors: &mut Vec<GraphQLError>,
) {
    for (fname, field) in fields {
        validate_output_type_ref(
            schema,
            &field.ty,
            || format!("{owner_name}.{fname}"),
            errors,
        );
        for (aname, arg) in &field.arguments {
            validate_input_type_ref(
                schema,
                &arg.ty,
                || format!("{owner_name}.{fname}({aname}:)"),
                errors,
            );
            validate_deprecated_input_value(
                || format!("argument \"{owner_name}.{fname}({aname}:)\""),
                arg,
                errors,
            );
        }
    }
}

fn validate_implemented_interfaces(
    schema: &Schema,
    type_name: &str,
    is_interface: bool,
    interfaces: &[String],
    fields: &OrderedMap<String, FieldDef>,
    errors: &mut Vec<GraphQLError>,
) {
    if interfaces.is_empty() {
        return;
    }
    let implemented_set: HashSet<&str> = interfaces.iter().map(String::as_str).collect();

    for iface_name in interfaces {
        if iface_name == type_name {
            errors.push(GraphQLError::new(format!(
                "Type \"{type_name}\" cannot implement itself because it would create a circular reference."
            )));
            continue;
        }
        let Some(iface_def) = schema.get_type(iface_name) else {
            errors.push(GraphQLError::new(format!(
                "Type \"{type_name}\" implements unknown interface \"{iface_name}\"."
            )));
            continue;
        };
        let Some(iface) = iface_def.as_interface() else {
            errors.push(GraphQLError::new(format!(
                "Type \"{type_name}\" may only implement Interface types, it cannot implement \"{iface_name}\"."
            )));
            continue;
        };

        // Transitive interface requirement (spec Section 3.6 & 3.7).
        for parent_iface in &iface.interfaces {
            if !implemented_set.contains(parent_iface.as_str()) {
                errors.push(GraphQLError::new(format!(
                    "{} \"{type_name}\" must implement \"{parent_iface}\" because it is implemented by \"{iface_name}\".",
                    if is_interface { "Interface" } else { "Type" }
                )));
            }
        }

        // Field & argument covariance / compatibility checks.
        for (ifield_name, ifield) in &iface.fields {
            let Some(impl_field) = fields.get(ifield_name) else {
                errors.push(GraphQLError::new(format!(
                    "Interface field \"{iface_name}.{ifield_name}\" expected but \"{type_name}\" does not provide it."
                )));
                continue;
            };

            if !schema.is_subtype(&impl_field.ty, &ifield.ty) {
                errors.push(GraphQLError::new(format!(
                    "Interface field \"{iface_name}.{ifield_name}\" expects type \"{}\" but \"{type_name}.{ifield_name}\" is type \"{}\".",
                    ifield.ty, impl_field.ty
                )));
            }

            // Every interface argument must exist with identical type.
            for (iarg_name, iarg) in &ifield.arguments {
                let Some(impl_arg) = impl_field.arguments.get(iarg_name) else {
                    errors.push(GraphQLError::new(format!(
                        "Interface field argument \"{iface_name}.{ifield_name}({iarg_name}:)\" expected but \"{type_name}.{ifield_name}\" does not provide it."
                    )));
                    continue;
                };
                if impl_arg.ty != iarg.ty {
                    errors.push(GraphQLError::new(format!(
                        "Interface field argument \"{iface_name}.{ifield_name}({iarg_name}:)\" expects type \"{}\" but \"{type_name}.{ifield_name}({iarg_name}:)\" is type \"{}\".",
                        iarg.ty, impl_arg.ty
                    )));
                }
            }

            // Additional arguments on the implementing field must be nullable (or have default?).
            // Per GraphQL spec Section 3.6: additional arguments MUST NOT be required (non-null without default).
            // Note: spec strictly states additional arguments must NOT be non-null (even with default? Actually
            // spec 3.6.2 says `IsValidImplementationFieldType`: additional args must be nullable, i.e. not NonNull!).
            for (impl_arg_name, impl_arg) in &impl_field.arguments {
                if !ifield.arguments.contains_key(impl_arg_name) && impl_arg.ty.is_non_null() {
                    errors.push(GraphQLError::new(format!(
                        "Object field argument \"{type_name}.{ifield_name}({impl_arg_name}:)\" is of required type \"{}\" but is not also provided by the Interface field \"{iface_name}.{ifield_name}\".",
                        impl_arg.ty
                    )));
                }
            }
        }
    }
}

/// Explicit 3-state DFS visit state (`Unvisited` [absent] -> `Visiting(idx)` -> `Visited`).
#[derive(Clone, Copy)]
enum CycleVisitState {
    Visiting(usize),
    Visited,
}

fn validate_input_object_cycles(schema: &Schema, errors: &mut Vec<GraphQLError>) {
    let mut state: HashMap<&str, CycleVisitState> = HashMap::new();
    let mut path: Vec<(&str, &str)> = Vec::new();

    for (tname, ty) in schema.types() {
        if let TypeDef::InputObject(io) = ty
            && !state.contains_key(tname.as_str())
        {
            detect_input_cycle(schema, io, &mut state, &mut path, errors);
        }
    }
}

fn detect_input_cycle<'a>(
    schema: &'a Schema,
    io: &'a InputObjectType,
    state: &mut HashMap<&'a str, CycleVisitState>,
    path: &mut Vec<(&'a str, &'a str)>,
    errors: &mut Vec<GraphQLError>,
) {
    let name = io.name.as_str();
    state.insert(name, CycleVisitState::Visiting(path.len()));

    for (fname, field) in &io.fields {
        // Only direct non-null references (`T!`, NOT `[T!]!`) create unbreakable cycles.
        if let TypeRef::NonNull(inner) = &field.ty
            && let TypeRef::Named(target_name) = inner.as_ref()
            && let Some(TypeDef::InputObject(target_io)) = schema.get_type(target_name)
        {
            path.push((name, fname.as_str()));
            match state.get(target_io.name.as_str()).copied() {
                Some(CycleVisitState::Visiting(cycle_start)) => {
                    let cycle_str = path[cycle_start..]
                        .iter()
                        .map(|(t, f)| format!("{t}.{f}"))
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    errors.push(GraphQLError::new(format!(
                        "Cannot reference Input Object \"{}\" within itself through a series of non-null fields: {cycle_str}.",
                        target_io.name
                    )));
                }
                Some(CycleVisitState::Visited) => {}
                None => detect_input_cycle(schema, target_io, state, path, errors),
            }
            path.pop();
        }
    }

    state.insert(name, CycleVisitState::Visited);
}
