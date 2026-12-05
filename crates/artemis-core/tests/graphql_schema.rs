//! Schema building and validation tests ported from `graphql-js`
//! (`buildASTSchema-test.ts` and `validateSchema-test.ts`).

use artemis_core::{
    FieldDef, FieldError, ObjectType, ScalarCoercer, Schema, SchemaBuilder, TypeDef, TypeRef, Value,
};

#[test]
fn builds_simple_schema_from_sdl() {
    let schema = Schema::from_sdl(
        r#"
        "Root query type"
        type Query {
            hello: String
            answer: Int!
            tags: [String!]!
        }
        "#,
    )
    .expect("valid schema");

    assert_eq!(schema.query_type_name(), "Query");
    assert_eq!(schema.mutation_type_name(), None);
    assert_eq!(schema.subscription_type_name(), None);
    let q = schema.query_type();
    assert_eq!(q.description.as_deref(), Some("Root query type"));
    assert_eq!(q.fields.len(), 3);
    assert_eq!(
        q.fields.get("tags").unwrap().ty,
        TypeRef::non_null(TypeRef::list(TypeRef::non_null(TypeRef::named("String"))))
    );
}

#[test]
fn builds_explicit_schema_definition_with_custom_roots() {
    let schema = Schema::from_sdl(
        r#"
        "Schema description"
        schema {
            query: MyQuery
            mutation: MyMutation
            subscription: MySub
        }

        type MyQuery { a: String }
        type MyMutation { b: Int }
        type MySub { c: Boolean }
        "#,
    )
    .expect("valid schema");

    assert_eq!(schema.description(), Some("Schema description"));
    assert_eq!(schema.query_type_name(), "MyQuery");
    assert_eq!(schema.mutation_type_name(), Some("MyMutation"));
    assert_eq!(schema.subscription_type_name(), Some("MySub"));
}

#[test]
fn builds_schema_with_extensions() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r"
            interface Node { id: ID! }
            type Query { node(id: ID!): Node }
            type User implements Node { id: ID! name: String! }
            enum Role { ADMIN }
            union SearchResult = User
            input Filter { q: String }
            scalar DateTime
            ",
        )
        .add_sdl(
            r#"
            extend type User { email: String }
            extend type Query { users: [User!]! }
            extend enum Role { MEMBER }
            extend input Filter { limit: Int = 10 }
            extend scalar DateTime @specifiedBy(url: "https://scalars.graphql.org/andimarek/date-time")
            extend type Mutation { noop: Boolean }
            type Mutation { ping: String }
            "#,
        )
        .build()
        .expect("valid extended schema");

    let user = schema.get_type("User").unwrap().as_object().unwrap();
    assert!(user.fields.contains_key("email"));
    let role = schema.get_type("Role").unwrap().as_enum().unwrap();
    assert!(role.values.contains_key("MEMBER"));
    let dt = schema.get_type("DateTime").unwrap().as_scalar().unwrap();
    assert_eq!(
        dt.specified_by_url.as_deref(),
        Some("https://scalars.graphql.org/andimarek/date-time")
    );
    assert_eq!(schema.mutation_type_name(), Some("Mutation"));
}

#[test]
fn builds_schema_programmatically() {
    let mut fields = artemis_core::OrderedMap::new();
    fields.insert(
        "ping".to_owned(),
        FieldDef {
            name: "ping".to_owned(),
            description: Some("Health check".to_owned()),
            arguments: artemis_core::OrderedMap::new(),
            ty: TypeRef::non_null(TypeRef::named("String")),
            deprecation: None,
            directives: Vec::new(),
        },
    );

    let schema = Schema::builder()
        .description("Programmatic schema")
        .query_type("Query")
        .add_type(TypeDef::Object(ObjectType {
            name: "Query".to_owned(),
            description: None,
            interfaces: Vec::new(),
            fields,
            directives: Vec::new(),
        }))
        .build()
        .expect("valid programmatic schema");

    assert_eq!(schema.description(), Some("Programmatic schema"));
    assert!(schema.query_type().fields.contains_key("ping"));
}

#[test]
fn rejects_missing_query_root_type() {
    let err = Schema::from_sdl("type Foo { bar: String }").unwrap_err();
    assert!(err.to_string().contains("Query root type must be provided"));
}

#[test]
fn rejects_non_object_root_types() {
    let err = Schema::from_sdl(
        r"
        schema {
            query: SomeInterface
            mutation: SomeUnion
            subscription: SomeEnum
        }
        interface SomeInterface { id: ID }
        type A { id: ID }
        union SomeUnion = A
        enum SomeEnum { X }
        ",
    )
    .unwrap_err();

    let msg = err.to_string();
    assert!(msg.contains("Query root type must be Object type"));
    assert!(msg.contains("Mutation root type must be Object type"));
    assert!(msg.contains("Subscription root type must be Object type"));
}

#[test]
fn rejects_duplicate_types_and_reserved_dunder_names() {
    let err = Schema::from_sdl(
        r"
        type Query { __bad: String }
        type Foo { a: String }
        type Foo { b: Int }
        type __Custom { x: Int }
        ",
    )
    .unwrap_err();

    let msg = err.to_string();
    assert!(msg.contains("There can be only one type named \"Foo\""));
    assert!(msg.contains("__bad"));
    assert!(msg.contains("__Custom"));
}

#[test]
fn validates_interface_implementation_and_covariance() {
    // Valid covariant return type (Object subtype of Interface, NonNull subtype of Nullable)
    let valid = Schema::from_sdl(
        r"
        interface Node { id: ID! }
        interface NamedNode implements Node { id: ID! name: String }
        type User implements Node & NamedNode {
            id: ID!
            name: String!
            extra(opt: Int): String
        }
        type Query { user: User }
        ",
    );
    assert!(valid.is_ok(), "unexpected error: {:?}", valid.err());

    // Missing transitive interface
    let err = Schema::from_sdl(
        r"
        interface A { a: String }
        interface B implements A { a: String b: String }
        type Obj implements B { a: String b: String }
        type Query { obj: Obj }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("must implement \"A\""));

    // Incompatible field return type
    let err = Schema::from_sdl(
        r"
        interface I { x: String! }
        type O implements I { x: String }
        type Query { o: O }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("expects type \"String!\""));

    // Missing interface argument or added required argument
    let err = Schema::from_sdl(
        r"
        interface I { f(a: Int): String }
        type O implements I { f(a: Int, b: String!): String }
        type Query { o: O }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("required type \"String!\""));
}

#[test]
fn validates_unions_enums_and_input_output_positions() {
    // Union member must be Object
    let err = Schema::from_sdl(
        r"
        interface I { a: String }
        union U = I
        type Query { u: U }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("can only include Object types"));

    // Input type used as field output type
    let err = Schema::from_sdl(
        r"
        input In { x: Int }
        type Query { bad: In }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("must be Output Type"));

    // Output type used as argument input type
    let err = Schema::from_sdl(
        r"
        type Out { x: Int }
        type Query { bad(arg: Out): String }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("must be Input Type"));
}

#[test]
fn detects_non_null_input_object_cycles_and_allows_nullable_or_list_cycles() {
    let ok = Schema::from_sdl(
        r"
        input TreeNode {
            value: String!
            parent: TreeNode
            children: [TreeNode!]!
        }
        type Query { ok(n: TreeNode): Boolean }
        ",
    );
    assert!(ok.is_ok(), "unexpected error: {:?}", ok.err());

    let err = Schema::from_sdl(
        r"
        input A { b: B! }
        input B { a: A! }
        type Query { ok(a: A): Boolean }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("series of non-null fields"));
}

#[test]
fn validates_one_of_input_object_rules() {
    let ok = Schema::from_sdl(
        r"
        input UserBy @oneOf {
            id: ID
            email: String
        }
        type Query { user(by: UserBy!): String }
        ",
    );
    assert!(ok.is_ok());

    let err = Schema::from_sdl(
        r#"
        input BadOneOf @oneOf {
            id: ID!
            email: String = "a@b.com"
        }
        type Query { user(by: BadOneOf!): String }
        "#,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("must be nullable"));
    assert!(msg.contains("cannot have a default value"));
}

#[test]
fn rejects_deprecated_required_argument_without_default() {
    let err = Schema::from_sdl(
        r"
        type Query {
            f(a: String! @deprecated): String
        }
        ",
    )
    .unwrap_err();
    assert!(err.to_string().contains("cannot be deprecated"));
}

#[test]
fn attaches_custom_scalar_coercer() {
    struct EvenInt;
    impl ScalarCoercer for EvenInt {
        fn serialize(&self, value: &Value) -> Result<Value, FieldError> {
            self.parse_value(value)
        }
        fn parse_value(&self, value: &Value) -> Result<Value, FieldError> {
            match value.as_i64() {
                Some(n) if n % 2 == 0 => Ok(Value::Int(n)),
                _ => Err(FieldError::new("EvenInt must be an even integer")),
            }
        }
    }

    let ok = SchemaBuilder::new()
        .add_sdl("scalar EvenInt type Query { n(x: EvenInt = 4): EvenInt }")
        .scalar_coercer("EvenInt", EvenInt)
        .build();
    assert!(ok.is_ok());

    let bad = SchemaBuilder::new()
        .add_sdl("scalar EvenInt type Query { n(x: EvenInt = 3): EvenInt }")
        .scalar_coercer("EvenInt", EvenInt)
        .build();
    assert!(bad.is_err());
}
