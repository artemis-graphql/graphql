//! Parameter roles (no schema needed).
#![allow(unused)]

use std::sync::Arc;

use artemis_dataloader::DataLoader;
use artemis_schema_first::{entity, query, resolvers};
use artemis_server::{Ctx, Value};

struct Db;

#[query]
async fn borrows_data(#[data] db: &Db) -> i32 {
    0
}

#[query]
async fn takes_ctx(ctx: &Ctx<'_>) -> i32 {
    0
}

#[query]
fn borrowed_arg(name: &str) -> i32 {
    0
}

#[query]
fn generic<T>(value: T) -> i32 {
    0
}

#[query]
fn field_in_resolver(#[field] id: String) -> i32 {
    0
}

#[entity(User)]
fn arg_in_entity(#[arg] id: String) -> Value {
    Value::Null
}

#[query]
fn two_roles(#[data] #[arg] id: String) -> i32 {
    0
}

#[query]
fn bad_loader(#[loader] l: Arc<Db>) -> i32 {
    0
}

#[query]
fn pattern((a, b): (i32, i32)) -> i32 {
    a + b
}

struct Owned;

#[resolvers]
impl Owned {
    #[query]
    fn by_value(self) -> i32 {
        0
    }
}

fn main() {}
