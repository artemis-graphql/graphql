//! GraphQL type system definitions, schema representation, and scalar coercion hooks.

use std::fmt;
use std::sync::Arc;

use artemis_parser as ast;

use crate::error::FieldError;
use crate::map::OrderedMap;
use crate::resolver::ResolverRegistry;
use crate::value::Value;

/// A GraphQL type reference (`Named`, `[T]`, `T!`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeRef {
    /// Named type (`String`, `User`, etc.).
    Named(String),
    /// List type (`[T]`).
    List(Box<TypeRef>),
    /// Non-null type (`T!`).
    NonNull(Box<TypeRef>),
}

impl TypeRef {
    /// Create a named type reference.
    pub fn named(name: impl Into<String>) -> Self {
        Self::Named(name.into())
    }

    /// Wrap this type in a list (`[Self]`).
    pub fn list(inner: Self) -> Self {
        Self::List(Box::new(inner))
    }

    /// Wrap this type in a non-null wrapper (`Self!`).
    pub fn non_null(inner: Self) -> Self {
        Self::NonNull(Box::new(inner))
    }

    /// Convert an AST [`ast::Type`] into a [`TypeRef`].
    pub fn from_ast(ty: &ast::Type) -> Self {
        match ty {
            ast::Type::Named(n) => Self::Named(n.as_str().to_owned()),
            ast::Type::NonNullNamed { name, .. } => {
                Self::NonNull(Box::new(Self::Named(name.as_str().to_owned())))
            }
            ast::Type::List { inner, .. } => Self::List(Box::new(Self::from_ast(inner))),
            ast::Type::NonNullList { inner, .. } => {
                Self::NonNull(Box::new(Self::List(Box::new(Self::from_ast(inner)))))
            }
        }
    }

    /// Convert an owned AST [`ast::Type`] into a [`TypeRef`] without cloning type names.
    pub(crate) fn from_ast_owned(ty: ast::Type) -> Self {
        match ty {
            ast::Type::Named(n) => Self::Named(String::from(n.value)),
            ast::Type::NonNullNamed { name, .. } => {
                Self::NonNull(Box::new(Self::Named(String::from(name.value))))
            }
            ast::Type::List { inner, .. } => Self::List(Box::new(Self::from_ast_owned(*inner))),
            ast::Type::NonNullList { inner, .. } => {
                Self::NonNull(Box::new(Self::List(Box::new(Self::from_ast_owned(*inner)))))
            }
        }
    }

    /// Return the innermost named type name.
    pub fn named_type(&self) -> &str {
        match self {
            Self::Named(n) => n,
            Self::List(inner) | Self::NonNull(inner) => inner.named_type(),
        }
    }

    /// Return `true` if the outermost wrapper is [`TypeRef::NonNull`].
    #[inline]
    pub const fn is_non_null(&self) -> bool {
        matches!(self, Self::NonNull(_))
    }

    /// Return `true` if the outermost wrapper is [`TypeRef::List`].
    #[inline]
    pub const fn is_list(&self) -> bool {
        matches!(self, Self::List(_))
    }

    /// Unwrap one layer of `NonNull`, if present.
    #[inline]
    pub fn nullable_type(&self) -> &Self {
        match self {
            Self::NonNull(inner) => inner,
            other => other,
        }
    }
}

impl fmt::Display for TypeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named(n) => f.write_str(n),
            Self::List(inner) => write!(f, "[{inner}]"),
            Self::NonNull(inner) => write!(f, "{inner}!"),
        }
    }
}

/// Custom coercion behavior for a GraphQL scalar type.
pub trait ScalarCoercer: Send + Sync {
    /// Coerce a runtime resolver return value into its serialized GraphQL representation.
    fn serialize(&self, value: &Value) -> Result<Value, FieldError>;

    /// Coerce an external input variable value into the scalar's internal representation.
    fn parse_value(&self, value: &Value) -> Result<Value, FieldError>;

    /// Coerce a constant GraphQL AST literal into the scalar's internal representation.
    fn parse_literal(&self, literal: &ast::Value) -> Result<Value, FieldError> {
        let Some(val) = Value::from_const_ast(literal) else {
            return Err(FieldError::new("expected constant scalar literal"));
        };
        self.parse_value(&val)
    }
}

/// A directive applied to a schema definition (type, field, arg, enum value, etc.).
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedDirective {
    /// Directive name (without `@`).
    pub name: String,
    /// Raw AST arguments preserved for schema inspection / federation extensions.
    pub arguments: OrderedMap<String, Value>,
}

/// Deprecation metadata parsed from `@deprecated(reason: ...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deprecation {
    /// Optional deprecation reason (defaults to `"No longer supported"`).
    pub reason: Option<String>,
}

/// Definition of a GraphQL scalar type.
#[derive(Clone)]
pub struct ScalarType {
    /// Scalar type name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Optional `@specifiedBy(url: ...)` URL.
    pub specified_by_url: Option<String>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
    /// Optional custom coercer (built-in scalars are handled directly by the engine).
    pub coercer: Option<Arc<dyn ScalarCoercer>>,
}

impl fmt::Debug for ScalarType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScalarType")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("specified_by_url", &self.specified_by_url)
            .field("directives", &self.directives)
            .field("coercer", &self.coercer.as_ref().map(|_| ".."))
            .finish()
    }
}

/// Definition of a GraphQL object type (`type Name ...`).
#[derive(Debug, Clone)]
pub struct ObjectType {
    /// Object type name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Implemented interface names in declaration order.
    pub interfaces: Vec<String>,
    /// Field definitions in declaration order.
    pub fields: OrderedMap<String, FieldDef>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// Definition of a GraphQL interface type (`interface Name ...`).
#[derive(Debug, Clone)]
pub struct InterfaceType {
    /// Interface type name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Implemented parent interface names in declaration order.
    pub interfaces: Vec<String>,
    /// Field definitions in declaration order.
    pub fields: OrderedMap<String, FieldDef>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// Definition of a GraphQL union type (`union Name = A | B`).
#[derive(Debug, Clone)]
pub struct UnionType {
    /// Union type name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Member object type names in declaration order.
    pub possible_types: Vec<String>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// Definition of a GraphQL enum type (`enum Name { ... }`).
#[derive(Debug, Clone)]
pub struct EnumType {
    /// Enum type name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Enum values in declaration order.
    pub values: OrderedMap<String, EnumValueDef>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// A single enum value definition.
#[derive(Debug, Clone)]
pub struct EnumValueDef {
    /// Enum value identifier.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Deprecation metadata if `@deprecated` is applied.
    pub deprecation: Option<Deprecation>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// Definition of a GraphQL input object type (`input Name { ... }`).
#[derive(Debug, Clone)]
pub struct InputObjectType {
    /// Input object type name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Whether the `@oneOf` directive is applied.
    pub is_one_of: bool,
    /// Input fields in declaration order.
    pub fields: OrderedMap<String, InputValueDef>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// Definition of a field on an [`ObjectType`] or [`InterfaceType`].
#[derive(Debug, Clone)]
pub struct FieldDef {
    /// Field name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Argument definitions in declaration order.
    pub arguments: OrderedMap<String, InputValueDef>,
    /// Return type.
    pub ty: TypeRef,
    /// Deprecation metadata if `@deprecated` is applied.
    pub deprecation: Option<Deprecation>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// Definition of an input value (field argument, directive argument, or input object field).
#[derive(Debug, Clone)]
pub struct InputValueDef {
    /// Input value name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Input type.
    pub ty: TypeRef,
    /// Optional default value (preserved as both AST for introspection printing and runtime Value).
    pub default_value: Option<Value>,
    /// Original AST default value literal (if defined in SDL) for exact introspection printing.
    pub default_value_ast: Option<ast::Value>,
    /// Deprecation metadata if `@deprecated` is applied.
    pub deprecation: Option<Deprecation>,
    /// Applied directives.
    pub directives: Vec<AppliedDirective>,
}

/// Definition of a GraphQL directive (`directive @name ... on LOCATIONS`).
#[derive(Debug, Clone)]
pub struct DirectiveDef {
    /// Directive name (without `@`).
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Argument definitions in declaration order.
    pub arguments: OrderedMap<String, InputValueDef>,
    /// Whether the directive is `repeatable`.
    pub is_repeatable: bool,
    /// Allowed directive locations.
    pub locations: Vec<ast::DirectiveLocationKind>,
}

/// Any named GraphQL type definition in a [`Schema`].
#[derive(Debug, Clone)]
pub enum TypeDef {
    /// Scalar type.
    Scalar(ScalarType),
    /// Object type.
    Object(ObjectType),
    /// Interface type.
    Interface(InterfaceType),
    /// Union type.
    Union(UnionType),
    /// Enum type.
    Enum(EnumType),
    /// Input object type.
    InputObject(InputObjectType),
}

impl TypeDef {
    /// Return the type's name.
    pub fn name(&self) -> &str {
        match self {
            Self::Scalar(t) => &t.name,
            Self::Object(t) => &t.name,
            Self::Interface(t) => &t.name,
            Self::Union(t) => &t.name,
            Self::Enum(t) => &t.name,
            Self::InputObject(t) => &t.name,
        }
    }

    /// Return the type's optional description.
    pub fn description(&self) -> Option<&str> {
        match self {
            Self::Scalar(t) => t.description.as_deref(),
            Self::Object(t) => t.description.as_deref(),
            Self::Interface(t) => t.description.as_deref(),
            Self::Union(t) => t.description.as_deref(),
            Self::Enum(t) => t.description.as_deref(),
            Self::InputObject(t) => t.description.as_deref(),
        }
    }

    /// Return the GraphQL introspection `__TypeKind` string name.
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Scalar(_) => "SCALAR",
            Self::Object(_) => "OBJECT",
            Self::Interface(_) => "INTERFACE",
            Self::Union(_) => "UNION",
            Self::Enum(_) => "ENUM",
            Self::InputObject(_) => "INPUT_OBJECT",
        }
    }

    /// Return `true` if this is a valid GraphQL input type (`Scalar`, `Enum`, `InputObject`).
    #[inline]
    pub const fn is_input_type(&self) -> bool {
        matches!(self, Self::Scalar(_) | Self::Enum(_) | Self::InputObject(_))
    }

    /// Return `true` if this is a valid GraphQL output type (Scalar, Object, Interface, Union, Enum).
    #[inline]
    pub const fn is_output_type(&self) -> bool {
        !matches!(self, Self::InputObject(_))
    }

    /// Return `true` if this is a leaf type (Scalar or Enum).
    #[inline]
    pub const fn is_leaf_type(&self) -> bool {
        matches!(self, Self::Scalar(_) | Self::Enum(_))
    }

    /// Return `true` if this is a composite type (Object, Interface, or Union).
    #[inline]
    pub const fn is_composite_type(&self) -> bool {
        matches!(self, Self::Object(_) | Self::Interface(_) | Self::Union(_))
    }

    /// Return `true` if this is an abstract type (Interface or Union).
    #[inline]
    pub const fn is_abstract_type(&self) -> bool {
        matches!(self, Self::Interface(_) | Self::Union(_))
    }

    /// Return the inner [`ObjectType`] if this is an object type.
    pub const fn as_object(&self) -> Option<&ObjectType> {
        match self {
            Self::Object(o) => Some(o),
            _ => None,
        }
    }

    /// Return the inner [`InterfaceType`] if this is an interface type.
    pub const fn as_interface(&self) -> Option<&InterfaceType> {
        match self {
            Self::Interface(i) => Some(i),
            _ => None,
        }
    }

    /// Return the inner [`UnionType`] if this is a union type.
    pub const fn as_union(&self) -> Option<&UnionType> {
        match self {
            Self::Union(u) => Some(u),
            _ => None,
        }
    }

    /// Return the inner [`EnumType`] if this is an enum type.
    pub const fn as_enum(&self) -> Option<&EnumType> {
        match self {
            Self::Enum(e) => Some(e),
            _ => None,
        }
    }

    /// Return the inner [`InputObjectType`] if this is an input object type.
    pub const fn as_input_object(&self) -> Option<&InputObjectType> {
        match self {
            Self::InputObject(i) => Some(i),
            _ => None,
        }
    }

    /// Return the inner [`ScalarType`] if this is a scalar type.
    pub const fn as_scalar(&self) -> Option<&ScalarType> {
        match self {
            Self::Scalar(s) => Some(s),
            _ => None,
        }
    }

    /// Return the field map if this type has output fields (`Object` or `Interface`).
    pub const fn fields(&self) -> Option<&OrderedMap<String, FieldDef>> {
        match self {
            Self::Object(o) => Some(&o.fields),
            Self::Interface(i) => Some(&i.fields),
            _ => None,
        }
    }
}

/// A validated, executable GraphQL schema.
#[derive(Debug, Clone)]
pub struct Schema {
    /// Optional schema description.
    pub(crate) description: Option<String>,
    /// Root query object type name.
    pub(crate) query_type: String,
    /// Optional root mutation object type name.
    pub(crate) mutation_type: Option<String>,
    /// Optional root subscription object type name.
    pub(crate) subscription_type: Option<String>,
    /// All named types (including built-in scalars and introspection types).
    pub(crate) types: OrderedMap<String, TypeDef>,
    /// All directives (including built-in directives).
    pub(crate) directives: OrderedMap<String, DirectiveDef>,
    /// Directives applied directly to the `schema` definition.
    pub(crate) applied_directives: Vec<AppliedDirective>,
    /// Precomputed map from abstract type (Interface or Union) -> concrete Object type names.
    pub(crate) implementations_objects: OrderedMap<String, Vec<String>>,
    /// Precomputed map from interface -> implementing interface names.
    pub(crate) implementations_interfaces: OrderedMap<String, Vec<String>>,
    /// Precomputed fast membership set for abstract types with > 12 possible types.
    pub(crate) possible_type_sets: OrderedMap<String, OrderedMap<String, ()>>,
    /// Attached field & type resolvers.
    pub(crate) resolvers: ResolverRegistry,
    /// `true` when the schema declares the built-in `@defer` and `@stream`
    /// directives ([`SchemaBuilder::incremental_delivery`](crate::SchemaBuilder::incremental_delivery)).
    pub(crate) incremental_delivery: bool,
}

impl Schema {
    /// Build and validate a [`Schema`] from a GraphQL SDL string.
    pub fn from_sdl(sdl: &str) -> Result<Self, crate::error::SchemaError> {
        crate::schema_builder::build_schema_from_sdl(sdl)
    }

    /// Build and validate a [`Schema`] from a parsed [`ast::Document`].
    pub fn from_ast(document: &ast::Document) -> Result<Self, crate::error::SchemaError> {
        crate::schema_builder::build_schema_from_ast(document)
    }

    /// Start a programmatic [`crate::SchemaBuilder`].
    pub fn builder() -> crate::schema_builder::SchemaBuilder {
        crate::schema_builder::SchemaBuilder::new()
    }

    /// Optional schema description.
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Root query object type name.
    pub fn query_type_name(&self) -> &str {
        &self.query_type
    }

    /// Root query [`ObjectType`].
    pub fn query_type(&self) -> &ObjectType {
        self.types
            .get(&self.query_type)
            .and_then(TypeDef::as_object)
            .expect("validated schema always has a query object type")
    }

    /// Optional root mutation object type name.
    pub fn mutation_type_name(&self) -> Option<&str> {
        self.mutation_type.as_deref()
    }

    /// Optional root mutation [`ObjectType`].
    pub fn mutation_type(&self) -> Option<&ObjectType> {
        self.mutation_type
            .as_deref()
            .and_then(|name| self.types.get(name))
            .and_then(TypeDef::as_object)
    }

    /// Optional root subscription object type name.
    pub fn subscription_type_name(&self) -> Option<&str> {
        self.subscription_type.as_deref()
    }

    /// Optional root subscription [`ObjectType`].
    pub fn subscription_type(&self) -> Option<&ObjectType> {
        self.subscription_type
            .as_deref()
            .and_then(|name| self.types.get(name))
            .and_then(TypeDef::as_object)
    }

    /// Return the root [`ObjectType`] for the given [`ast::OperationType`].
    pub fn root_type(&self, op: ast::OperationType) -> Option<&ObjectType> {
        match op {
            ast::OperationType::Query => Some(self.query_type()),
            ast::OperationType::Mutation => self.mutation_type(),
            ast::OperationType::Subscription => self.subscription_type(),
        }
    }

    /// Return the root [`TypeDef`] for the given [`ast::OperationType`].
    #[inline]
    pub(crate) fn root_type_def(&self, op: ast::OperationType) -> Option<&TypeDef> {
        let name = match op {
            ast::OperationType::Query => self.query_type.as_str(),
            ast::OperationType::Mutation => self.mutation_type.as_deref()?,
            ast::OperationType::Subscription => self.subscription_type.as_deref()?,
        };
        self.types
            .get(name)
            .filter(|td| matches!(td, TypeDef::Object(_)))
    }

    /// Look up any named type in the schema (including built-ins and introspection types).
    #[inline]
    pub fn get_type(&self, name: &str) -> Option<&TypeDef> {
        self.types.get(name)
    }

    /// Look up a named type together with its stable index in `self.types`.
    #[inline]
    pub(crate) fn get_type_indexed(&self, name: &str) -> Option<(u32, &TypeDef)> {
        let (idx, td) = self.types.get_full(name)?;
        Some((u32::try_from(idx).ok()?, td))
    }

    /// Access a [`TypeDef`] directly by its index from [`Schema::get_type_indexed`].
    #[inline]
    pub(crate) fn type_at(&self, idx: u32) -> &TypeDef {
        &self.types.as_slice()[idx as usize].1
    }

    /// Access an [`ObjectType`] directly by its index from [`Schema::get_type_indexed`].
    #[inline]
    pub(crate) fn object_at(&self, idx: u32) -> &ObjectType {
        match self.type_at(idx) {
            TypeDef::Object(obj) => obj,
            _ => unreachable!("compiled plan type_idx always points at an ObjectType"),
        }
    }

    /// All named types in the schema in declaration order.
    pub fn types(&self) -> &OrderedMap<String, TypeDef> {
        &self.types
    }

    /// Look up a directive definition by name.
    #[inline]
    pub fn get_directive(&self, name: &str) -> Option<&DirectiveDef> {
        self.directives.get(name)
    }

    /// All directive definitions in the schema.
    pub fn directives(&self) -> &OrderedMap<String, DirectiveDef> {
        &self.directives
    }

    /// `true` when the schema supports incremental delivery: it declares the
    /// built-in `@defer` and `@stream` directives (opted in with
    /// [`SchemaBuilder::incremental_delivery`](crate::SchemaBuilder::incremental_delivery)),
    /// so documents may use them and [`crate::execute_incremental`] delivers
    /// deferred fragments and streamed list items as separate payloads.
    ///
    /// ```
    /// use artemis_core::SchemaBuilder;
    ///
    /// let plain = SchemaBuilder::new().add_sdl("type Query { a: Int }").build().unwrap();
    /// assert!(!plain.supports_incremental_delivery());
    /// assert!(plain.get_directive("defer").is_none());
    ///
    /// let incremental = SchemaBuilder::new()
    ///     .add_sdl("type Query { a: Int }")
    ///     .incremental_delivery(true)
    ///     .build()
    ///     .unwrap();
    /// assert!(incremental.supports_incremental_delivery());
    /// assert!(incremental.get_directive("stream").is_some());
    /// ```
    #[inline]
    pub const fn supports_incremental_delivery(&self) -> bool {
        self.incremental_delivery
    }

    /// Directives applied directly to the `schema` definition.
    pub fn schema_directives(&self) -> &[AppliedDirective] {
        &self.applied_directives
    }

    /// Access the schema's attached [`ResolverRegistry`].
    pub fn resolvers(&self) -> &ResolverRegistry {
        &self.resolvers
    }

    /// Mutably access the schema's attached [`ResolverRegistry`].
    pub fn resolvers_mut(&mut self) -> &mut ResolverRegistry {
        &mut self.resolvers
    }

    /// Return a new schema with the provided [`ResolverRegistry`] attached.
    pub fn with_resolvers(mut self, resolvers: ResolverRegistry) -> Self {
        self.resolvers = resolvers;
        self
    }

    /// Return all concrete [`ObjectType`] names that implement/belong to `abstract_type`.
    pub fn possible_types(&self, abstract_type: &str) -> &[String] {
        self.implementations_objects
            .get(abstract_type)
            .map_or(&[], Vec::as_slice)
    }

    /// Return all interface names that implement `interface_name`.
    pub fn implementing_interfaces(&self, interface_name: &str) -> &[String] {
        self.implementations_interfaces
            .get(interface_name)
            .map_or(&[], Vec::as_slice)
    }

    /// Return `true` if `concrete_type` is a possible concrete object type of `abstract_type`.
    pub fn is_possible_type(&self, abstract_type: &str, concrete_type: &str) -> bool {
        if let Some(set) = self.possible_type_sets.get(abstract_type) {
            return set.contains_key(concrete_type);
        }
        self.possible_types(abstract_type)
            .iter()
            .any(|t| t == concrete_type)
    }

    /// Return `true` if `maybe_subtype` is equal to or a GraphQL subtype of `super_type`
    /// (GraphQL spec `IsTypeSubTypeOf`).
    pub fn is_subtype(&self, maybe_subtype: &TypeRef, super_type: &TypeRef) -> bool {
        if maybe_subtype == super_type {
            return true;
        }
        match (maybe_subtype, super_type) {
            (TypeRef::NonNull(sub_inner), TypeRef::NonNull(base_inner))
            | (TypeRef::List(sub_inner), TypeRef::List(base_inner)) => {
                self.is_subtype(sub_inner, base_inner)
            }
            (TypeRef::NonNull(sub_inner), base) => self.is_subtype(sub_inner, base),
            (TypeRef::Named(sub_name), TypeRef::Named(base_name)) => {
                if sub_name == base_name {
                    return true;
                }
                match self.get_type(base_name) {
                    Some(TypeDef::Union(_)) => self.is_possible_type(base_name, sub_name),
                    Some(TypeDef::Interface(_)) => match self.get_type(sub_name) {
                        Some(TypeDef::Object(obj)) => obj.interfaces.iter().any(|i| i == base_name),
                        Some(TypeDef::Interface(iface)) => {
                            iface.interfaces.iter().any(|i| i == base_name)
                        }
                        _ => false,
                    },
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Return `true` if two composite named types share at least one possible
    /// concrete object type (`DoTypesOverlap` in the GraphQL spec).
    pub fn do_types_overlap(&self, type_a: &str, type_b: &str) -> bool {
        if type_a == type_b {
            return true;
        }
        let (Some(a), Some(b)) = (self.get_type(type_a), self.get_type(type_b)) else {
            return false;
        };
        self.do_type_defs_overlap(a, b)
    }

    /// Fast variant of [`Schema::do_types_overlap`] when callers already hold `&TypeDef`.
    #[inline]
    pub(crate) fn do_type_defs_overlap(&self, a: &TypeDef, b: &TypeDef) -> bool {
        let type_a = a.name();
        let type_b = b.name();
        if type_a == type_b {
            return true;
        }
        match (a.is_abstract_type(), b.is_abstract_type()) {
            (true, true) => self
                .possible_types(type_a)
                .iter()
                .any(|concrete| self.is_possible_type(type_b, concrete)),
            (true, false) => self.is_possible_type(type_a, type_b),
            (false, true) => self.is_possible_type(type_b, type_a),
            (false, false) => false,
        }
    }

    /// Return `true` if `ty` resolves to an input type in this schema.
    pub fn is_input_type(&self, ty: &TypeRef) -> bool {
        self.get_type(ty.named_type())
            .is_some_and(TypeDef::is_input_type)
    }

    /// Return `true` if `ty` resolves to an output type in this schema.
    pub fn is_output_type(&self, ty: &TypeRef) -> bool {
        self.get_type(ty.named_type())
            .is_some_and(TypeDef::is_output_type)
    }

    /// Look up a field definition on `parent_type`, including meta-fields
    /// (`__typename` on any composite type; `__schema` and `__type` on the query root).
    pub fn get_field_def(
        &self,
        parent_type_name: &str,
        field_name: &str,
    ) -> Option<FieldDefRef<'_>> {
        self.get_field_def_borrowed(parent_type_name, field_name)
            .map(FieldDefRef::Borrowed)
    }

    /// Zero-allocation borrowed field definition lookup (including cached static
    /// meta-fields `__typename`, `__schema`, and `__type`).
    #[inline]
    pub(crate) fn get_field_def_borrowed(
        &self,
        parent_type_name: &str,
        field_name: &str,
    ) -> Option<&FieldDef> {
        if field_name.starts_with("__") {
            if field_name == "__typename" {
                let parent = self.get_type(parent_type_name)?;
                return parent
                    .is_composite_type()
                    .then(crate::introspection::typename_field_def);
            }
            if parent_type_name == self.query_type {
                if field_name == "__schema" {
                    return Some(crate::introspection::schema_field_def());
                }
                if field_name == "__type" {
                    return Some(crate::introspection::type_field_def());
                }
            }
        }
        let parent = self.get_type(parent_type_name)?;
        parent.fields().and_then(|fields| fields.get(field_name))
    }

    /// Fast field definition lookup when the caller already holds `&TypeDef`,
    /// avoiding a redundant `self.get_type(parent_type_name)` lookup.
    #[inline]
    pub(crate) fn get_type_field_def<'a>(
        &'a self,
        parent_type: &'a TypeDef,
        field_name: &str,
    ) -> Option<&'a FieldDef> {
        if field_name.starts_with("__") {
            if field_name == "__typename" {
                return parent_type
                    .is_composite_type()
                    .then(crate::introspection::typename_field_def);
            }
            if parent_type.name() == self.query_type {
                if field_name == "__schema" {
                    return Some(crate::introspection::schema_field_def());
                }
                if field_name == "__type" {
                    return Some(crate::introspection::type_field_def());
                }
            }
        }
        parent_type
            .fields()
            .and_then(|fields| fields.get(field_name))
    }

    /// Fast field definition lookup when the caller already holds `&ObjectType`,
    /// avoiding a redundant `self.get_type(parent_type_name)` lookup.
    #[inline]
    pub(crate) fn get_object_field_def<'a>(
        &'a self,
        parent_type: &'a ObjectType,
        field_name: &str,
    ) -> Option<&'a FieldDef> {
        if field_name.starts_with("__") {
            if field_name == "__typename" {
                return Some(crate::introspection::typename_field_def());
            }
            if parent_type.name == self.query_type {
                if field_name == "__schema" {
                    return Some(crate::introspection::schema_field_def());
                }
                if field_name == "__type" {
                    return Some(crate::introspection::type_field_def());
                }
            }
        }
        parent_type.fields.get(field_name)
    }
}

/// Borrowed or meta-field [`FieldDef`] reference returned by [`Schema::get_field_def`].
#[derive(Debug)]
pub enum FieldDefRef<'a> {
    /// Field defined on a schema object or interface type.
    Borrowed(&'a FieldDef),
    /// Synthesized introspection meta-field (`__typename`, `__schema`, `__type`).
    Owned(FieldDef),
}

impl FieldDefRef<'_> {
    /// Borrow the underlying [`FieldDef`].
    #[inline]
    pub fn as_def(&self) -> &FieldDef {
        match self {
            Self::Borrowed(d) => d,
            Self::Owned(d) => d,
        }
    }
}

impl std::ops::Deref for FieldDefRef<'_> {
    type Target = FieldDef;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_def()
    }
}

/// Built-in GraphQL scalar type names.
pub const BUILTIN_SCALARS: [&str; 5] = ["Int", "Float", "String", "Boolean", "ID"];

/// Return `true` if `name` is one of the five built-in GraphQL scalars.
#[inline]
pub fn is_builtin_scalar(name: &str) -> bool {
    BUILTIN_SCALARS.contains(&name)
}

/// Return `true` if `name` is one of the eight built-in introspection types.
#[inline]
pub fn is_introspection_type(name: &str) -> bool {
    matches!(
        name,
        "__Schema"
            | "__Type"
            | "__TypeKind"
            | "__Field"
            | "__InputValue"
            | "__EnumValue"
            | "__Directive"
            | "__DirectiveLocation"
    )
}

/// Build the five built-in GraphQL scalar type definitions.
pub(crate) fn builtin_scalar_defs() -> Vec<ScalarType> {
    vec![
        ScalarType {
            name: "Int".to_owned(),
            description: Some(
                "The `Int` scalar type represents non-fractional signed whole numeric values. Int can represent values between -(2^31) and 2^31 - 1.".to_owned(),
            ),
            specified_by_url: None,
            directives: Vec::new(),
            coercer: None,
        },
        ScalarType {
            name: "Float".to_owned(),
            description: Some(
                "The `Float` scalar type represents signed double-precision fractional values as specified by [IEEE 754](https://en.wikipedia.org/wiki/IEEE_floating_point).".to_owned(),
            ),
            specified_by_url: None,
            directives: Vec::new(),
            coercer: None,
        },
        ScalarType {
            name: "String".to_owned(),
            description: Some(
                "The `String` scalar type represents textual data, represented as UTF-8 character sequences. The String type is most often used by GraphQL to represent free-form human-readable text.".to_owned(),
            ),
            specified_by_url: None,
            directives: Vec::new(),
            coercer: None,
        },
        ScalarType {
            name: "Boolean".to_owned(),
            description: Some("The `Boolean` scalar type represents `true` or `false`.".to_owned()),
            specified_by_url: None,
            directives: Vec::new(),
            coercer: None,
        },
        ScalarType {
            name: "ID".to_owned(),
            description: Some(
                "The `ID` scalar type represents a unique identifier, often used to refetch an object or as key for a cache. The ID type appears in a JSON response as a String; however, it is not intended to be human-readable. When expected as an input type, any string (such as `\"4\"`) or integer (such as `4`) input value will be accepted as an ID.".to_owned(),
            ),
            specified_by_url: None,
            directives: Vec::new(),
            coercer: None,
        },
    ]
}

/// Names of the incremental delivery directives (`@defer`, `@stream`) that a
/// schema built with [`SchemaBuilder::incremental_delivery`](crate::SchemaBuilder::incremental_delivery)
/// declares as built-ins.
pub const INCREMENTAL_DIRECTIVES: [&str; 2] = ["defer", "stream"];

/// An `InputValueDef` for a built-in directive argument.
fn builtin_arg(
    name: &str,
    description: &str,
    ty: TypeRef,
    default: Option<(Value, ast::ValueKind)>,
) -> InputValueDef {
    let (default_value, default_value_ast) = match default {
        Some((value, kind)) => (
            Some(value),
            Some(ast::Value::new(kind, ast::Span::new(0, 0))),
        ),
        None => (None, None),
    };
    InputValueDef {
        name: name.to_owned(),
        description: Some(description.to_owned()),
        ty,
        default_value,
        default_value_ast,
        deprecation: None,
        directives: Vec::new(),
    }
}

/// Build the incremental delivery directive definitions (`@defer`,
/// `@stream`) as the incremental delivery proposal and graphql-js 17 declare
/// them:
///
/// ```graphql
/// directive @defer(if: Boolean! = true, label: String) on FRAGMENT_SPREAD | INLINE_FRAGMENT
/// directive @stream(initialCount: Int! = 0, if: Boolean! = true, label: String) on FIELD
/// ```
pub(crate) fn incremental_directive_defs() -> Vec<DirectiveDef> {
    use ast::DirectiveLocationKind as Loc;

    let if_true = || Some((Value::Boolean(true), ast::ValueKind::Boolean(true)));
    let mut defer_args = OrderedMap::with_capacity(2);
    defer_args.push_unique(
        "if".to_owned(),
        builtin_arg(
            "if",
            "Deferred when true or undefined.",
            TypeRef::non_null(TypeRef::named("Boolean")),
            if_true(),
        ),
    );
    defer_args.push_unique(
        "label".to_owned(),
        builtin_arg("label", "Unique name", TypeRef::named("String"), None),
    );

    let mut stream_args = OrderedMap::with_capacity(3);
    stream_args.push_unique(
        "initialCount".to_owned(),
        builtin_arg(
            "initialCount",
            "Number of items to return immediately",
            TypeRef::non_null(TypeRef::named("Int")),
            Some((Value::Int(0), ast::ValueKind::Int("0".into()))),
        ),
    );
    stream_args.push_unique(
        "if".to_owned(),
        builtin_arg(
            "if",
            "Stream when true or undefined.",
            TypeRef::non_null(TypeRef::named("Boolean")),
            if_true(),
        ),
    );
    stream_args.push_unique(
        "label".to_owned(),
        builtin_arg("label", "Unique name", TypeRef::named("String"), None),
    );

    vec![
        DirectiveDef {
            name: "defer".to_owned(),
            description: Some(
                "Directs the executor to defer this fragment when the `if` argument is true or undefined.".to_owned(),
            ),
            arguments: defer_args,
            is_repeatable: false,
            locations: vec![Loc::FragmentSpread, Loc::InlineFragment],
        },
        DirectiveDef {
            name: "stream".to_owned(),
            description: Some(
                "Directs the executor to stream plural fields when the `if` argument is true or undefined.".to_owned(),
            ),
            arguments: stream_args,
            is_repeatable: false,
            locations: vec![Loc::Field],
        },
    ]
}

/// Build the five built-in GraphQL directive definitions (`@include`, `@skip`,
/// `@deprecated`, `@specifiedBy`, `@oneOf`).
#[allow(clippy::too_many_lines)]
pub(crate) fn builtin_directive_defs() -> Vec<DirectiveDef> {
    use ast::DirectiveLocationKind as Loc;

    let mut include_args = OrderedMap::with_capacity(1);
    include_args.push_unique(
        "if".to_owned(),
        InputValueDef {
            name: "if".to_owned(),
            description: Some("Included when true.".to_owned()),
            ty: TypeRef::non_null(TypeRef::named("Boolean")),
            default_value: None,
            default_value_ast: None,
            deprecation: None,
            directives: Vec::new(),
        },
    );

    let mut skip_args = OrderedMap::with_capacity(1);
    skip_args.push_unique(
        "if".to_owned(),
        InputValueDef {
            name: "if".to_owned(),
            description: Some("Skipped when true.".to_owned()),
            ty: TypeRef::non_null(TypeRef::named("Boolean")),
            default_value: None,
            default_value_ast: None,
            deprecation: None,
            directives: Vec::new(),
        },
    );

    let mut deprecated_args = OrderedMap::with_capacity(1);
    deprecated_args.push_unique(
        "reason".to_owned(),
        InputValueDef {
            name: "reason".to_owned(),
            description: Some(
                "Explains why this element was deprecated, usually also including a suggestion for how to access supported similar data. Formatted using the Markdown syntax, as specified by [CommonMark](https://commonmark.org/).".to_owned(),
            ),
            ty: TypeRef::named("String"),
            default_value: Some(Value::String("No longer supported".to_owned())),
            default_value_ast: Some(ast::Value::new(
                ast::ValueKind::String(ast::StringValue::new(
                    "No longer supported",
                    false,
                    ast::Span::new(0, 0),
                )),
                ast::Span::new(0, 0),
            )),
            deprecation: None,
            directives: Vec::new(),
        },
    );

    let mut specified_by_args = OrderedMap::with_capacity(1);
    specified_by_args.push_unique(
        "url".to_owned(),
        InputValueDef {
            name: "url".to_owned(),
            description: Some("The URL that specifies the behavior of this scalar.".to_owned()),
            ty: TypeRef::non_null(TypeRef::named("String")),
            default_value: None,
            default_value_ast: None,
            deprecation: None,
            directives: Vec::new(),
        },
    );

    vec![
        DirectiveDef {
            name: "include".to_owned(),
            description: Some(
                "Directs the executor to include this field or fragment only when the `if` argument is true.".to_owned(),
            ),
            arguments: include_args,
            is_repeatable: false,
            locations: vec![Loc::Field, Loc::FragmentSpread, Loc::InlineFragment],
        },
        DirectiveDef {
            name: "skip".to_owned(),
            description: Some(
                "Directs the executor to skip this field or fragment when the `if` argument is true.".to_owned(),
            ),
            arguments: skip_args,
            is_repeatable: false,
            locations: vec![Loc::Field, Loc::FragmentSpread, Loc::InlineFragment],
        },
        DirectiveDef {
            name: "deprecated".to_owned(),
            description: Some(
                "Marks an element of a GraphQL schema as no longer supported.".to_owned(),
            ),
            arguments: deprecated_args,
            is_repeatable: false,
            locations: vec![
                Loc::FieldDefinition,
                Loc::ArgumentDefinition,
                Loc::InputFieldDefinition,
                Loc::EnumValue,
            ],
        },
        DirectiveDef {
            name: "specifiedBy".to_owned(),
            description: Some("Exposes a URL that specifies the behavior of this scalar.".to_owned()),
            arguments: specified_by_args,
            is_repeatable: false,
            locations: vec![Loc::Scalar],
        },
        DirectiveDef {
            name: "oneOf".to_owned(),
            description: Some(
                "Indicates exactly one field must be supplied and this field must not be `null`.".to_owned(),
            ),
            arguments: OrderedMap::new(),
            is_repeatable: false,
            locations: vec![Loc::InputObject],
        },
    ]
}
