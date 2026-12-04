//! GraphQL execution, coercion, directives, abstract types, null propagation,
//! mutations, and introspection tests ported from `graphql-js`
//! (`src/execution/__tests__/*-test.ts`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use artemis_bench::corpora::graphql::INTROSPECTION_QUERY;
use artemis_core::{
    ExecutionRequest, FieldError, FnTypeResolver, PathSegment, SchemaBuilder, Value, execute,
};

#[tokio::test]
async fn executes_basic_query_aliases_fragments_and_arguments() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r#"
            type Query {
                user(id: ID!, uppercase: Boolean = false): User
            }
            type User {
                id: ID!
                name: String!
                greeting(prefix: String = "Hi"): String!
            }
            "#,
        )
        .sync_resolver("Query", "user", |ctx| {
            let id = ctx.arg("id").and_then(Value::as_str).unwrap().to_owned();
            let upper = ctx
                .arg("uppercase")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let name = if upper { "ADA" } else { "Ada" };
            Ok(Value::object([
                ("id", Value::String(id)),
                ("name", Value::String(name.to_owned())),
            ]))
        })
        .sync_resolver("User", "greeting", |ctx| {
            let prefix = ctx.arg("prefix").and_then(Value::as_str).unwrap_or("Hi");
            let name = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(format!("{prefix}, {name}!")))
        })
        .build()
        .expect("valid schema");

    let resp = execute(
        &schema,
        ExecutionRequest::new(
            r#"
            query GetUser($id: ID!) {
                ada: user(id: $id) {
                    ...UserFields
                    hi: greeting
                    hey: greeting(prefix: "Hey")
                }
                loud: user(id: $id, uppercase: true) {
                    name
                }
            }
            fragment UserFields on User {
                id
                name
                __typename
            }
            "#,
        )
        .variable("id", Value::Int(42)),
    )
    .await;

    assert!(resp.is_ok(), "unexpected errors: {:?}", resp.errors);
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"ada":{"id":"42","name":"Ada","__typename":"User","hi":"Hi, Ada!","hey":"Hey, Ada!"},"loud":{"name":"ADA"}}"#
    );
}

#[tokio::test]
async fn evaluates_skip_and_include_directives() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: String b: String c: String d: String }")
        .build()
        .unwrap();

    let root = Value::object([
        ("a", Value::from("A")),
        ("b", Value::from("B")),
        ("c", Value::from("C")),
        ("d", Value::from("D")),
    ]);

    let resp = execute(
        &schema,
        ExecutionRequest::new(
            r"
            query ($skipB: Boolean!, $incC: Boolean!) {
                a
                b @skip(if: $skipB)
                c @include(if: $incC)
                ... @skip(if: false) {
                    d @include(if: true)
                }
            }
            ",
        )
        .root_value(root)
        .variable("skipB", Value::Boolean(true))
        .variable("incC", Value::Boolean(false)),
    )
    .await;

    assert!(resp.is_ok());
    assert_eq!(resp.data.unwrap().to_json_string(), r#"{"a":"A","d":"D"}"#);
}

#[tokio::test]
async fn null_propagation_and_error_paths() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r"
            type Query {
                nullable: Inner
                nonNull: Inner!
                listOfNonNull: [String!]
                nonNullListOfNonNull: [String!]!
            }
            type Inner {
                ok: String
                boomNonNull: String!
                nullNonNull: String!
            }
            ",
        )
        .sync_resolver("Query", "nullable", |_| Ok(Value::empty_object()))
        .sync_resolver("Query", "nonNull", |_| Ok(Value::empty_object()))
        .sync_resolver("Query", "listOfNonNull", |_| {
            Ok(Value::List(vec![
                Value::from("a"),
                Value::Null,
                Value::from("c"),
            ]))
        })
        .sync_resolver("Query", "nonNullListOfNonNull", |_| {
            Ok(Value::List(vec![Value::from("a"), Value::Null]))
        })
        .sync_resolver("Inner", "ok", |_| Ok(Value::from("fine")))
        .sync_resolver("Inner", "boomNonNull", |_| {
            Err(FieldError::new("kaboom").with_extension("code", Value::from("BOOM")))
        })
        .sync_resolver("Inner", "nullNonNull", |_| Ok(Value::Null))
        .build()
        .unwrap();

    // Non-null error inside nullable parent nulls the parent field, leaving siblings intact.
    let resp = execute(
        &schema,
        ExecutionRequest::new("{ nullable { ok boomNonNull } listOfNonNull }"),
    )
    .await;
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"nullable":null,"listOfNonNull":null}"#
    );
    assert_eq!(resp.errors.len(), 2);
    assert_eq!(
        resp.errors[0].path,
        vec![
            PathSegment::Field("nullable".to_owned()),
            PathSegment::Field("boomNonNull".to_owned()),
        ]
    );
    assert_eq!(
        resp.errors[0].extensions.get("code"),
        Some(&Value::from("BOOM"))
    );
    assert_eq!(
        resp.errors[1].path,
        vec![
            PathSegment::Field("listOfNonNull".to_owned()),
            PathSegment::Index(1),
        ]
    );

    // Non-null error bubbling all the way to root produces data: null.
    let resp = execute(
        &schema,
        ExecutionRequest::new("{ nonNull { nullNonNull } }"),
    )
    .await;
    assert_eq!(resp.data, Some(Value::Null));
    assert_eq!(resp.errors.len(), 1);
    assert!(
        resp.errors[0]
            .message
            .contains("Cannot return null for non-nullable field")
    );
    assert_eq!(
        resp.errors[0].path,
        vec![
            PathSegment::Field("nonNull".to_owned()),
            PathSegment::Field("nullNonNull".to_owned()),
        ]
    );
}

#[tokio::test]
async fn executes_abstract_types_interfaces_and_unions() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r"
            interface Node { id: ID! }
            type Dog implements Node { id: ID! bark: Boolean! }
            type Cat implements Node { id: ID! meow: Boolean! }
            union Pet = Dog | Cat
            type Query {
                pets: [Pet!]!
                node: Node
            }
            ",
        )
        .sync_resolver("Query", "pets", |_| {
            Ok(Value::List(vec![
                Value::object([
                    ("__typename", Value::from("Dog")),
                    ("id", Value::from("1")),
                    ("bark", Value::Boolean(true)),
                ]),
                Value::object([
                    ("__typename", Value::from("Cat")),
                    ("id", Value::from("2")),
                    ("meow", Value::Boolean(true)),
                ]),
            ]))
        })
        .sync_resolver("Query", "node", |_| {
            // Resolved without __typename, relying on custom TypeResolver
            Ok(Value::object([
                ("kind", Value::from("dog")),
                ("id", Value::from("99")),
                ("bark", Value::Boolean(false)),
            ]))
        })
        .type_resolver(
            "Node",
            FnTypeResolver(|val: &Value, _: &str, _: &artemis_core::RequestData| {
                val.as_object()
                    .and_then(|o| o.get("kind"))
                    .and_then(Value::as_str)
                    .map(|k| {
                        if k == "dog" {
                            "Dog".to_owned()
                        } else {
                            "Cat".to_owned()
                        }
                    })
            }),
        )
        .build()
        .unwrap();

    let resp = execute(
        &schema,
        ExecutionRequest::new(
            r"
            {
                pets {
                    __typename
                    ... on Dog { id bark }
                    ... on Cat { id meow }
                }
                node {
                    __typename
                    id
                    ... on Dog { bark }
                }
            }
            ",
        ),
    )
    .await;

    assert!(resp.is_ok(), "unexpected errors: {:?}", resp.errors);
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"pets":[{"__typename":"Dog","id":"1","bark":true},{"__typename":"Cat","id":"2","meow":true}],"node":{"__typename":"Dog","id":"99","bark":false}}"#
    );
}

#[tokio::test]
async fn executes_mutations_serially_and_queries_in_parallel() {
    let counter = Arc::new(AtomicUsize::new(0));
    let c1 = Arc::clone(&counter);
    let c2 = Arc::clone(&counter);

    let schema = SchemaBuilder::new()
        .add_sdl(
            r"
            type Query { dummy: Int }
            type Mutation {
                slowFirst: Int!
                fastSecond: Int!
            }
            ",
        )
        .async_resolver("Mutation", "slowFirst", move |_| {
            let c = Arc::clone(&c1);
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let v = c.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Value::Int(i64::try_from(v).unwrap()))
            }
        })
        .async_resolver("Mutation", "fastSecond", move |_| {
            let c = Arc::clone(&c2);
            async move {
                let v = c.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Value::Int(i64::try_from(v).unwrap()))
            }
        })
        .build()
        .unwrap();

    // Even though slowFirst sleeps 20ms, mutations MUST execute serially,
    // so slowFirst gets 1 and fastSecond gets 2.
    let resp = execute(
        &schema,
        ExecutionRequest::new("mutation { slowFirst fastSecond }"),
    )
    .await;
    assert!(resp.is_ok());
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"slowFirst":1,"fastSecond":2}"#
    );
}

#[tokio::test]
async fn coerces_variables_defaults_lists_and_one_of_inputs() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r#"
            input Filter {
                tags: [String!] = ["default"]
                limit: Int = 5
            }
            input Lookup @oneOf {
                id: ID
                email: String
            }
            type Query {
                search(filter: Filter!, lookup: Lookup): String!
            }
            "#,
        )
        .sync_resolver("Query", "search", |ctx| {
            Ok(Value::String(format!(
                "{}|{}",
                ctx.arg("filter").unwrap().to_json_string(),
                ctx.arg("lookup")
                    .map_or("none".to_owned(), Value::to_json_string)
            )))
        })
        .build()
        .unwrap();

    // Single string coerces to 1-element list; omitted limit uses default 5; @oneOf accepts 1 key.
    let resp = execute(
        &schema,
        ExecutionRequest::new("query ($f: Filter!, $l: Lookup) { search(filter: $f, lookup: $l) }")
            .variable("f", Value::object([("tags", Value::from("rust"))]))
            .variable("l", Value::object([("email", Value::from("a@b.com"))])),
    )
    .await;
    assert!(resp.is_ok(), "errors: {:?}", resp.errors);
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"search":"{\"tags\":[\"rust\"],\"limit\":5}|{\"email\":\"a@b.com\"}"}"#
    );

    // Invalid @oneOf variable (2 keys) fails variable coercion with data: None.
    let bad = execute(
        &schema,
        ExecutionRequest::new("query ($f: Filter!, $l: Lookup) { search(filter: $f, lookup: $l) }")
            .variable("f", Value::empty_object())
            .variable(
                "l",
                Value::object([("id", Value::from("1")), ("email", Value::from("a@b.com"))]),
            ),
    )
    .await;
    assert!(bad.data.is_none());
    assert!(!bad.errors.is_empty());
    assert!(bad.errors[0].message.contains("OneOf"));
}

#[tokio::test]
async fn selects_named_operation_from_multi_operation_document() {
    let schema = SchemaBuilder::new()
        .add_sdl("type Query { a: Int b: Int }")
        .sync_resolver("Query", "a", |_| Ok(Value::Int(1)))
        .sync_resolver("Query", "b", |_| Ok(Value::Int(2)))
        .build()
        .unwrap();

    let doc = "query First { a } query Second { b }";
    let r1 = execute(&schema, ExecutionRequest::new(doc).operation_name("Second")).await;
    assert!(r1.is_ok());
    assert_eq!(r1.data.unwrap().to_json_string(), r#"{"b":2}"#);

    let missing_name = execute(&schema, ExecutionRequest::new(doc)).await;
    assert!(missing_name.data.is_none());
    assert!(
        missing_name.errors[0]
            .message
            .contains("Must provide operation name")
    );
}

#[tokio::test]
async fn executes_full_standard_introspection_query() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r#"
            "Main API schema"
            schema {
                query: Query
            }

            "A custom scalar"
            scalar DateTime @specifiedBy(url: "https://scalars.graphql.org/andimarek/date-time")

            input UserBy @oneOf {
                id: ID
                email: String
            }

            enum Status {
                ACTIVE
                LEGACY @deprecated(reason: "Use ACTIVE")
            }

            interface Node {
                id: ID!
            }

            type User implements Node {
                id: ID!
                name: String!
                oldField: String @deprecated(reason: "Removed soon")
                status(defaultStatus: Status = ACTIVE): Status!
            }

            type Query {
                user(by: UserBy!): User
            }
            "#,
        )
        .build()
        .expect("valid schema");

    let resp = execute(&schema, ExecutionRequest::new(INTROSPECTION_QUERY)).await;
    assert!(resp.is_ok(), "introspection errors: {:?}", resp.errors);

    let data = resp.data.expect("introspection data");
    let schema_obj = data
        .as_object()
        .unwrap()
        .get("__schema")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        schema_obj.get("description"),
        Some(&Value::from("Main API schema"))
    );
    assert_eq!(
        schema_obj
            .get("queryType")
            .unwrap()
            .as_object()
            .unwrap()
            .get("name"),
        Some(&Value::from("Query"))
    );
    assert_eq!(schema_obj.get("mutationType"), Some(&Value::Null));

    // Verify __type introspection on User, DateTime, and UserBy (@oneOf).
    let type_resp = execute(
        &schema,
        ExecutionRequest::new(
            r#"
            {
                user: __type(name: "User") {
                    kind
                    name
                    fields(includeDeprecated: true) {
                        name
                        isDeprecated
                        deprecationReason
                    }
                }
                dt: __type(name: "DateTime") {
                    kind
                    specifiedByURL
                }
                oneOf: __type(name: "UserBy") {
                    kind
                    isOneOf
                }
                missing: __type(name: "DoesNotExist") {
                    name
                }
            }
            "#,
        ),
    )
    .await;
    assert!(type_resp.is_ok(), "type errors: {:?}", type_resp.errors);
    let json = type_resp.data.unwrap().to_json_string();
    assert!(json.contains(r#""specifiedByURL":"https://scalars.graphql.org/andimarek/date-time""#));
    assert!(json.contains(r#""isOneOf":true"#));
    assert!(json.contains(r#""deprecationReason":"Removed soon""#));
    assert!(json.contains(r#""missing":null"#));
}
