//! [`TypeRegistry`] and metadata descriptors for building GraphQL type-system
//! ASTs and [`artemis_server::ServerBuilder`] registrations.

use std::collections::{HashMap, HashSet};

use artemis_parser::{self as ast, OperationType, Span};
use artemis_server::{Registration, ServerBuilder};

use crate::ast_util::{
    DirectiveMeta, FederationVersion, TypeRef, ast_description, ast_name, ast_string,
};

/// A boxed [`ServerBuilder`] registration callback collected during schema traversal.
pub(crate) type BuilderStep = Box<dyn FnOnce(ServerBuilder) -> ServerBuilder>;

/// Metadata for a GraphQL argument or input-object field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputValueMeta {
    /// Field or argument name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// GraphQL input type reference.
    pub ty: TypeRef,
    /// Optional GraphQL constant default value.
    pub default_value: Option<ast::Value>,
    /// Applied directives (such as `@deprecated`, `@inaccessible`, `@tag`).
    pub directives: Vec<DirectiveMeta>,
}

impl InputValueMeta {
    /// Create a new input value definition.
    pub fn new(name: impl Into<String>, ty: TypeRef) -> Self {
        Self {
            name: name.into(),
            description: None,
            ty,
            default_value: None,
            directives: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set the GraphQL constant default value.
    pub fn default_value(mut self, value: ast::Value) -> Self {
        self.default_value = Some(value);
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    fn to_ast(&self) -> ast::InputValueDefinition {
        ast::InputValueDefinition {
            description: ast_description(self.description.as_deref()),
            name: ast_name(&self.name),
            ty: self.ty.to_ast(),
            default_value: self.default_value.clone(),
            directives: self.directives.iter().map(DirectiveMeta::to_ast).collect(),
            span: Span::default(),
        }
    }
}

/// Metadata for a GraphQL object or interface field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldMeta {
    /// Field name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Field arguments.
    pub arguments: Vec<InputValueMeta>,
    /// Field return type reference.
    pub ty: TypeRef,
    /// Applied directives.
    pub directives: Vec<DirectiveMeta>,
}

impl FieldMeta {
    /// Create a new field definition.
    pub fn new(name: impl Into<String>, ty: TypeRef) -> Self {
        Self {
            name: name.into(),
            description: None,
            arguments: Vec::new(),
            ty,
            directives: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Add an argument to this field.
    pub fn arg(mut self, arg: InputValueMeta) -> Self {
        self.arguments.push(arg);
        self
    }

    /// Attach a directive to this field.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    fn to_ast(&self) -> ast::FieldDefinition {
        ast::FieldDefinition {
            description: ast_description(self.description.as_deref()),
            name: ast_name(&self.name),
            arguments: self.arguments.iter().map(InputValueMeta::to_ast).collect(),
            ty: self.ty.to_ast(),
            directives: self.directives.iter().map(DirectiveMeta::to_ast).collect(),
            span: Span::default(),
        }
    }
}

/// Metadata for a GraphQL object type (`type Name { ... }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    /// Object type name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Implemented interface names.
    pub implements: Vec<String>,
    /// Applied directives.
    pub directives: Vec<DirectiveMeta>,
    /// Object fields.
    pub fields: Vec<FieldMeta>,
}

impl ObjectMeta {
    /// Create an empty object type descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            implements: Vec::new(),
            directives: Vec::new(),
            fields: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Add an implemented interface name.
    pub fn implements(mut self, interface: impl Into<String>) -> Self {
        self.implements.push(interface.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    /// Add a field.
    pub fn field(mut self, field: FieldMeta) -> Self {
        self.fields.push(field);
        self
    }
}

/// Metadata for an `extend type Name { ... }` extension (for hybrid subgraphs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectExtensionMeta {
    /// Extended object type name.
    pub name: String,
    /// Additional implemented interfaces.
    pub implements: Vec<String>,
    /// Additional applied directives.
    pub directives: Vec<DirectiveMeta>,
    /// Additional fields.
    pub fields: Vec<FieldMeta>,
}

impl ObjectExtensionMeta {
    /// Create an empty object type extension descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            implements: Vec::new(),
            directives: Vec::new(),
            fields: Vec::new(),
        }
    }

    /// Add an implemented interface.
    pub fn implements(mut self, interface: impl Into<String>) -> Self {
        self.implements.push(interface.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    /// Add a field.
    pub fn field(mut self, field: FieldMeta) -> Self {
        self.fields.push(field);
        self
    }
}

/// Metadata for a GraphQL `input` object type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputObjectMeta {
    /// Input object name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Applied directives (for example `@oneOf`).
    pub directives: Vec<DirectiveMeta>,
    /// Input fields.
    pub fields: Vec<InputValueMeta>,
}

impl InputObjectMeta {
    /// Create an empty input object descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            directives: Vec::new(),
            fields: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    /// Add an input field.
    pub fn field(mut self, field: InputValueMeta) -> Self {
        self.fields.push(field);
        self
    }
}

/// Metadata for a single GraphQL enum value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumValueMeta {
    /// Enum value name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Applied directives.
    pub directives: Vec<DirectiveMeta>,
}

impl EnumValueMeta {
    /// Create an enum value descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            directives: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    fn to_ast(&self) -> ast::EnumValueDefinition {
        ast::EnumValueDefinition {
            description: ast_description(self.description.as_deref()),
            name: ast_name(&self.name),
            directives: self.directives.iter().map(DirectiveMeta::to_ast).collect(),
            span: Span::default(),
        }
    }
}

/// Metadata for a GraphQL `enum` type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumMeta {
    /// Enum type name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Applied directives.
    pub directives: Vec<DirectiveMeta>,
    /// Enum values.
    pub values: Vec<EnumValueMeta>,
}

impl EnumMeta {
    /// Create an empty enum descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            directives: Vec::new(),
            values: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    /// Add an enum value.
    pub fn value(mut self, value: EnumValueMeta) -> Self {
        self.values.push(value);
        self
    }
}

/// Metadata for a GraphQL `union` type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionMeta {
    /// Union type name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Applied directives.
    pub directives: Vec<DirectiveMeta>,
    /// Member object type names.
    pub members: Vec<String>,
}

impl UnionMeta {
    /// Create an empty union descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            directives: Vec::new(),
            members: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    /// Add a member object type name.
    pub fn member(mut self, member: impl Into<String>) -> Self {
        self.members.push(member.into());
        self
    }
}

/// Metadata for a GraphQL `interface` type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceMeta {
    /// Interface name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Parent interface names.
    pub implements: Vec<String>,
    /// Applied directives.
    pub directives: Vec<DirectiveMeta>,
    /// Interface fields.
    pub fields: Vec<FieldMeta>,
}

impl InterfaceMeta {
    /// Create an empty interface descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            implements: Vec::new(),
            directives: Vec::new(),
            fields: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Add a parent interface name.
    pub fn implements(mut self, interface: impl Into<String>) -> Self {
        self.implements.push(interface.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }

    /// Add a field.
    pub fn field(mut self, field: FieldMeta) -> Self {
        self.fields.push(field);
        self
    }
}

/// Metadata for a custom GraphQL `scalar` type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalarMeta {
    /// Scalar type name.
    pub name: String,
    /// Optional GraphQL description.
    pub description: Option<String>,
    /// Applied directives (for example `@specifiedBy`).
    pub directives: Vec<DirectiveMeta>,
}

impl ScalarMeta {
    /// Create a scalar descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            directives: Vec::new(),
        }
    }

    /// Set the GraphQL description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Attach a directive.
    pub fn directive(mut self, directive: DirectiveMeta) -> Self {
        self.directives.push(directive);
        self
    }
}

/// Pending computed fields/directives/interfaces to merge into an object
/// definition (from `#[object(complex)]` or `#[derive(Interface)]`).
#[derive(Default)]
struct ObjectAugmentation {
    fields: Vec<FieldMeta>,
    directives: Vec<DirectiveMeta>,
    implements: Vec<String>,
}

/// Collects GraphQL type definitions, extensions, federation directive imports,
/// and [`ServerBuilder`] registrations while walking a Rust type graph.
#[derive(Default)]
pub struct TypeRegistry {
    /// Types whose registration has already started (cycle guard for recursive types).
    seen: HashSet<String>,
    /// Definitions in deterministic registration order.
    definitions: Vec<ast::Definition>,
    /// Index of object definitions by name in `definitions` for in-place augmentation.
    object_indices: HashMap<String, usize>,
    /// Augmentations queued before the target object definition was inserted.
    pending_augmentations: HashMap<String, ObjectAugmentation>,
    /// Deferred `ServerBuilder` registration callbacks.
    registrations: Vec<BuilderStep>,
    /// Root operation type names (set by `CodeFirstSchemaBuilder`).
    query_type: Option<String>,
    mutation_type: Option<String>,
    subscription_type: Option<String>,
    /// Explicit federation version, if requested.
    federation: Option<FederationVersion>,
    /// When `true`, suppress automatic `extend schema @link(...)` emission.
    suppress_federation_link: bool,
    /// Federation directives encountered on registered types/fields (e.g. `"@key"`).
    federation_imports: Vec<String>,
    federation_import_set: HashSet<String>,
}

impl TypeRegistry {
    /// Create an empty `TypeRegistry`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark `type_name` as being registered.
    ///
    /// Returns `true` the first time `type_name` is seen and `false` on
    /// subsequent calls. Call this at the top of [`crate::GraphQLType::register`]
    /// before registering field types so recursive types terminate cleanly.
    pub fn begin_type(&mut self, type_name: &str) -> bool {
        self.seen.insert(type_name.to_owned())
    }

    /// Check whether `type_name` has already been registered.
    pub fn has_type(&self, type_name: &str) -> bool {
        self.seen.contains(type_name)
    }

    /// Record a federation directive import (for example `"@key"`).
    pub fn record_federation_import(&mut self, import: impl Into<String>) {
        let import = import.into();
        if self.federation_import_set.insert(import.clone()) {
            self.federation_imports.push(import);
        }
    }

    fn record_directives(&mut self, directives: &[DirectiveMeta]) {
        for d in directives {
            if d.federation_import {
                self.record_federation_import(format!("@{}", d.name));
            }
        }
    }

    fn record_field_directives(&mut self, fields: &[FieldMeta]) {
        for f in fields {
            self.record_directives(&f.directives);
            for a in &f.arguments {
                self.record_directives(&a.directives);
            }
        }
    }

    /// Set the root `Query` type name.
    pub fn set_query_type(&mut self, name: impl Into<String>) {
        self.query_type = Some(name.into());
    }

    /// Set the root `Mutation` type name.
    pub fn set_mutation_type(&mut self, name: impl Into<String>) {
        self.mutation_type = Some(name.into());
    }

    /// Set the root `Subscription` type name.
    pub fn set_subscription_type(&mut self, name: impl Into<String>) {
        self.subscription_type = Some(name.into());
    }

    /// Explicitly enable Apollo Federation 2 `@link` emission with `version`.
    pub fn set_federation(&mut self, version: FederationVersion) {
        self.federation = Some(version);
    }

    /// Suppress automatic `extend schema @link(...)` emission (useful in hybrid
    /// subgraphs where an SDL file already carries the `@link` directive).
    pub fn disable_federation_link(&mut self) {
        self.suppress_federation_link = true;
    }

    /// Register a GraphQL object type definition.
    pub fn register_object(&mut self, mut meta: ObjectMeta) {
        self.record_directives(&meta.directives);
        self.record_field_directives(&meta.fields);

        // Apply any augmentations queued before this object was inserted.
        if let Some(pending) = self.pending_augmentations.remove(&meta.name) {
            self.record_directives(&pending.directives);
            self.record_field_directives(&pending.fields);
            meta.fields.extend(pending.fields);
            meta.directives.extend(pending.directives);
            for iface in pending.implements {
                if !meta.implements.contains(&iface) {
                    meta.implements.push(iface);
                }
            }
        }

        let name = meta.name.clone();
        let def = ast::Definition::Type(ast::TypeDefinition::Object(ast::ObjectTypeDefinition {
            description: ast_description(meta.description.as_deref()),
            name: ast_name(&meta.name),
            implements: meta.implements.iter().map(|i| ast_name(i)).collect(),
            directives: meta.directives.iter().map(DirectiveMeta::to_ast).collect(),
            fields: meta.fields.iter().map(FieldMeta::to_ast).collect(),
            span: Span::default(),
        }));

        if let Some(&idx) = self.object_indices.get(&name) {
            self.definitions[idx] = def;
        } else {
            let idx = self.definitions.len();
            self.definitions.push(def);
            self.object_indices.insert(name, idx);
        }
    }

    /// Merge computed fields, directives, and implemented interfaces into an
    /// existing (or soon-to-be-registered) object type definition.
    ///
    /// Used by `#[object(complex)]` so computed fields live directly inside
    /// `type Product { ... }` rather than in a separate `extend type`.
    pub fn augment_object(
        &mut self,
        type_name: &str,
        fields: Vec<FieldMeta>,
        directives: Vec<DirectiveMeta>,
        implements: Vec<String>,
    ) {
        self.record_directives(&directives);
        self.record_field_directives(&fields);

        if let Some(&idx) = self.object_indices.get(type_name)
            && let ast::Definition::Type(ast::TypeDefinition::Object(obj)) =
                &mut self.definitions[idx]
        {
            obj.fields.extend(fields.iter().map(FieldMeta::to_ast));
            obj.directives
                .extend(directives.iter().map(DirectiveMeta::to_ast));
            for iface in implements {
                if !obj.implements.iter().any(|n| n.as_str() == iface) {
                    obj.implements.push(ast_name(&iface));
                }
            }
            return;
        }

        let entry = self
            .pending_augmentations
            .entry(type_name.to_owned())
            .or_default();
        entry.fields.extend(fields);
        entry.directives.extend(directives);
        for iface in implements {
            if !entry.implements.contains(&iface) {
                entry.implements.push(iface);
            }
        }
    }

    /// Record that `object_name` implements `interface_name`.
    pub fn add_interface_impl(
        &mut self,
        object_name: impl Into<String>,
        interface_name: impl Into<String>,
    ) {
        let object_name = object_name.into();
        let interface_name = interface_name.into();
        self.augment_object(&object_name, Vec::new(), Vec::new(), vec![interface_name]);
    }

    /// Register an `extend type Name { ... }` extension (for hybrid subgraphs).
    #[allow(clippy::needless_pass_by_value)]
    pub fn register_object_extension(&mut self, meta: ObjectExtensionMeta) {
        self.record_directives(&meta.directives);
        self.record_field_directives(&meta.fields);

        self.definitions
            .push(ast::Definition::TypeExtension(ast::TypeExtension::Object(
                ast::ObjectTypeExtension {
                    name: ast_name(&meta.name),
                    implements: meta.implements.iter().map(|i| ast_name(i)).collect(),
                    directives: meta.directives.iter().map(DirectiveMeta::to_ast).collect(),
                    fields: meta.fields.iter().map(FieldMeta::to_ast).collect(),
                    span: Span::default(),
                },
            )));
    }

    /// Register a GraphQL `input` object type definition.
    #[allow(clippy::needless_pass_by_value)]
    pub fn register_input_object(&mut self, meta: InputObjectMeta) {
        self.record_directives(&meta.directives);
        for f in &meta.fields {
            self.record_directives(&f.directives);
        }

        self.definitions
            .push(ast::Definition::Type(ast::TypeDefinition::InputObject(
                ast::InputObjectTypeDefinition {
                    description: ast_description(meta.description.as_deref()),
                    name: ast_name(&meta.name),
                    directives: meta.directives.iter().map(DirectiveMeta::to_ast).collect(),
                    fields: meta.fields.iter().map(InputValueMeta::to_ast).collect(),
                    span: Span::default(),
                },
            )));
    }

    /// Register a GraphQL `enum` type definition.
    #[allow(clippy::needless_pass_by_value)]
    pub fn register_enum(&mut self, meta: EnumMeta) {
        self.record_directives(&meta.directives);
        for v in &meta.values {
            self.record_directives(&v.directives);
        }

        self.definitions
            .push(ast::Definition::Type(ast::TypeDefinition::Enum(
                ast::EnumTypeDefinition {
                    description: ast_description(meta.description.as_deref()),
                    name: ast_name(&meta.name),
                    directives: meta.directives.iter().map(DirectiveMeta::to_ast).collect(),
                    values: meta.values.iter().map(EnumValueMeta::to_ast).collect(),
                    span: Span::default(),
                },
            )));
    }

    /// Register a GraphQL `union` type definition.
    #[allow(clippy::needless_pass_by_value)]
    pub fn register_union(&mut self, meta: UnionMeta) {
        self.record_directives(&meta.directives);

        self.definitions
            .push(ast::Definition::Type(ast::TypeDefinition::Union(
                ast::UnionTypeDefinition {
                    description: ast_description(meta.description.as_deref()),
                    name: ast_name(&meta.name),
                    directives: meta.directives.iter().map(DirectiveMeta::to_ast).collect(),
                    member_types: meta.members.iter().map(|m| ast_name(m)).collect(),
                    span: Span::default(),
                },
            )));
    }

    /// Register a GraphQL `interface` type definition.
    #[allow(clippy::needless_pass_by_value)]
    pub fn register_interface(&mut self, meta: InterfaceMeta) {
        self.record_directives(&meta.directives);
        self.record_field_directives(&meta.fields);

        self.definitions
            .push(ast::Definition::Type(ast::TypeDefinition::Interface(
                ast::InterfaceTypeDefinition {
                    description: ast_description(meta.description.as_deref()),
                    name: ast_name(&meta.name),
                    implements: meta.implements.iter().map(|i| ast_name(i)).collect(),
                    directives: meta.directives.iter().map(DirectiveMeta::to_ast).collect(),
                    fields: meta.fields.iter().map(FieldMeta::to_ast).collect(),
                    span: Span::default(),
                },
            )));
    }

    /// Register a custom GraphQL `scalar` type definition.
    #[allow(clippy::needless_pass_by_value)]
    pub fn register_scalar(&mut self, meta: ScalarMeta) {
        self.record_directives(&meta.directives);

        self.definitions
            .push(ast::Definition::Type(ast::TypeDefinition::Scalar(
                ast::ScalarTypeDefinition {
                    description: ast_description(meta.description.as_deref()),
                    name: ast_name(&meta.name),
                    directives: meta.directives.iter().map(DirectiveMeta::to_ast).collect(),
                    span: Span::default(),
                },
            )));
    }

    /// Add an arbitrary AST definition (for example a custom `directive @auth ...`
    /// definition).
    pub fn add_definition(&mut self, def: ast::Definition) {
        self.definitions.push(def);
    }

    /// Queue a [`ServerBuilder`] registration (resolver, entity, scalar, etc.).
    pub fn add_registration(&mut self, registration: impl Registration + 'static) {
        self.registrations
            .push(Box::new(move |b| registration.register(b)));
    }

    /// Finalize the registry into a type-system [`ast::Document`] and its
    /// queued [`ServerBuilder`] registrations.
    pub(crate) fn into_parts(self) -> (ast::Document, Vec<BuilderStep>) {
        let mut definitions = Vec::with_capacity(self.definitions.len() + 2);

        // Emit `extend schema @link(...)` when federation is enabled explicitly
        // or detected from federation directives on any registered type/field.
        let emit_link = !self.suppress_federation_link
            && (self.federation.is_some() || !self.federation_imports.is_empty());
        if emit_link {
            let version = self.federation.unwrap_or_default();
            let mut link = DirectiveMeta::new("link").string_arg("url", version.url());
            if !self.federation_imports.is_empty() {
                let items = self
                    .federation_imports
                    .iter()
                    .map(|imp| ast_string(imp.as_str()))
                    .collect();
                link = link.arg(
                    "import",
                    ast::Value::new(ast::ValueKind::List(items), Span::default()),
                );
            }
            definitions.push(ast::Definition::SchemaExtension(ast::SchemaExtension {
                directives: vec![link.to_ast()],
                root_operation_types: Vec::new(),
                span: Span::default(),
            }));
        }

        // Emit `schema { ... }` when any root operation uses a non-default name.
        let needs_schema_def = self.query_type.as_deref().is_some_and(|n| n != "Query")
            || self
                .mutation_type
                .as_deref()
                .is_some_and(|n| n != "Mutation")
            || self
                .subscription_type
                .as_deref()
                .is_some_and(|n| n != "Subscription");
        if needs_schema_def {
            let mut roots = Vec::new();
            if let Some(q) = &self.query_type {
                roots.push(ast::RootOperationTypeDefinition {
                    operation_type: OperationType::Query,
                    named_type: ast_name(q),
                    span: Span::default(),
                });
            }
            if let Some(m) = &self.mutation_type {
                roots.push(ast::RootOperationTypeDefinition {
                    operation_type: OperationType::Mutation,
                    named_type: ast_name(m),
                    span: Span::default(),
                });
            }
            if let Some(s) = &self.subscription_type {
                roots.push(ast::RootOperationTypeDefinition {
                    operation_type: OperationType::Subscription,
                    named_type: ast_name(s),
                    span: Span::default(),
                });
            }
            definitions.push(ast::Definition::Schema(ast::SchemaDefinition {
                description: None,
                directives: Vec::new(),
                root_operation_types: roots,
                span: Span::default(),
            }));
        }

        definitions.extend(self.definitions);

        let doc = ast::Document {
            definitions,
            span: Span::default(),
        };
        (doc, self.registrations)
    }
}
