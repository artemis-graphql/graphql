//! Compile-fail diagnostics for `#[derive(SimpleObject)]` and async `#[parent] &Value`.
#![allow(unused)]

use artemis_schema_first::{SimpleObject, resolver};
use artemis_server::Value;

// Non-struct / tuple / generic items.
#[derive(SimpleObject)]
enum NotAStruct {
    A,
}

#[derive(SimpleObject)]
struct Tuple(i32);

#[derive(SimpleObject)]
struct Generic<T> {
    x: T,
}

// Field attribute conflicts, removed synonyms, & duplicate names.
#[derive(SimpleObject)]
struct SkipWithName {
    #[graphql(skip, name = "x")]
    code: String,
}

#[derive(SimpleObject)]
#[graphql(rename_fields = "snake_case")]
struct RemovedSynonyms {
    #[graphql(internal)]
    code: String,
}

#[derive(SimpleObject)]
struct DuplicateFields {
    #[graphql(name = "same")]
    first: String,
    #[graphql(name = "same")]
    second: String,
}

// SDL checks against `tests/fixtures/simple_object.graphql`.
#[derive(SimpleObject)]
#[graphql(schema = "../../../../crates/artemis-schema-first/tests/fixtures/simple_object.graphql")]
struct Prodct {
    sku: String,
}

#[derive(SimpleObject)]
#[graphql(
    schema = "../../../../crates/artemis-schema-first/tests/fixtures/simple_object.graphql",
    name = "ProductInput"
)]
struct WrongKind {
    name: String,
}

#[derive(SimpleObject)]
#[graphql(
    schema = "../../../../crates/artemis-schema-first/tests/fixtures/simple_object.graphql",
    name = "Product",
    resolvers = ["name", "ghost"]
)]
struct BadProduct {
    sku: String,
    // Listed in `resolvers` AND visible on struct -> conflict.
    name: Option<String>,
    // Wrong scalar type (`Int!` vs `String`).
    stock: String,
    // Wrong list-ness (`[String!]!` vs `String`).
    tags: String,
    // Unknown field (suggests `note`).
    notee: Option<String>,
    // Matches an SDL field that takes arguments (`reviews(first: Int = 5)`).
    reviews: Vec<String>,
    // `warehouse` is missing (neither a field nor listed in `resolvers`).
}

// Async `#[parent]` borrowing raw `&Value` is still rejected (must be owned
// `Value` or a typed `&MyStruct` / `Arc<MyStruct>`).
#[resolver(Product)]
async fn async_raw_parent_ref(#[parent] raw: &Value) -> String {
    let _ = raw;
    String::new()
}

fn main() {}
