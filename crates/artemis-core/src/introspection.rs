//! GraphQL introspection type definitions (`__Schema`, `__Type`, `__Field`, etc.)
//! and runtime introspection evaluation.

use std::sync::OnceLock;

use artemis_parser as ast;

use crate::map::OrderedMap;
use crate::types::{
    DirectiveDef, EnumType, EnumValueDef, FieldDef, InputValueDef, ObjectType, Schema, TypeDef,
    TypeRef,
};
use crate::value::{Value, print_const_value};

/// Synthesized `__typename: String!` meta-field definition (cached statically).
pub(crate) fn typename_field_def() -> &'static FieldDef {
    static DEF: OnceLock<FieldDef> = OnceLock::new();
    DEF.get_or_init(|| FieldDef {
        name: "__typename".to_owned(),
        description: Some("The name of the current Object type at runtime.".to_owned()),
        arguments: OrderedMap::new(),
        ty: TypeRef::non_null(TypeRef::named("String")),
        deprecation: None,
        directives: Vec::new(),
    })
}

/// Synthesized `__schema: __Schema!` meta-field definition (cached statically).
pub(crate) fn schema_field_def() -> &'static FieldDef {
    static DEF: OnceLock<FieldDef> = OnceLock::new();
    DEF.get_or_init(|| FieldDef {
        name: "__schema".to_owned(),
        description: Some("Access the current type schema of this server.".to_owned()),
        arguments: OrderedMap::new(),
        ty: TypeRef::non_null(TypeRef::named("__Schema")),
        deprecation: None,
        directives: Vec::new(),
    })
}

/// Synthesized `__type(name: String!): __Type` meta-field definition (cached statically).
pub(crate) fn type_field_def() -> &'static FieldDef {
    static DEF: OnceLock<FieldDef> = OnceLock::new();
    DEF.get_or_init(|| {
        let mut arguments = OrderedMap::new();
        arguments.insert(
            "name".to_owned(),
            InputValueDef {
                name: "name".to_owned(),
                description: None,
                ty: TypeRef::non_null(TypeRef::named("String")),
                default_value: None,
                default_value_ast: None,
                deprecation: None,
                directives: Vec::new(),
            },
        );
        FieldDef {
            name: "__type".to_owned(),
            description: Some("Request the type information of a single type.".to_owned()),
            arguments,
            ty: TypeRef::named("__Type"),
            deprecation: None,
            directives: Vec::new(),
        }
    })
}

fn simple_field(name: &str, ty: TypeRef) -> (String, FieldDef) {
    (
        name.to_owned(),
        FieldDef {
            name: name.to_owned(),
            description: None,
            arguments: OrderedMap::new(),
            ty,
            deprecation: None,
            directives: Vec::new(),
        },
    )
}

fn include_deprecated_arg() -> OrderedMap<String, InputValueDef> {
    let mut args = OrderedMap::with_capacity(1);
    args.push_unique(
        "includeDeprecated".to_owned(),
        InputValueDef {
            name: "includeDeprecated".to_owned(),
            description: None,
            ty: TypeRef::non_null(TypeRef::named("Boolean")),
            default_value: Some(Value::Boolean(false)),
            default_value_ast: Some(ast::Value::new(
                ast::ValueKind::Boolean(false),
                ast::Span::new(0, 0),
            )),
            deprecation: None,
            directives: Vec::new(),
        },
    );
    args
}

fn enum_val(name: &str) -> (String, EnumValueDef) {
    (
        name.to_owned(),
        EnumValueDef {
            name: name.to_owned(),
            description: None,
            deprecation: None,
            directives: Vec::new(),
        },
    )
}

/// Build the eight GraphQL introspection types per the current GraphQL specification.
#[allow(clippy::too_many_lines)]
pub(crate) fn introspection_types() -> Vec<TypeDef> {
    let schema_obj = ObjectType {
        name: "__Schema".to_owned(),
        description: Some(
            "A GraphQL Schema defines the capabilities of a GraphQL server. It exposes all available types and directives on the server, as well as the entry points for query, mutation, and subscription operations.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: OrderedMap::from_unique_entries(vec![
            simple_field("description", TypeRef::named("String")),
            simple_field(
                "types",
                TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named("__Type")))),
            ),
            simple_field("queryType", TypeRef::non_null(TypeRef::named("__Type"))),
            simple_field("mutationType", TypeRef::named("__Type")),
            simple_field("subscriptionType", TypeRef::named("__Type")),
            (
                "directives".to_owned(),
                FieldDef {
                    name: "directives".to_owned(),
                    description: None,
                    arguments: include_deprecated_arg(),
                    ty: TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named(
                        "__Directive",
                    )))),
                    deprecation: None,
                    directives: Vec::new(),
                },
            ),
        ]),
        directives: Vec::new(),
    };

    let type_fields = OrderedMap::from_unique_entries(vec![
        simple_field("kind", TypeRef::non_null(TypeRef::named("__TypeKind"))),
        simple_field("name", TypeRef::named("String")),
        simple_field("description", TypeRef::named("String")),
        simple_field("specifiedByURL", TypeRef::named("String")),
        simple_field("isOneOf", TypeRef::named("Boolean")),
        (
            "fields".to_owned(),
            FieldDef {
                name: "fields".to_owned(),
                description: None,
                arguments: include_deprecated_arg(),
                ty: TypeRef::list(TypeRef::non_null(TypeRef::named("__Field"))),
                deprecation: None,
                directives: Vec::new(),
            },
        ),
        simple_field(
            "interfaces",
            TypeRef::list(TypeRef::non_null(TypeRef::named("__Type"))),
        ),
        simple_field(
            "possibleTypes",
            TypeRef::list(TypeRef::non_null(TypeRef::named("__Type"))),
        ),
        (
            "enumValues".to_owned(),
            FieldDef {
                name: "enumValues".to_owned(),
                description: None,
                arguments: include_deprecated_arg(),
                ty: TypeRef::list(TypeRef::non_null(TypeRef::named("__EnumValue"))),
                deprecation: None,
                directives: Vec::new(),
            },
        ),
        (
            "inputFields".to_owned(),
            FieldDef {
                name: "inputFields".to_owned(),
                description: None,
                arguments: include_deprecated_arg(),
                ty: TypeRef::list(TypeRef::non_null(TypeRef::named("__InputValue"))),
                deprecation: None,
                directives: Vec::new(),
            },
        ),
        simple_field("ofType", TypeRef::named("__Type")),
    ]);

    let type_obj = ObjectType {
        name: "__Type".to_owned(),
        description: Some(
            "The fundamental unit of any GraphQL Schema is the type. There are many kinds of types in GraphQL as represented by the `__TypeKind` enum.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: type_fields,
        directives: Vec::new(),
    };

    let field_fields = OrderedMap::from_unique_entries(vec![
        simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
        simple_field("description", TypeRef::named("String")),
        (
            "args".to_owned(),
            FieldDef {
                name: "args".to_owned(),
                description: None,
                arguments: include_deprecated_arg(),
                ty: TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named(
                    "__InputValue",
                )))),
                deprecation: None,
                directives: Vec::new(),
            },
        ),
        simple_field("type", TypeRef::non_null(TypeRef::named("__Type"))),
        simple_field("isDeprecated", TypeRef::non_null(TypeRef::named("Boolean"))),
        simple_field("deprecationReason", TypeRef::named("String")),
    ]);

    let field_obj = ObjectType {
        name: "__Field".to_owned(),
        description: Some(
            "Object and Interface types are described by a list of Fields, each of which has a name, potentially a list of arguments, and a return type.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: field_fields,
        directives: Vec::new(),
    };

    let input_value_obj = ObjectType {
        name: "__InputValue".to_owned(),
        description: Some(
            "Arguments provided to Fields or Directives and the input fields of an InputObject are represented as Input Values which describe their type and optionally a default value.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: OrderedMap::from_unique_entries(vec![
            simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
            simple_field("description", TypeRef::named("String")),
            simple_field("type", TypeRef::non_null(TypeRef::named("__Type"))),
            simple_field("defaultValue", TypeRef::named("String")),
            simple_field("isDeprecated", TypeRef::non_null(TypeRef::named("Boolean"))),
            simple_field("deprecationReason", TypeRef::named("String")),
        ]),
        directives: Vec::new(),
    };

    let enum_value_obj = ObjectType {
        name: "__EnumValue".to_owned(),
        description: Some(
            "One possible value for a given Enum. Enum values are unique values, not a placeholder for a string or numeric value. However an Enum value is returned in a JSON response as a string.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: OrderedMap::from_unique_entries(vec![
            simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
            simple_field("description", TypeRef::named("String")),
            simple_field("isDeprecated", TypeRef::non_null(TypeRef::named("Boolean"))),
            simple_field("deprecationReason", TypeRef::named("String")),
        ]),
        directives: Vec::new(),
    };

    let directive_fields = OrderedMap::from_unique_entries(vec![
        simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
        simple_field("description", TypeRef::named("String")),
        simple_field("isRepeatable", TypeRef::non_null(TypeRef::named("Boolean"))),
        simple_field(
            "locations",
            TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named(
                "__DirectiveLocation",
            )))),
        ),
        (
            "args".to_owned(),
            FieldDef {
                name: "args".to_owned(),
                description: None,
                arguments: include_deprecated_arg(),
                ty: TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named(
                    "__InputValue",
                )))),
                deprecation: None,
                directives: Vec::new(),
            },
        ),
        simple_field("isDeprecated", TypeRef::non_null(TypeRef::named("Boolean"))),
        simple_field("deprecationReason", TypeRef::named("String")),
    ]);

    let directive_obj = ObjectType {
        name: "__Directive".to_owned(),
        description: Some(
            "A Directive provides a way to describe alternate runtime execution and type validation behavior in a GraphQL document.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: directive_fields,
        directives: Vec::new(),
    };

    let type_kind_enum = EnumType {
        name: "__TypeKind".to_owned(),
        description: Some("An enum describing what kind of type a given `__Type` is.".to_owned()),
        values: OrderedMap::from_unique_entries(vec![
            enum_val("SCALAR"),
            enum_val("OBJECT"),
            enum_val("INTERFACE"),
            enum_val("UNION"),
            enum_val("ENUM"),
            enum_val("INPUT_OBJECT"),
            enum_val("LIST"),
            enum_val("NON_NULL"),
        ]),
        directives: Vec::new(),
    };

    let directive_location_enum = EnumType {
        name: "__DirectiveLocation".to_owned(),
        description: Some(
            "A Directive can be adjacent to many parts of the GraphQL language, a __DirectiveLocation describes one such possible adjacencies.".to_owned(),
        ),
        values: OrderedMap::from_unique_entries(vec![
            enum_val("QUERY"),
            enum_val("MUTATION"),
            enum_val("SUBSCRIPTION"),
            enum_val("FIELD"),
            enum_val("FRAGMENT_DEFINITION"),
            enum_val("FRAGMENT_SPREAD"),
            enum_val("INLINE_FRAGMENT"),
            enum_val("VARIABLE_DEFINITION"),
            enum_val("SCHEMA"),
            enum_val("SCALAR"),
            enum_val("OBJECT"),
            enum_val("FIELD_DEFINITION"),
            enum_val("ARGUMENT_DEFINITION"),
            enum_val("INTERFACE"),
            enum_val("UNION"),
            enum_val("ENUM"),
            enum_val("ENUM_VALUE"),
            enum_val("INPUT_OBJECT"),
            enum_val("INPUT_FIELD_DEFINITION"),
            enum_val("DIRECTIVE_DEFINITION"),
        ]),
        directives: Vec::new(),
    };

    vec![
        TypeDef::Object(schema_obj),
        TypeDef::Object(type_obj),
        TypeDef::Enum(type_kind_enum),
        TypeDef::Object(field_obj),
        TypeDef::Object(input_value_obj),
        TypeDef::Object(enum_value_obj),
        TypeDef::Object(directive_obj),
        TypeDef::Enum(directive_location_enum),
    ]
}

// ---------------------------------------------------------------------------
// Introspection runtime resolver
// ---------------------------------------------------------------------------
//
// We encode lightweight tagged objects as `Value::Object` so the normal
// executor walks `__Schema`, `__Type`, `__Field`, `__InputValue`,
// `__EnumValue`, and `__Directive` identically to user objects (including
// aliases, fragments, `@skip`/`@include`, and arbitrary nesting of `ofType`).

/// Encode a `__Type` descriptor for a `TypeRef`.
fn type_ref_descriptor(ty: &TypeRef) -> Value {
    let mut m = OrderedMap::with_capacity(3);
    match ty {
        TypeRef::Named(name) => {
            m.insert("__kind".to_owned(), Value::String("NAMED".to_owned()));
            m.insert("__name".to_owned(), Value::String(name.clone()));
        }
        TypeRef::List(inner) => {
            m.insert("__kind".to_owned(), Value::String("LIST".to_owned()));
            m.insert("__ofType".to_owned(), type_ref_descriptor(inner));
        }
        TypeRef::NonNull(inner) => {
            m.insert("__kind".to_owned(), Value::String("NON_NULL".to_owned()));
            m.insert("__ofType".to_owned(), type_ref_descriptor(inner));
        }
    }
    Value::Object(m)
}

fn named_type_descriptor(name: &str) -> Value {
    let mut m = OrderedMap::with_capacity(2);
    m.insert("__kind".to_owned(), Value::String("NAMED".to_owned()));
    m.insert("__name".to_owned(), Value::String(name.to_owned()));
    Value::Object(m)
}

fn field_descriptor(owner_type: &str, field_name: &str) -> Value {
    let mut m = OrderedMap::with_capacity(2);
    m.insert("__owner".to_owned(), Value::String(owner_type.to_owned()));
    m.insert("__field".to_owned(), Value::String(field_name.to_owned()));
    Value::Object(m)
}

fn input_value_descriptor(def: &InputValueDef) -> Value {
    let mut m = OrderedMap::with_capacity(6);
    m.insert("name".to_owned(), Value::String(def.name.clone()));
    m.insert(
        "description".to_owned(),
        def.description
            .as_ref()
            .map_or(Value::Null, |d| Value::String(d.clone())),
    );
    m.insert("type".to_owned(), type_ref_descriptor(&def.ty));
    let default_val = if let Some(ast_val) = &def.default_value_ast {
        Value::String(ast::print_value(ast_val))
    } else if let Some(val) = &def.default_value {
        Value::String(print_const_value(val))
    } else {
        Value::Null
    };
    m.insert("defaultValue".to_owned(), default_val);
    m.insert(
        "isDeprecated".to_owned(),
        Value::Boolean(def.deprecation.is_some()),
    );
    m.insert(
        "deprecationReason".to_owned(),
        def.deprecation
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map_or(Value::Null, |r| Value::String(r.clone())),
    );
    Value::Object(m)
}

fn enum_value_descriptor(def: &EnumValueDef) -> Value {
    let mut m = OrderedMap::with_capacity(4);
    m.insert("name".to_owned(), Value::String(def.name.clone()));
    m.insert(
        "description".to_owned(),
        def.description
            .as_ref()
            .map_or(Value::Null, |d| Value::String(d.clone())),
    );
    m.insert(
        "isDeprecated".to_owned(),
        Value::Boolean(def.deprecation.is_some()),
    );
    m.insert(
        "deprecationReason".to_owned(),
        def.deprecation
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map_or(Value::Null, |r| Value::String(r.clone())),
    );
    Value::Object(m)
}

fn directive_descriptor(def: &DirectiveDef) -> Value {
    let mut m = OrderedMap::with_capacity(1);
    m.insert("__directive".to_owned(), Value::String(def.name.clone()));
    Value::Object(m)
}

/// Resolve a built-in introspection meta-field (`__schema`, `__type`) or a field
/// on any built-in introspection object type (`__Schema`, `__Type`, `__Field`,
/// `__InputValue`, `__EnumValue`, `__Directive`).
///
/// Returns `Some(value)` if handled, or `None` if this is a normal user field.
#[allow(clippy::too_many_lines)]
pub(crate) fn resolve_introspection_field(
    schema: &Schema,
    parent_type_name: &str,
    field_name: &str,
    parent: &Value,
    arguments: &OrderedMap<String, Value>,
) -> Option<Value> {
    if field_name == "__typename" {
        return Some(Value::String(parent_type_name.to_owned()));
    }
    if parent_type_name == schema.query_type_name() {
        if field_name == "__schema" {
            return Some(Value::empty_object());
        }
        if field_name == "__type" {
            let name = arguments.get("name").and_then(Value::as_str);
            return Some(match name {
                Some(n) if schema.introspectable_type_def(n).is_some() => named_type_descriptor(n),
                _ => Value::Null,
            });
        }
    }

    match parent_type_name {
        "__Schema" => Some(resolve_schema_field(schema, field_name, arguments)),
        "__Type" => Some(resolve_type_field(schema, field_name, parent, arguments)),
        "__Field" => Some(resolve_field_meta(schema, field_name, parent, arguments)),
        "__InputValue" | "__EnumValue" => Some(
            parent
                .as_object()
                .and_then(|m| m.get(field_name))
                .cloned()
                .unwrap_or(Value::Null),
        ),
        "__Directive" => Some(resolve_directive_meta(
            schema, field_name, parent, arguments,
        )),
        _ => None,
    }
}

fn resolve_schema_field(
    schema: &Schema,
    field_name: &str,
    arguments: &OrderedMap<String, Value>,
) -> Value {
    match field_name {
        "description" => schema
            .description()
            .map_or(Value::Null, |d| Value::String(d.to_owned())),
        "types" => Value::List(
            schema
                .types()
                .values()
                .filter(|td| schema.is_type_visible_to_introspection(td))
                .map(|td| named_type_descriptor(td.name()))
                .collect(),
        ),
        "queryType" => named_type_descriptor(schema.query_type_name()),
        "mutationType" => schema
            .mutation_type_name()
            .map_or(Value::Null, named_type_descriptor),
        "subscriptionType" => schema
            .subscription_type_name()
            .map_or(Value::Null, named_type_descriptor),
        "directives" => {
            let include_deprecated = arguments
                .get("includeDeprecated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Value::List(
                schema
                    .directives()
                    .values()
                    .filter(|d| include_deprecated || d.deprecation.is_none())
                    .map(directive_descriptor)
                    .collect(),
            )
        }
        _ => Value::Null,
    }
}

#[allow(clippy::too_many_lines)]
fn resolve_type_field(
    schema: &Schema,
    field_name: &str,
    parent: &Value,
    arguments: &OrderedMap<String, Value>,
) -> Value {
    let Some(map) = parent.as_object() else {
        return Value::Null;
    };
    let kind_tag = map.get("__kind").and_then(Value::as_str).unwrap_or("");
    let include_deprecated = arguments
        .get("includeDeprecated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if kind_tag == "LIST" || kind_tag == "NON_NULL" {
        return match field_name {
            "kind" => Value::Enum(kind_tag.to_owned()),
            "ofType" => map.get("__ofType").cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        };
    }

    let Some(type_name) = map.get("__name").and_then(Value::as_str) else {
        return Value::Null;
    };
    let Some(ty) = schema.type_def(type_name) else {
        return Value::Null;
    };

    match field_name {
        "kind" => Value::Enum(ty.kind_name().to_owned()),
        "name" => Value::String(ty.name().to_owned()),
        "description" => ty
            .description()
            .map_or(Value::Null, |d| Value::String(d.to_owned())),
        "specifiedByURL" => match ty {
            TypeDef::Scalar(s) => s
                .specified_by_url
                .as_ref()
                .map_or(Value::Null, |u| Value::String(u.clone())),
            _ => Value::Null,
        },
        "isOneOf" => match ty {
            TypeDef::InputObject(io) => Value::Boolean(io.is_one_of),
            _ => Value::Null,
        },
        "fields" => match ty {
            TypeDef::Object(o) => Value::List(
                o.fields
                    .values()
                    .filter(|f| include_deprecated || f.deprecation.is_none())
                    .map(|f| field_descriptor(&o.name, &f.name))
                    .collect(),
            ),
            TypeDef::Interface(i) => Value::List(
                i.fields
                    .values()
                    .filter(|f| include_deprecated || f.deprecation.is_none())
                    .map(|f| field_descriptor(&i.name, &f.name))
                    .collect(),
            ),
            _ => Value::Null,
        },
        "interfaces" => match ty {
            TypeDef::Object(o) => Value::List(
                o.interfaces
                    .iter()
                    .map(|n| named_type_descriptor(n))
                    .collect(),
            ),
            TypeDef::Interface(i) => Value::List(
                i.interfaces
                    .iter()
                    .map(|n| named_type_descriptor(n))
                    .collect(),
            ),
            _ => Value::Null,
        },
        "possibleTypes" => {
            if ty.is_abstract_type() {
                Value::List(
                    schema
                        .possible_types(ty.name())
                        .iter()
                        .map(|n| named_type_descriptor(n))
                        .collect(),
                )
            } else {
                Value::Null
            }
        }
        "enumValues" => match ty {
            TypeDef::Enum(e) => Value::List(
                e.values
                    .values()
                    .filter(|v| include_deprecated || v.deprecation.is_none())
                    .map(enum_value_descriptor)
                    .collect(),
            ),
            _ => Value::Null,
        },
        "inputFields" => match ty {
            TypeDef::InputObject(io) => Value::List(
                io.fields
                    .values()
                    .filter(|f| include_deprecated || f.deprecation.is_none())
                    .map(input_value_descriptor)
                    .collect(),
            ),
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

fn resolve_field_meta(
    schema: &Schema,
    field_name: &str,
    parent: &Value,
    arguments: &OrderedMap<String, Value>,
) -> Value {
    let Some(map) = parent.as_object() else {
        return Value::Null;
    };
    let (Some(owner), Some(fname)) = (
        map.get("__owner").and_then(Value::as_str),
        map.get("__field").and_then(Value::as_str),
    ) else {
        return Value::Null;
    };
    let Some(def) = schema
        .type_def(owner)
        .and_then(TypeDef::fields)
        .and_then(|fields| fields.get(fname))
    else {
        return Value::Null;
    };

    let include_deprecated = arguments
        .get("includeDeprecated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    match field_name {
        "name" => Value::String(def.name.clone()),
        "description" => def
            .description
            .as_ref()
            .map_or(Value::Null, |d| Value::String(d.clone())),
        "args" => Value::List(
            def.arguments
                .values()
                .filter(|a| include_deprecated || a.deprecation.is_none())
                .map(input_value_descriptor)
                .collect(),
        ),
        "type" => type_ref_descriptor(&def.ty),
        "isDeprecated" => Value::Boolean(def.deprecation.is_some()),
        "deprecationReason" => def
            .deprecation
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map_or(Value::Null, |r| Value::String(r.clone())),
        _ => Value::Null,
    }
}

fn resolve_directive_meta(
    schema: &Schema,
    field_name: &str,
    parent: &Value,
    arguments: &OrderedMap<String, Value>,
) -> Value {
    let Some(dir_name) = parent
        .as_object()
        .and_then(|m| m.get("__directive"))
        .and_then(Value::as_str)
    else {
        return Value::Null;
    };
    let Some(def) = schema.directive(dir_name) else {
        return Value::Null;
    };
    let include_deprecated = arguments
        .get("includeDeprecated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    match field_name {
        "name" => Value::String(def.name.clone()),
        "description" => def
            .description
            .as_ref()
            .map_or(Value::Null, |d| Value::String(d.clone())),
        "isRepeatable" => Value::Boolean(def.is_repeatable),
        "locations" => Value::List(
            def.locations
                .iter()
                .map(|loc| Value::Enum(loc.as_str().to_owned()))
                .collect(),
        ),
        "args" => Value::List(
            def.arguments
                .values()
                .filter(|a| include_deprecated || a.deprecation.is_none())
                .map(input_value_descriptor)
                .collect(),
        ),
        "isDeprecated" => Value::Boolean(def.deprecation.is_some()),
        "deprecationReason" => def
            .deprecation
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map_or(Value::Null, |r| Value::String(r.clone())),
        _ => Value::Null,
    }
}

// ---------------------------------------------------------------------------
// Zero-allocation borrowed introspection evaluation (fast path)
// ---------------------------------------------------------------------------

/// Borrowed schema pointer used by the executor's zero-allocation introspection
/// fast path (avoids materializing temporary `Value::Object` descriptor maps).
#[derive(Clone, Copy)]
pub(crate) enum IntrospectionTarget<'a> {
    Schema,
    NamedType(&'a TypeDef),
    /// Guaranteed to be `TypeRef::List(_)` or `TypeRef::NonNull(_)`.
    TypeRef(&'a TypeRef),
    Field(&'a FieldDef),
    InputValue(&'a InputValueDef),
    EnumValue(&'a EnumValueDef),
    Directive(&'a DirectiveDef),
}

impl<'a> IntrospectionTarget<'a> {
    /// Resolve a `TypeRef` into an [`IntrospectionTarget`], eagerly unwrapping
    /// `TypeRef::Named` to its `&TypeDef` so sibling fields on `__Type` avoid
    /// repeating schema hash lookups.
    #[inline]
    pub(crate) fn from_type_ref(schema: &'a Schema, ty: &'a TypeRef) -> Option<Self> {
        match ty {
            TypeRef::Named(name) => schema.type_def(name).map(Self::NamedType),
            TypeRef::List(_) | TypeRef::NonNull(_) => Some(Self::TypeRef(ty)),
        }
    }
}

/// Built-in introspection object kind.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum IntroObjKind {
    Schema = 0,
    Type = 1,
    Field = 2,
    InputValue = 3,
    EnumValue = 4,
    Directive = 5,
}

impl IntroObjKind {
    #[inline]
    pub(crate) const fn type_name(self) -> &'static str {
        match self {
            Self::Schema => "__Schema",
            Self::Type => "__Type",
            Self::Field => "__Field",
            Self::InputValue => "__InputValue",
            Self::EnumValue => "__EnumValue",
            Self::Directive => "__Directive",
        }
    }
}

/// Pre-looked-up `&ObjectType` references for all six built-in introspection
/// object types, resolved once per `__schema`/`__type` root instead of per field.
#[derive(Clone, Copy)]
pub(crate) struct IntroSchemaObjs<'a> {
    pub(crate) schema: &'a ObjectType,
    pub(crate) ty: &'a ObjectType,
    pub(crate) field: &'a ObjectType,
    pub(crate) input_value: &'a ObjectType,
    pub(crate) enum_value: &'a ObjectType,
    pub(crate) directive: &'a ObjectType,
}

impl<'a> IntroSchemaObjs<'a> {
    pub(crate) fn from_schema(schema: &'a Schema) -> Option<Self> {
        Some(Self {
            schema: schema.type_def("__Schema")?.as_object()?,
            ty: schema.type_def("__Type")?.as_object()?,
            field: schema.type_def("__Field")?.as_object()?,
            input_value: schema.type_def("__InputValue")?.as_object()?,
            enum_value: schema.type_def("__EnumValue")?.as_object()?,
            directive: schema.type_def("__Directive")?.as_object()?,
        })
    }

    #[inline]
    pub(crate) const fn get(self, kind: IntroObjKind) -> &'a ObjectType {
        match kind {
            IntroObjKind::Schema => self.schema,
            IntroObjKind::Type => self.ty,
            IntroObjKind::Field => self.field,
            IntroObjKind::InputValue => self.input_value,
            IntroObjKind::EnumValue => self.enum_value,
            IntroObjKind::Directive => self.directive,
        }
    }
}

/// Pre-resolved field operation on an introspection object type, eliminating
/// per-instance string matching during traversal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntroFieldOp {
    Typename(&'static str),
    SchemaDescription,
    SchemaTypes,
    SchemaQueryType,
    SchemaMutationType,
    SchemaSubscriptionType,
    SchemaDirectives,
    TypeKind,
    TypeName,
    TypeDescription,
    TypeSpecifiedByUrl,
    TypeIsOneOf,
    TypeFields,
    TypeInterfaces,
    TypePossibleTypes,
    TypeEnumValues,
    TypeInputFields,
    TypeOfType,
    FieldName,
    FieldDescription,
    FieldArgs,
    FieldType,
    FieldIsDeprecated,
    FieldDeprecationReason,
    InputValueName,
    InputValueDescription,
    InputValueType,
    InputValueDefaultValue,
    InputValueIsDeprecated,
    InputValueDeprecationReason,
    EnumValueName,
    EnumValueDescription,
    EnumValueIsDeprecated,
    EnumValueDeprecationReason,
    DirectiveName,
    DirectiveDescription,
    DirectiveIsRepeatable,
    DirectiveLocations,
    DirectiveArgs,
    DirectiveIsDeprecated,
    DirectiveDeprecationReason,
    Null,
}

impl IntroFieldOp {
    /// Resolve `(obj_kind, field_name)` once during introspection plan compilation.
    pub(crate) fn resolve(kind: IntroObjKind, field_name: &str) -> Self {
        if field_name == "__typename" {
            return Self::Typename(kind.type_name());
        }
        match kind {
            IntroObjKind::Schema => match field_name {
                "description" => Self::SchemaDescription,
                "types" => Self::SchemaTypes,
                "queryType" => Self::SchemaQueryType,
                "mutationType" => Self::SchemaMutationType,
                "subscriptionType" => Self::SchemaSubscriptionType,
                "directives" => Self::SchemaDirectives,
                _ => Self::Null,
            },
            IntroObjKind::Type => match field_name {
                "kind" => Self::TypeKind,
                "name" => Self::TypeName,
                "description" => Self::TypeDescription,
                "specifiedByURL" => Self::TypeSpecifiedByUrl,
                "isOneOf" => Self::TypeIsOneOf,
                "fields" => Self::TypeFields,
                "interfaces" => Self::TypeInterfaces,
                "possibleTypes" => Self::TypePossibleTypes,
                "enumValues" => Self::TypeEnumValues,
                "inputFields" => Self::TypeInputFields,
                "ofType" => Self::TypeOfType,
                _ => Self::Null,
            },
            IntroObjKind::Field => match field_name {
                "name" => Self::FieldName,
                "description" => Self::FieldDescription,
                "args" => Self::FieldArgs,
                "type" => Self::FieldType,
                "isDeprecated" => Self::FieldIsDeprecated,
                "deprecationReason" => Self::FieldDeprecationReason,
                _ => Self::Null,
            },
            IntroObjKind::InputValue => match field_name {
                "name" => Self::InputValueName,
                "description" => Self::InputValueDescription,
                "type" => Self::InputValueType,
                "defaultValue" => Self::InputValueDefaultValue,
                "isDeprecated" => Self::InputValueIsDeprecated,
                "deprecationReason" => Self::InputValueDeprecationReason,
                _ => Self::Null,
            },
            IntroObjKind::EnumValue => match field_name {
                "name" => Self::EnumValueName,
                "description" => Self::EnumValueDescription,
                "isDeprecated" => Self::EnumValueIsDeprecated,
                "deprecationReason" => Self::EnumValueDeprecationReason,
                _ => Self::Null,
            },
            IntroObjKind::Directive => match field_name {
                "name" => Self::DirectiveName,
                "description" => Self::DirectiveDescription,
                "isRepeatable" => Self::DirectiveIsRepeatable,
                "locations" => Self::DirectiveLocations,
                "args" => Self::DirectiveArgs,
                "isDeprecated" => Self::DirectiveIsDeprecated,
                "deprecationReason" => Self::DirectiveDeprecationReason,
                _ => Self::Null,
            },
        }
    }

    /// Return the child introspection object kind if this op produces a nested
    /// introspection object or list of objects.
    #[inline]
    pub(crate) const fn child_obj_kind(self) -> Option<IntroObjKind> {
        match self {
            Self::SchemaTypes
            | Self::SchemaQueryType
            | Self::SchemaMutationType
            | Self::SchemaSubscriptionType
            | Self::TypeInterfaces
            | Self::TypePossibleTypes
            | Self::TypeOfType
            | Self::FieldType
            | Self::InputValueType => Some(IntroObjKind::Type),
            Self::SchemaDirectives => Some(IntroObjKind::Directive),
            Self::TypeFields => Some(IntroObjKind::Field),
            Self::TypeEnumValues => Some(IntroObjKind::EnumValue),
            Self::TypeInputFields | Self::FieldArgs | Self::DirectiveArgs => {
                Some(IntroObjKind::InputValue)
            }
            _ => None,
        }
    }
}

/// Format an [`InputValueDef`]'s default value for `__InputValue.defaultValue`.
#[inline]
pub(crate) fn format_input_default_value(def: &InputValueDef) -> Value {
    if let Some(ast_val) = &def.default_value_ast {
        Value::String(ast::print_value(ast_val))
    } else if let Some(val) = &def.default_value {
        Value::String(print_const_value(val))
    } else {
        Value::Null
    }
}
