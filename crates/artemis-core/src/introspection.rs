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
    let mut args = OrderedMap::new();
    args.insert(
        "includeDeprecated".to_owned(),
        InputValueDef {
            name: "includeDeprecated".to_owned(),
            description: None,
            ty: TypeRef::named("Boolean"),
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
        fields: [
            simple_field("description", TypeRef::named("String")),
            simple_field(
                "types",
                TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named("__Type")))),
            ),
            simple_field("queryType", TypeRef::non_null(TypeRef::named("__Type"))),
            simple_field("mutationType", TypeRef::named("__Type")),
            simple_field("subscriptionType", TypeRef::named("__Type")),
            simple_field(
                "directives",
                TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named(
                    "__Directive",
                )))),
            ),
        ]
        .into_iter()
        .collect(),
        directives: Vec::new(),
    };

    let mut type_fields: OrderedMap<String, FieldDef> = [
        simple_field("kind", TypeRef::non_null(TypeRef::named("__TypeKind"))),
        simple_field("name", TypeRef::named("String")),
        simple_field("description", TypeRef::named("String")),
        simple_field("specifiedByURL", TypeRef::named("String")),
        simple_field("isOneOf", TypeRef::named("Boolean")),
    ]
    .into_iter()
    .collect();

    type_fields.insert(
        "fields".to_owned(),
        FieldDef {
            name: "fields".to_owned(),
            description: None,
            arguments: include_deprecated_arg(),
            ty: TypeRef::list(TypeRef::non_null(TypeRef::named("__Field"))),
            deprecation: None,
            directives: Vec::new(),
        },
    );
    type_fields.insert(
        "interfaces".to_owned(),
        simple_field(
            "interfaces",
            TypeRef::list(TypeRef::non_null(TypeRef::named("__Type"))),
        )
        .1,
    );
    type_fields.insert(
        "possibleTypes".to_owned(),
        simple_field(
            "possibleTypes",
            TypeRef::list(TypeRef::non_null(TypeRef::named("__Type"))),
        )
        .1,
    );
    type_fields.insert(
        "enumValues".to_owned(),
        FieldDef {
            name: "enumValues".to_owned(),
            description: None,
            arguments: include_deprecated_arg(),
            ty: TypeRef::list(TypeRef::non_null(TypeRef::named("__EnumValue"))),
            deprecation: None,
            directives: Vec::new(),
        },
    );
    type_fields.insert(
        "inputFields".to_owned(),
        FieldDef {
            name: "inputFields".to_owned(),
            description: None,
            arguments: include_deprecated_arg(),
            ty: TypeRef::list(TypeRef::non_null(TypeRef::named("__InputValue"))),
            deprecation: None,
            directives: Vec::new(),
        },
    );
    type_fields.insert(
        "ofType".to_owned(),
        simple_field("ofType", TypeRef::named("__Type")).1,
    );

    let type_obj = ObjectType {
        name: "__Type".to_owned(),
        description: Some(
            "The fundamental unit of any GraphQL Schema is the type. There are many kinds of types in GraphQL as represented by the `__TypeKind` enum.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: type_fields,
        directives: Vec::new(),
    };

    let mut field_fields: OrderedMap<String, FieldDef> = [
        simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
        simple_field("description", TypeRef::named("String")),
    ]
    .into_iter()
    .collect();
    field_fields.insert(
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
    );
    field_fields.insert(
        "type".to_owned(),
        simple_field("type", TypeRef::non_null(TypeRef::named("__Type"))).1,
    );
    field_fields.insert(
        "isDeprecated".to_owned(),
        simple_field("isDeprecated", TypeRef::non_null(TypeRef::named("Boolean"))).1,
    );
    field_fields.insert(
        "deprecationReason".to_owned(),
        simple_field("deprecationReason", TypeRef::named("String")).1,
    );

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
        fields: [
            simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
            simple_field("description", TypeRef::named("String")),
            simple_field("type", TypeRef::non_null(TypeRef::named("__Type"))),
            simple_field("defaultValue", TypeRef::named("String")),
            simple_field("isDeprecated", TypeRef::non_null(TypeRef::named("Boolean"))),
            simple_field("deprecationReason", TypeRef::named("String")),
        ]
        .into_iter()
        .collect(),
        directives: Vec::new(),
    };

    let enum_value_obj = ObjectType {
        name: "__EnumValue".to_owned(),
        description: Some(
            "One possible value for a given Enum. Enum values are unique values, not a placeholder for a string or numeric value. However an Enum value is returned in a JSON response as a string.".to_owned(),
        ),
        interfaces: Vec::new(),
        fields: [
            simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
            simple_field("description", TypeRef::named("String")),
            simple_field("isDeprecated", TypeRef::non_null(TypeRef::named("Boolean"))),
            simple_field("deprecationReason", TypeRef::named("String")),
        ]
        .into_iter()
        .collect(),
        directives: Vec::new(),
    };

    let mut directive_fields: OrderedMap<String, FieldDef> = [
        simple_field("name", TypeRef::non_null(TypeRef::named("String"))),
        simple_field("description", TypeRef::named("String")),
        simple_field("isRepeatable", TypeRef::non_null(TypeRef::named("Boolean"))),
        simple_field(
            "locations",
            TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named(
                "__DirectiveLocation",
            )))),
        ),
    ]
    .into_iter()
    .collect();
    directive_fields.insert(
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
    );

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
        values: [
            enum_val("SCALAR"),
            enum_val("OBJECT"),
            enum_val("INTERFACE"),
            enum_val("UNION"),
            enum_val("ENUM"),
            enum_val("INPUT_OBJECT"),
            enum_val("LIST"),
            enum_val("NON_NULL"),
        ]
        .into_iter()
        .collect(),
        directives: Vec::new(),
    };

    let directive_location_enum = EnumType {
        name: "__DirectiveLocation".to_owned(),
        description: Some(
            "A Directive can be adjacent to many parts of the GraphQL language, a __DirectiveLocation describes one such possible adjacencies.".to_owned(),
        ),
        values: [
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
        ]
        .into_iter()
        .collect(),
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
                Some(n) if schema.get_type(n).is_some() => named_type_descriptor(n),
                _ => Value::Null,
            });
        }
    }

    match parent_type_name {
        "__Schema" => Some(resolve_schema_field(schema, field_name)),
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

fn resolve_schema_field(schema: &Schema, field_name: &str) -> Value {
    match field_name {
        "description" => schema
            .description()
            .map_or(Value::Null, |d| Value::String(d.to_owned())),
        "types" => Value::List(
            schema
                .types()
                .keys()
                .map(|name| named_type_descriptor(name))
                .collect(),
        ),
        "queryType" => named_type_descriptor(schema.query_type_name()),
        "mutationType" => schema
            .mutation_type_name()
            .map_or(Value::Null, named_type_descriptor),
        "subscriptionType" => schema
            .subscription_type_name()
            .map_or(Value::Null, named_type_descriptor),
        "directives" => Value::List(
            schema
                .directives()
                .values()
                .map(directive_descriptor)
                .collect(),
        ),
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
    let Some(ty) = schema.get_type(type_name) else {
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
        .get_type(owner)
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
    let Some(def) = schema.get_directive(dir_name) else {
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

/// Resolved field value on an [`IntrospectionTarget`].
pub(crate) enum IntrospectionResolved<'a> {
    /// Completed leaf or scalar/enum list value (ready for response map).
    Leaf(Value),
    /// A single nested introspection object target.
    Target(IntrospectionTarget<'a>, &'a ObjectType),
    /// A list of nested introspection object targets sharing one object type.
    List(Vec<IntrospectionTarget<'a>>, &'a ObjectType),
}

impl<'a> IntrospectionTarget<'a> {
    /// Resolve a `TypeRef` into an [`IntrospectionTarget`], eagerly unwrapping
    /// `TypeRef::Named` to its `&TypeDef` so sibling fields on `__Type` avoid
    /// repeating schema hash lookups.
    #[inline]
    pub(crate) fn from_type_ref(schema: &'a Schema, ty: &'a TypeRef) -> Option<Self> {
        match ty {
            TypeRef::Named(name) => schema.get_type(name).map(Self::NamedType),
            TypeRef::List(_) | TypeRef::NonNull(_) => Some(Self::TypeRef(ty)),
        }
    }
}

#[inline]
fn schema_introspection_object<'a>(schema: &'a Schema, name: &str) -> &'a ObjectType {
    schema
        .get_type(name)
        .and_then(TypeDef::as_object)
        .expect("validated schema always defines built-in introspection object types")
}

/// Resolve a field on an [`IntrospectionTarget`] without allocating descriptor maps.
#[allow(clippy::too_many_lines)]
pub(crate) fn resolve_introspection_target<'a>(
    schema: &'a Schema,
    target: IntrospectionTarget<'a>,
    parent_type_name: &str,
    field_name: &str,
    include_deprecated: bool,
) -> IntrospectionResolved<'a> {
    if field_name == "__typename" {
        return IntrospectionResolved::Leaf(Value::String(parent_type_name.to_owned()));
    }

    match target {
        IntrospectionTarget::Schema => match field_name {
            "description" => IntrospectionResolved::Leaf(
                schema
                    .description()
                    .map_or(Value::Null, |d| Value::String(d.to_owned())),
            ),
            "types" => {
                let type_obj = schema_introspection_object(schema, "__Type");
                let list = schema
                    .types()
                    .values()
                    .map(IntrospectionTarget::NamedType)
                    .collect();
                IntrospectionResolved::List(list, type_obj)
            }
            "queryType" => {
                let type_obj = schema_introspection_object(schema, "__Type");
                match schema.get_type(schema.query_type_name()) {
                    Some(td) => {
                        IntrospectionResolved::Target(IntrospectionTarget::NamedType(td), type_obj)
                    }
                    None => IntrospectionResolved::Leaf(Value::Null),
                }
            }
            "mutationType" => {
                let Some(td) = schema.mutation_type_name().and_then(|n| schema.get_type(n)) else {
                    return IntrospectionResolved::Leaf(Value::Null);
                };
                let type_obj = schema_introspection_object(schema, "__Type");
                IntrospectionResolved::Target(IntrospectionTarget::NamedType(td), type_obj)
            }
            "subscriptionType" => {
                let Some(td) = schema
                    .subscription_type_name()
                    .and_then(|n| schema.get_type(n))
                else {
                    return IntrospectionResolved::Leaf(Value::Null);
                };
                let type_obj = schema_introspection_object(schema, "__Type");
                IntrospectionResolved::Target(IntrospectionTarget::NamedType(td), type_obj)
            }
            "directives" => {
                let dir_obj = schema_introspection_object(schema, "__Directive");
                let list = schema
                    .directives()
                    .values()
                    .map(IntrospectionTarget::Directive)
                    .collect();
                IntrospectionResolved::List(list, dir_obj)
            }
            _ => IntrospectionResolved::Leaf(Value::Null),
        },
        IntrospectionTarget::TypeRef(ty) => match field_name {
            "kind" => match ty {
                TypeRef::List(_) => IntrospectionResolved::Leaf(Value::Enum("LIST".to_owned())),
                TypeRef::NonNull(_) => {
                    IntrospectionResolved::Leaf(Value::Enum("NON_NULL".to_owned()))
                }
                TypeRef::Named(_) => IntrospectionResolved::Leaf(Value::Null),
            },
            "ofType" => {
                let inner = match ty {
                    TypeRef::List(inner) | TypeRef::NonNull(inner) => inner.as_ref(),
                    TypeRef::Named(_) => return IntrospectionResolved::Leaf(Value::Null),
                };
                match IntrospectionTarget::from_type_ref(schema, inner) {
                    Some(next) => {
                        let type_obj = schema_introspection_object(schema, "__Type");
                        IntrospectionResolved::Target(next, type_obj)
                    }
                    None => IntrospectionResolved::Leaf(Value::Null),
                }
            }
            _ => IntrospectionResolved::Leaf(Value::Null),
        },
        IntrospectionTarget::NamedType(ty) => match field_name {
            "kind" => IntrospectionResolved::Leaf(Value::Enum(ty.kind_name().to_owned())),
            "name" => IntrospectionResolved::Leaf(Value::String(ty.name().to_owned())),
            "description" => IntrospectionResolved::Leaf(
                ty.description()
                    .map_or(Value::Null, |d| Value::String(d.to_owned())),
            ),
            "specifiedByURL" => IntrospectionResolved::Leaf(match ty {
                TypeDef::Scalar(s) => s
                    .specified_by_url
                    .as_ref()
                    .map_or(Value::Null, |u| Value::String(u.clone())),
                _ => Value::Null,
            }),
            "isOneOf" => IntrospectionResolved::Leaf(match ty {
                TypeDef::InputObject(io) => Value::Boolean(io.is_one_of),
                _ => Value::Null,
            }),
            "fields" => match ty {
                TypeDef::Object(o) => {
                    let field_obj = schema_introspection_object(schema, "__Field");
                    let list = o
                        .fields
                        .values()
                        .filter(|f| include_deprecated || f.deprecation.is_none())
                        .map(IntrospectionTarget::Field)
                        .collect();
                    IntrospectionResolved::List(list, field_obj)
                }
                TypeDef::Interface(i) => {
                    let field_obj = schema_introspection_object(schema, "__Field");
                    let list = i
                        .fields
                        .values()
                        .filter(|f| include_deprecated || f.deprecation.is_none())
                        .map(IntrospectionTarget::Field)
                        .collect();
                    IntrospectionResolved::List(list, field_obj)
                }
                _ => IntrospectionResolved::Leaf(Value::Null),
            },
            "interfaces" => match ty {
                TypeDef::Object(o) => {
                    let type_obj = schema_introspection_object(schema, "__Type");
                    let list = o
                        .interfaces
                        .iter()
                        .filter_map(|n| schema.get_type(n))
                        .map(IntrospectionTarget::NamedType)
                        .collect();
                    IntrospectionResolved::List(list, type_obj)
                }
                TypeDef::Interface(i) => {
                    let type_obj = schema_introspection_object(schema, "__Type");
                    let list = i
                        .interfaces
                        .iter()
                        .filter_map(|n| schema.get_type(n))
                        .map(IntrospectionTarget::NamedType)
                        .collect();
                    IntrospectionResolved::List(list, type_obj)
                }
                _ => IntrospectionResolved::Leaf(Value::Null),
            },
            "possibleTypes" => {
                if ty.is_abstract_type() {
                    let type_obj = schema_introspection_object(schema, "__Type");
                    let list = schema
                        .possible_types(ty.name())
                        .iter()
                        .filter_map(|n| schema.get_type(n))
                        .map(IntrospectionTarget::NamedType)
                        .collect();
                    IntrospectionResolved::List(list, type_obj)
                } else {
                    IntrospectionResolved::Leaf(Value::Null)
                }
            }
            "enumValues" => match ty {
                TypeDef::Enum(e) => {
                    let ev_obj = schema_introspection_object(schema, "__EnumValue");
                    let list = e
                        .values
                        .values()
                        .filter(|v| include_deprecated || v.deprecation.is_none())
                        .map(IntrospectionTarget::EnumValue)
                        .collect();
                    IntrospectionResolved::List(list, ev_obj)
                }
                _ => IntrospectionResolved::Leaf(Value::Null),
            },
            "inputFields" => match ty {
                TypeDef::InputObject(io) => {
                    let iv_obj = schema_introspection_object(schema, "__InputValue");
                    let list = io
                        .fields
                        .values()
                        .filter(|f| include_deprecated || f.deprecation.is_none())
                        .map(IntrospectionTarget::InputValue)
                        .collect();
                    IntrospectionResolved::List(list, iv_obj)
                }
                _ => IntrospectionResolved::Leaf(Value::Null),
            },
            _ => IntrospectionResolved::Leaf(Value::Null),
        },
        IntrospectionTarget::Field(def) => match field_name {
            "name" => IntrospectionResolved::Leaf(Value::String(def.name.clone())),
            "description" => IntrospectionResolved::Leaf(
                def.description
                    .as_ref()
                    .map_or(Value::Null, |d| Value::String(d.clone())),
            ),
            "args" => {
                let iv_obj = schema_introspection_object(schema, "__InputValue");
                let list = def
                    .arguments
                    .values()
                    .filter(|a| include_deprecated || a.deprecation.is_none())
                    .map(IntrospectionTarget::InputValue)
                    .collect();
                IntrospectionResolved::List(list, iv_obj)
            }
            "type" => match IntrospectionTarget::from_type_ref(schema, &def.ty) {
                Some(next) => {
                    let type_obj = schema_introspection_object(schema, "__Type");
                    IntrospectionResolved::Target(next, type_obj)
                }
                None => IntrospectionResolved::Leaf(Value::Null),
            },
            "isDeprecated" => {
                IntrospectionResolved::Leaf(Value::Boolean(def.deprecation.is_some()))
            }
            "deprecationReason" => IntrospectionResolved::Leaf(
                def.deprecation
                    .as_ref()
                    .and_then(|d| d.reason.as_ref())
                    .map_or(Value::Null, |r| Value::String(r.clone())),
            ),
            _ => IntrospectionResolved::Leaf(Value::Null),
        },
        IntrospectionTarget::InputValue(def) => match field_name {
            "name" => IntrospectionResolved::Leaf(Value::String(def.name.clone())),
            "description" => IntrospectionResolved::Leaf(
                def.description
                    .as_ref()
                    .map_or(Value::Null, |d| Value::String(d.clone())),
            ),
            "type" => match IntrospectionTarget::from_type_ref(schema, &def.ty) {
                Some(next) => {
                    let type_obj = schema_introspection_object(schema, "__Type");
                    IntrospectionResolved::Target(next, type_obj)
                }
                None => IntrospectionResolved::Leaf(Value::Null),
            },
            "defaultValue" => {
                let default_val = if let Some(ast_val) = &def.default_value_ast {
                    Value::String(ast::print_value(ast_val))
                } else if let Some(val) = &def.default_value {
                    Value::String(print_const_value(val))
                } else {
                    Value::Null
                };
                IntrospectionResolved::Leaf(default_val)
            }
            "isDeprecated" => {
                IntrospectionResolved::Leaf(Value::Boolean(def.deprecation.is_some()))
            }
            "deprecationReason" => IntrospectionResolved::Leaf(
                def.deprecation
                    .as_ref()
                    .and_then(|d| d.reason.as_ref())
                    .map_or(Value::Null, |r| Value::String(r.clone())),
            ),
            _ => IntrospectionResolved::Leaf(Value::Null),
        },
        IntrospectionTarget::EnumValue(def) => match field_name {
            "name" => IntrospectionResolved::Leaf(Value::String(def.name.clone())),
            "description" => IntrospectionResolved::Leaf(
                def.description
                    .as_ref()
                    .map_or(Value::Null, |d| Value::String(d.clone())),
            ),
            "isDeprecated" => {
                IntrospectionResolved::Leaf(Value::Boolean(def.deprecation.is_some()))
            }
            "deprecationReason" => IntrospectionResolved::Leaf(
                def.deprecation
                    .as_ref()
                    .and_then(|d| d.reason.as_ref())
                    .map_or(Value::Null, |r| Value::String(r.clone())),
            ),
            _ => IntrospectionResolved::Leaf(Value::Null),
        },
        IntrospectionTarget::Directive(def) => match field_name {
            "name" => IntrospectionResolved::Leaf(Value::String(def.name.clone())),
            "description" => IntrospectionResolved::Leaf(
                def.description
                    .as_ref()
                    .map_or(Value::Null, |d| Value::String(d.clone())),
            ),
            "isRepeatable" => IntrospectionResolved::Leaf(Value::Boolean(def.is_repeatable)),
            "locations" => IntrospectionResolved::Leaf(Value::List(
                def.locations
                    .iter()
                    .map(|loc| Value::Enum(loc.as_str().to_owned()))
                    .collect(),
            )),
            "args" => {
                let iv_obj = schema_introspection_object(schema, "__InputValue");
                let list = def
                    .arguments
                    .values()
                    .filter(|a| include_deprecated || a.deprecation.is_none())
                    .map(IntrospectionTarget::InputValue)
                    .collect();
                IntrospectionResolved::List(list, iv_obj)
            }
            _ => IntrospectionResolved::Leaf(Value::Null),
        },
    }
}
