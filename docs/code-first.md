# Code-first schemas

`artemis-code-first` lets you define GraphQL objects, inputs, enums, unions,
interfaces, custom scalars, federation entities, subscriptions and resolvers
directly in Rust. Under the hood, `CodeFirstSchema` builds an
`artemis_parser::Document` and a `ServerBuilder` `Registration`, so every
feature of `artemis-server` — federation, dataloaders, subscriptions,
`@defer`/`@stream`, `DocumentCache`, APQ, OpenTelemetry, `artemis-axum` and
`artemis-test` — works identically to schema-first servers.

Because both paradigms target `ServerBuilder`, you can also mix them in one
**hybrid** subgraph.

## Defining types and resolvers

```rust
use artemis_code_first::{CodeFirstSchema, Enum, Id, InputObject, SimpleObject, object};
use artemis_server::Server;
use artemis_test::Tester;

#[derive(Enum, Clone, Copy)]
enum Genre {
    SciFi,
    Fantasy,
}

#[derive(InputObject)]
struct BookFilter {
    genre: Option<Genre>,
}

/// A book in the catalog.
#[derive(SimpleObject, Clone)]
#[graphql(complex)]
struct Book {
    id: Id,
    title: String,
    genre: Genre,
    /// Hidden from the GraphQL schema, kept on the parent value for computed fields.
    #[graphql(internal)]
    author_name: String,
}

#[object(complex)]
impl Book {
    fn byline(&self) -> String {
        format!("{} by {}", self.title, self.author_name)
    }
}

struct Query;

#[object]
impl Query {
    fn books(filter: Option<BookFilter>) -> Vec<Book> {
        let all = vec![Book {
            id: Id::from("1"),
            title: "Dune".into(),
            genre: Genre::SciFi,
            author_name: "Frank Herbert".into(),
        }];
        match filter.and_then(|f| f.genre) {
            Some(g) => all.into_iter().filter(|b| b.genre as u8 == g as u8).collect(),
            None => all,
        }
    }
}

let schema = CodeFirstSchema::builder().query(Query).build();
let sdl = schema.to_sdl();
assert!(sdl.contains("type Book"));
assert!(!sdl.contains("authorName"));

let server = Server::builder().register(schema).build().unwrap();
Tester::new(server)
    .execute_blocking("{ books(filter: { genre: SCI_FI }) { id title byline } }")
    .assert_ok()
    .assert_data(r#"{"books":[{"id":"1","title":"Dune","byline":"Dune by Frank Herbert"}]}"#);
```

- **`SimpleObject`** derives `TypedObject`, `IntoValue`, `AsFieldValue`,
  `GraphQLType`, and `OutputType`. The executor carries the struct directly as
  `Value::Typed` (no `Value::Object` round-trip), so `#[graphql(internal)]`
  and `#[graphql(skip)]` fields can be arbitrary `Send + Sync + 'static` Rust
  types and never appear in GraphQL responses. Add `#[graphql(complex)]`
  and an `#[object(complex)] impl Type` block for computed fields and
  federation `#[entity]` resolvers.
- **`#[object]`** turns an inherent `impl` block into a GraphQL object type
  (`Query`, `Mutation`, or any object). Use `#[object(subscription)]` for a
  `Subscription` root, `#[graphql(stream)]` for `@stream` async lists, and
  `#[graphql(default = ...)]` for default argument values. Return
  `WithLocal<T>` (or `Option<WithLocal<T>>` / `Vec<WithLocal<T>>`) to pass
  subtree-scoped `LocalContext` down to descendant resolvers and read it with
  `#[local]` without affecting the generated SDL.
- **`InputObject`**, **`Enum`**, **`Union`**, **`Interface`** and **`Scalar`**
  derive the corresponding GraphQL types; `#[derive(Scalar)]` registers its
  coercer automatically when any field or argument uses it.
- **Built-in scalars**: `artemis_code_first::Id` re-exports
  `artemis_server::Id` (emitting GraphQL `ID`, while `String` emits `String`),
  and `i32`, `i64`, `u32`, `u64`, and `usize` all map to GraphQL `Int`. See
  [built-in scalar mapping](scalars-and-directives.md#built-in-scalar-mapping)
  for the full cross-tier table and range error rules.
- **Rust doc comments (`///`)** become GraphQL descriptions, and
  **`#[deprecated]`** becomes `@deprecated`.
- **Federation 2**: add `#[graphql(key = "sku")]`, `shareable`, `external`,
  `requires = "..."`, `provides = "..."`, `override_from = "..."`,
  `inaccessible`, `tag = "..."`, declarative `#[entity(key = "sku", loader = MyLoader)]`
  / `#[entity(from_representation)]` on `#[object(complex)]`, or method-level
  `#[entity]` / `#[entity(batch)]` / `#[entity_key(loader = MyLoader)]`.
  `extend schema @link(...)` is emitted
  automatically (or pick a version with
  `CodeFirstSchemaBuilder::federation(FederationVersion::V2_7)`).

See `examples/subgraph-code-first` for the full federated inventory subgraph
tested for equivalence with `examples/subgraph`.

## Hybrid subgraphs (SDL + code-first)

A single `ServerBuilder` can load `.graphql` SDL files with
`artemis-schema-first` resolvers alongside `artemis-code-first` types and
extensions (`#[object(extends, name = "...")]`, plus `define_external_type!`
to reference SDL-defined types from code-first fields):

```rust
use artemis_code_first::{
    CodeFirstSchema, External, Id, SimpleObject, define_external_type, object,
};
use artemis_server::{Server, Value};
use artemis_test::Tester;

const LEGACY_SDL: &str = r#"
    type Query { user(id: ID!): User }
    type User { id: ID! name: String! }
"#;

struct LegacyResolvers;

#[artemis_schema_first::resolvers]
impl LegacyResolvers {
    #[query]
    fn user(id: String) -> Value {
        Value::object([("id", Value::from(id)), ("name", Value::from("Ada"))])
    }
}

define_external_type!(User);

#[derive(SimpleObject)]
struct Badge {
    id: Id,
    label: String,
    owner: External<User>,
}

struct UserExt;

#[object(extends, name = "User")]
impl UserExt {
    fn badges(#[parent("id")] user_id: String) -> Vec<Badge> {
        vec![Badge {
            id: Id::from("b1"),
            label: "Pioneer".into(),
            owner: External::new(Value::object([
                ("id", Value::from(user_id)),
                ("name", Value::from("Ada")),
            ])),
        }]
    }
}

let ext = CodeFirstSchema::builder().extend_object(UserExt).build();
let server = Server::builder()
    .sdl(LEGACY_SDL)
    .register(LegacyResolvers)
    .register(ext)
    .build()
    .unwrap();

Tester::new(server)
    .execute_blocking(r#"{ user(id: "1") { name badges { label owner { name } } } }"#)
    .assert_ok()
    .assert_data(r#"{"user":{"name":"Ada","badges":[{"label":"Pioneer","owner":{"name":"Ada"}}]}}"#);
```

## Runtime API without macros

Disable `artemis-code-first`'s default `macros` feature to build schemas
programmatically with `TypeRegistry` and `CodeFirstSchemaBuilder::configure`
without pulling in `syn` or proc macros.
