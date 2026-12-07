//! The schema path is relative to trybuild's generated project
//! (`target/tests/trybuild/artemis-schema-first`).
#![allow(unused)]

use artemis_schema_first::{Enum, InputObject, Scalar};

#[derive(InputObject)]
enum NotAStruct {
    A,
}

#[derive(InputObject)]
struct Tuple(i32);

#[derive(Enum)]
enum WithData {
    A(i32),
}

#[derive(Scalar)]
struct Unit;

#[derive(Enum)]
#[graphql(rename_all = "kebab-case")]
enum BadRule {
    A,
}

#[derive(InputObject)]
#[graphql(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
struct BookInput {
    title: String,
    genre: Genre,
    published: i64,
    isbn: String,
}

#[derive(Enum)]
#[graphql(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
enum Genre {
    ScienceFiction,
    Poetry,
    Romance,
}

#[derive(InputObject)]
#[graphql(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql", name = "Genre")]
struct WrongKind {
    a: i32,
}

#[derive(Scalar)]
#[graphql(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql", serialize = ser)]
struct DateTime(i64);

fn main() {}
