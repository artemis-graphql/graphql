//! The subgraph schema transformation: from the user's SDL to an executable
//! document with the federation definitions, `_Any`, `_Service`, `_Entity`,
//! `Query._service`, and `Query._entities` added.

use std::collections::HashSet;

use artemis_core::OrderedMap;
use artemis_parser as ast;

use crate::error::{Diagnostic, ErrorCode, FederationError};
use crate::field_set::FieldSet;
use crate::link::Links;
use crate::spec::{FederationDirective, FederationSpec};

/// Names the transform adds; user schemas must not define them.
pub const RESERVED_TYPE_NAMES: [&str; 3] = ["_Service", "_Entity", "_Any"];

/// Whether an entity is an object type or an interface (entity interfaces, fed v2.3+).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    /// An object type with `@key`.
    Object,
    /// An interface type with `@key`.
    Interface,
}

/// One `@key` of an entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityKey {
    /// The parsed `fields:` selection.
    pub fields: FieldSet,
    /// `resolvable:` (defaults to `true`).
    pub resolvable: bool,
}

/// An entity type: a type with at least one `@key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityType {
    /// Type name.
    pub name: String,
    /// Object or interface.
    pub kind: EntityKind,
    /// Keys in declaration order (definition first, then extensions).
    pub keys: Vec<EntityKey>,
    /// `true` if the type is an `@interfaceObject`.
    pub is_interface_object: bool,
}

impl EntityType {
    /// `true` if any key is resolvable, i.e. the router may send this
    /// subgraph representations of this type through `_entities`.
    pub fn is_resolvable(&self) -> bool {
        self.keys.iter().any(|k| k.resolvable)
    }
}

/// What the transform learned about the subgraph.
#[derive(Debug, Clone)]
pub struct SubgraphMetadata {
    /// Federation version and element names.
    pub spec: FederationSpec,
    /// Every `@link` in the schema.
    pub links: Links,
    /// Entity types by name, in declaration order.
    pub entities: OrderedMap<String, EntityType>,
    /// Name of the query root type.
    pub query_type: String,
}

impl SubgraphMetadata {
    /// The entity type named `name`.
    pub fn entity(&self, name: &str) -> Option<&EntityType> {
        self.entities.get(name)
    }

    /// Object entity types with a resolvable key: the members of `_Entity`.
    pub fn entity_union_members(&self) -> impl Iterator<Item = &EntityType> {
        self.entities
            .values()
            .filter(|e| e.kind == EntityKind::Object && e.is_resolvable())
    }

    /// `true` if the schema has `_Entity` and `Query._entities`.
    pub fn has_entities(&self) -> bool {
        self.entity_union_members().next().is_some()
    }

    /// `true` if representations with this `__typename` may be routed to
    /// an entity resolver (resolvable object entities and entity interfaces).
    pub fn is_routable(&self, name: &str) -> bool {
        self.entities
            .get(name)
            .is_some_and(EntityType::is_resolvable)
    }
}

/// Result of [`transform`].
#[derive(Debug, Clone)]
pub struct TransformedSubgraph {
    /// The executable schema document (user SDL plus federation additions).
    pub document: ast::Document,
    /// The `_service { sdl }` text: the user's SDL, printed.
    pub sdl: String,
    /// What the transform learned.
    pub metadata: SubgraphMetadata,
}

/// Parse and transform one SDL string. See [`transform`].
pub fn transform_sdl(sdl: &str) -> Result<TransformedSubgraph, FederationError> {
    let doc = parse_sdl(sdl)?;
    transform(vec![doc])
}

/// Parse an SDL string, mapping syntax errors to [`ErrorCode::InvalidGraphQL`].
pub fn parse_sdl(sdl: &str) -> Result<ast::Document, FederationError> {
    ast::parse_type_system(sdl).into_result().map_err(|errs| {
        FederationError::new(
            errs.into_iter()
                .map(|e| {
                    Diagnostic::new(
                        ErrorCode::InvalidGraphQL,
                        format!("{} ({}:{})", e.message, e.location.line, e.location.column),
                    )
                })
                .collect(),
        )
    })
}

/// Transform the user's subgraph SDL documents into an executable document.
///
/// The transform:
/// 1. resolves `@link`s and the federation version (no federation link means
///    a federation v1 subgraph);
/// 2. promotes `extend type T` without a base definition to a definition
///    (subgraphs routinely extend types owned elsewhere, including `Query`);
/// 3. collects entities (`@key`, honouring `resolvable: false`);
/// 4. appends definitions for the link spec, the federation directives and
///    scalars of the linked version (under their local names, skipping any
///    the user defined), `_Any`, `_Service`, `_Entity` (only when there are
///    resolvable object entities), `Query._service`, and `Query._entities`
///    (only with `_Entity`).
///
/// It does not validate field sets; that needs the built schema (see
/// [`crate::SubgraphBuilder::build`]).
#[allow(clippy::too_many_lines)]
pub fn transform(docs: Vec<ast::Document>) -> Result<TransformedSubgraph, FederationError> {
    let mut diagnostics = Vec::new();

    let sdl = if docs.len() == 1 {
        ast::print_document(&docs[0])
    } else {
        let mut sdl = String::new();
        for (i, doc) in docs.iter().enumerate() {
            if i > 0 {
                sdl.push('\n');
            }
            sdl.push_str(&ast::print_document(doc));
        }
        sdl
    };

    let links = Links::collect(&docs, &mut diagnostics);
    let spec = match FederationSpec::from_links(&links) {
        Ok(spec) => Some(spec),
        Err(d) => {
            diagnostics.extend(d);
            None
        }
    };
    let Some(spec) = spec.filter(|_| diagnostics.is_empty()) else {
        return Err(FederationError::new(diagnostics));
    };

    let mut definitions = if docs.len() == 1 {
        let mut defs = docs.into_iter().next().expect("len == 1").definitions;
        defs.reserve(32);
        defs
    } else {
        let total: usize = docs.iter().map(|d| d.definitions.len()).sum();
        let mut defs: Vec<ast::Definition> = Vec::with_capacity(total + 32);
        for doc in docs {
            defs.extend(doc.definitions);
        }
        defs
    };

    let (metadata, extra_defs, promote_indices) = {
        let mut query_type: Option<&str> = None;
        let mut defined_types: HashSet<&str> = HashSet::with_capacity(definitions.len() + 16);
        let mut defined_directives: HashSet<&str> = HashSet::new();
        for def in &definitions {
            match def {
                ast::Definition::Type(td) => {
                    defined_types.insert(td.name().as_str());
                }
                ast::Definition::Directive(dd) => {
                    defined_directives.insert(dd.name.as_str());
                }
                ast::Definition::Schema(ast::SchemaDefinition {
                    root_operation_types,
                    ..
                })
                | ast::Definition::SchemaExtension(ast::SchemaExtension {
                    root_operation_types,
                    ..
                }) => {
                    for root in root_operation_types {
                        if root.operation_type == ast::OperationType::Query {
                            query_type = Some(root.named_type.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        let query_type_str = query_type.unwrap_or("Query");

        // Record orphan extensions to promote in place once borrows of `definitions` end.
        let mut promote_indices = Vec::new();
        for (idx, def) in definitions.iter().enumerate() {
            if let ast::Definition::TypeExtension(ext) = def
                && defined_types.insert(type_extension_name(ext))
            {
                promote_indices.push(idx);
            }
        }

        for reserved in RESERVED_TYPE_NAMES {
            if defined_types.contains(reserved) {
                diagnostics.push(Diagnostic::new(
                    ErrorCode::ReservedName,
                    format!("Type \"{reserved}\" is reserved by the federation subgraph transform"),
                ));
            }
        }

        let key_name = spec
            .directive_name(FederationDirective::Key)
            .unwrap_or("key");
        let interface_object_name = spec.directive_name(FederationDirective::InterfaceObject);
        let mut entities: OrderedMap<String, EntityType> = OrderedMap::new();
        for def in &definitions {
            let (name, kind, directives, fields) = match def {
                ast::Definition::Type(ast::TypeDefinition::Object(o)) => {
                    (&o.name, EntityKind::Object, &o.directives, &o.fields)
                }
                ast::Definition::Type(ast::TypeDefinition::Interface(i)) => {
                    (&i.name, EntityKind::Interface, &i.directives, &i.fields)
                }
                ast::Definition::TypeExtension(ast::TypeExtension::Object(o)) => {
                    (&o.name, EntityKind::Object, &o.directives, &o.fields)
                }
                ast::Definition::TypeExtension(ast::TypeExtension::Interface(i)) => {
                    (&i.name, EntityKind::Interface, &i.directives, &i.fields)
                }
                _ => continue,
            };
            if name.as_str() == query_type_str {
                for f in fields {
                    if matches!(f.name.as_str(), "_service" | "_entities") {
                        diagnostics.push(Diagnostic::new(
                            ErrorCode::ReservedName,
                            format!(
                                "Field \"{query_type_str}.{}\" is reserved by the federation subgraph transform",
                                f.name.as_str()
                            ),
                        ));
                    }
                }
            }
            let is_interface_object = interface_object_name
                .is_some_and(|n| directives.iter().any(|d| d.name.as_str() == n));
            for dir in directives.iter().filter(|d| d.name.as_str() == key_name) {
                match parse_key(dir, name.as_str()) {
                    Ok(key) => {
                        let entry = if let Some(e) = entities.get_mut(name.as_str()) {
                            e
                        } else {
                            entities.insert(
                                name.as_str().to_owned(),
                                EntityType {
                                    name: name.as_str().to_owned(),
                                    kind,
                                    keys: Vec::new(),
                                    is_interface_object: false,
                                },
                            );
                            entities.get_mut(name.as_str()).expect("just inserted")
                        };
                        entry.keys.push(key);
                    }
                    Err(d) => diagnostics.push(d),
                }
            }
            if is_interface_object && let Some(e) = entities.get_mut(name.as_str()) {
                e.is_interface_object = true;
            }
        }

        if !diagnostics.is_empty() {
            return Err(FederationError::new(diagnostics));
        }

        let has_query = defined_types.contains(query_type_str);
        let query_type = query_type_str.to_owned();
        let metadata = SubgraphMetadata {
            spec,
            links,
            entities,
            query_type,
        };

        let mut extra_defs: Vec<ast::Definition> = Vec::with_capacity(24);
        metadata.spec.push_definitions_ast(
            &mut extra_defs,
            |t| defined_types.contains(t),
            |d| defined_directives.contains(d),
        );
        push_subgraph_definitions_ast(&mut extra_defs, &metadata, has_query);

        (metadata, extra_defs, promote_indices)
    };

    // Promote orphan extensions in place without reallocating `definitions`.
    for idx in promote_indices {
        let placeholder = ast::Definition::SchemaExtension(ast::SchemaExtension {
            directives: Vec::new(),
            root_operation_types: Vec::new(),
            span: ast::Span::new(0, 0),
        });
        let prev = std::mem::replace(&mut definitions[idx], placeholder);
        let ast::Definition::TypeExtension(ext) = prev else {
            unreachable!("promote_indices only records TypeExtension indices");
        };
        definitions[idx] = ast::Definition::Type(promote_extension(ext));
    }

    definitions.extend(extra_defs);

    Ok(TransformedSubgraph {
        document: ast::Document {
            definitions,
            span: ast::Span::new(0, 0),
        },
        sdl,
        metadata,
    })
}

#[allow(clippy::too_many_lines)]
fn push_subgraph_definitions_ast(
    out: &mut Vec<ast::Definition>,
    metadata: &SubgraphMetadata,
    has_query: bool,
) {
    const SPAN: ast::Span = ast::Span::new(0, 0);
    let name = |s: &str| ast::Name::new(s, SPAN);
    let named = |s: &str| ast::Type::Named(ast::Name::new(s, SPAN));
    let non_null = |inner: ast::Type| ast::Type::NonNull {
        inner: Box::new(inner),
        span: SPAN,
    };
    let list = |inner: ast::Type| ast::Type::List {
        inner: Box::new(inner),
        span: SPAN,
    };

    // scalar _Any
    out.push(ast::Definition::Type(ast::TypeDefinition::Scalar(
        ast::ScalarTypeDefinition {
            description: Some(ast::StringValue::new(
                "Any entity representation: an object with a `__typename` and the fields of one of its keys.",
                true,
                SPAN,
            )),
            name: name("_Any"),
            directives: Vec::new(),
            span: SPAN,
        },
    )));

    // type _Service { sdl: String }
    out.push(ast::Definition::Type(ast::TypeDefinition::Object(
        ast::ObjectTypeDefinition {
            description: None,
            name: name("_Service"),
            implements: Vec::new(),
            directives: Vec::new(),
            fields: vec![ast::FieldDefinition {
                description: None,
                name: name("sdl"),
                arguments: Vec::new(),
                ty: named("String"),
                directives: Vec::new(),
                span: SPAN,
            }],
            span: SPAN,
        },
    )));

    let has_entities = metadata.has_entities();
    let mut query_fields = Vec::with_capacity(if has_entities { 2 } else { 1 });
    if has_entities {
        query_fields.push(ast::FieldDefinition {
            description: None,
            name: name("_entities"),
            arguments: vec![ast::InputValueDefinition {
                description: None,
                name: name("representations"),
                ty: non_null(list(non_null(named("_Any")))),
                default_value: None,
                directives: Vec::new(),
                span: SPAN,
            }],
            ty: non_null(list(named("_Entity"))),
            directives: Vec::new(),
            span: SPAN,
        });
    }
    query_fields.push(ast::FieldDefinition {
        description: None,
        name: name("_service"),
        arguments: Vec::new(),
        ty: non_null(named("_Service")),
        directives: Vec::new(),
        span: SPAN,
    });

    if has_query {
        out.push(ast::Definition::TypeExtension(ast::TypeExtension::Object(
            ast::ObjectTypeExtension {
                name: name(&metadata.query_type),
                implements: Vec::new(),
                directives: Vec::new(),
                fields: query_fields,
                span: SPAN,
            },
        )));
    } else {
        out.push(ast::Definition::Type(ast::TypeDefinition::Object(
            ast::ObjectTypeDefinition {
                description: None,
                name: name(&metadata.query_type),
                implements: Vec::new(),
                directives: Vec::new(),
                fields: query_fields,
                span: SPAN,
            },
        )));
    }

    if has_entities {
        let member_types = metadata
            .entity_union_members()
            .map(|e| name(&e.name))
            .collect();
        out.push(ast::Definition::Type(ast::TypeDefinition::Union(
            ast::UnionTypeDefinition {
                description: None,
                name: name("_Entity"),
                directives: Vec::new(),
                member_types,
                span: SPAN,
            },
        )));
    }
}

fn parse_key(dir: &ast::Directive, type_name: &str) -> Result<EntityKey, Diagnostic> {
    let mut fields = None;
    let mut resolvable = true;
    for arg in &dir.arguments {
        match (arg.name.as_str(), &arg.value.kind) {
            ("fields", ast::ValueKind::String(s)) => fields = Some(s.value.as_str()),
            ("resolvable", ast::ValueKind::Boolean(b)) => resolvable = *b,
            ("resolvable", ast::ValueKind::Null) => {}
            (name, _) => {
                return Err(Diagnostic::new(
                    ErrorCode::InvalidDirectiveArgument,
                    format!(
                        "On type \"{type_name}\", invalid argument \"{name}\" for @{}",
                        dir.name.as_str()
                    ),
                ));
            }
        }
    }
    let Some(fields) = fields else {
        return Err(Diagnostic::new(
            ErrorCode::InvalidDirectiveArgument,
            format!(
                "On type \"{type_name}\", @{} is missing its required \"fields\" argument",
                dir.name.as_str()
            ),
        ));
    };
    let fields = FieldSet::parse(fields).map_err(|msg| {
        Diagnostic::new(
            ErrorCode::KeyInvalidFields,
            format!("On type \"{type_name}\", for @key(fields: \"{fields}\"): {msg}"),
        )
    })?;
    Ok(EntityKey { fields, resolvable })
}

fn type_extension_name(ext: &ast::TypeExtension) -> &str {
    match ext {
        ast::TypeExtension::Scalar(e) => e.name.as_str(),
        ast::TypeExtension::Object(e) => e.name.as_str(),
        ast::TypeExtension::Interface(e) => e.name.as_str(),
        ast::TypeExtension::Union(e) => e.name.as_str(),
        ast::TypeExtension::Enum(e) => e.name.as_str(),
        ast::TypeExtension::InputObject(e) => e.name.as_str(),
    }
}

fn promote_extension(ext: ast::TypeExtension) -> ast::TypeDefinition {
    match ext {
        ast::TypeExtension::Scalar(e) => ast::TypeDefinition::Scalar(ast::ScalarTypeDefinition {
            description: None,
            name: e.name,
            directives: e.directives,
            span: e.span,
        }),
        ast::TypeExtension::Object(e) => ast::TypeDefinition::Object(ast::ObjectTypeDefinition {
            description: None,
            name: e.name,
            implements: e.implements,
            directives: e.directives,
            fields: e.fields,
            span: e.span,
        }),
        ast::TypeExtension::Interface(e) => {
            ast::TypeDefinition::Interface(ast::InterfaceTypeDefinition {
                description: None,
                name: e.name,
                implements: e.implements,
                directives: e.directives,
                fields: e.fields,
                span: e.span,
            })
        }
        ast::TypeExtension::Union(e) => ast::TypeDefinition::Union(ast::UnionTypeDefinition {
            description: None,
            name: e.name,
            directives: e.directives,
            member_types: e.member_types,
            span: e.span,
        }),
        ast::TypeExtension::Enum(e) => ast::TypeDefinition::Enum(ast::EnumTypeDefinition {
            description: None,
            name: e.name,
            directives: e.directives,
            values: e.values,
            span: e.span,
        }),
        ast::TypeExtension::InputObject(e) => {
            ast::TypeDefinition::InputObject(ast::InputObjectTypeDefinition {
                description: None,
                name: e.name,
                directives: e.directives,
                fields: e.fields,
                span: e.span,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printed(t: &TransformedSubgraph) -> String {
        ast::print_document(&t.document)
    }

    #[test]
    fn adds_service_and_entities() {
        let t = transform_sdl(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
            type Query { a: Int }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )
        .unwrap();
        let out = printed(&t);
        assert!(out.contains("scalar _Any"));
        assert!(out.contains("type _Service"));
        assert!(out.contains("union _Entity = Product"));
        assert!(out.contains("_entities(representations: [_Any!]!): [_Entity]!"));
        assert!(out.contains("_service: _Service!"));
        assert!(out.contains("directive @key(fields: federation__FieldSet!"));
        assert!(t.metadata.has_entities());
        assert_eq!(t.metadata.entity("Product").unwrap().keys.len(), 1);
        // The SDL served to composition is the user's schema only.
        assert!(!t.sdl.contains("_Any"));
        assert!(t.sdl.contains("@key(fields: \"id\")"));
    }

    #[test]
    fn no_entities_means_no_entity_union() {
        let t = transform_sdl("type Query { a: Int }").unwrap();
        let out = printed(&t);
        assert!(!out.contains("_Entity"));
        assert!(!out.contains("_entities"));
        assert!(out.contains("_service: _Service!"));
        assert!(!t.metadata.has_entities());
    }

    #[test]
    fn non_resolvable_keys_are_not_routable() {
        let t = transform_sdl(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@key"])
            type Query { a: Int }
            type Stub @key(fields: "id", resolvable: false) { id: ID! }
            type Mixed @key(fields: "id", resolvable: false) @key(fields: "sku") { id: ID! sku: String! }
            "#,
        )
        .unwrap();
        assert!(!t.metadata.is_routable("Stub"));
        assert!(t.metadata.is_routable("Mixed"));
        assert!(printed(&t).contains("union _Entity = Mixed\n"));
    }

    #[test]
    fn promotes_orphan_extensions_and_creates_query() {
        let t = transform_sdl(
            r#"
            extend type Product @key(fields: "upc") { upc: String! @external reviews: [String] }
            extend type Product { extra: Int }
            "#,
        )
        .unwrap();
        let out = printed(&t);
        assert!(out.contains("type Product @key(fields: \"upc\")"));
        assert!(out.contains("extend type Product {"));
        assert!(out.contains("type Query {\n  _entities"));
        assert!(!t.metadata.spec.is_fed2());
        assert!(out.contains("scalar _FieldSet"));
    }

    #[test]
    fn custom_query_root_name() {
        let t = transform_sdl("schema { query: Root } type Root { a: Int }").unwrap();
        assert_eq!(t.metadata.query_type, "Root");
        assert!(printed(&t).contains("extend type Root {\n  _service"));
    }

    #[test]
    fn reserved_names_are_rejected() {
        let err = transform_sdl("type Query { _service: Int } type _Any { a: Int }").unwrap_err();
        assert_eq!(err.diagnostics.len(), 2);
        assert!(
            err.diagnostics
                .iter()
                .all(|d| d.code == ErrorCode::ReservedName)
        );
    }

    #[test]
    fn key_argument_errors() {
        let err = transform_sdl("type Query { a: Int } type T @key { id: ID }").unwrap_err();
        assert!(err.has_code(ErrorCode::InvalidDirectiveArgument));
        let err =
            transform_sdl("type Query { a: Int } type T @key(fields: 1) { id: ID }").unwrap_err();
        assert!(err.has_code(ErrorCode::InvalidDirectiveArgument));
        let err = transform_sdl("type Query { a: Int } type T @key(fields: \"id {\") { id: ID }")
            .unwrap_err();
        assert!(err.has_code(ErrorCode::KeyInvalidFields));
    }

    #[test]
    fn parse_errors_are_reported() {
        let err = transform_sdl("type Query {").unwrap_err();
        assert!(err.has_code(ErrorCode::InvalidGraphQL));
    }

    #[test]
    fn namespaced_key_directive() {
        let t = transform_sdl(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", as: "fed")
            type Query { a: Int }
            type P @fed__key(fields: "id") { id: ID! }
            "#,
        )
        .unwrap();
        assert!(t.metadata.has_entities());
        assert!(printed(&t).contains("directive @fed__key("));
    }

    #[test]
    fn renamed_key_import() {
        let t = transform_sdl(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", import: [{ name: "@key", as: "@primaryKey" }])
            type Query { a: Int }
            type P @primaryKey(fields: "id") { id: ID! }
            "#,
        )
        .unwrap();
        assert!(t.metadata.has_entities());
        assert!(printed(&t).contains("directive @primaryKey(fields: federation__FieldSet!"));
    }
}
