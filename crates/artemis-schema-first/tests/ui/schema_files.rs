//! Schema paths are relative to the generated trybuild project.
#![allow(unused)]

use artemis_schema_first::query;

#[query(schema = "missing.graphql")]
fn missing() -> i32 {
    0
}

#[query(schema = "../../../../crates/artemis-schema-first/tests/fixtures/invalid.graphql")]
fn invalid() -> i32 {
    0
}

#[query(schema = 42)]
fn not_a_path() -> i32 {
    0
}

fn main() {}
