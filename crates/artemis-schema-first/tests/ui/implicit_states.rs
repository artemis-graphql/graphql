//! The implicit-state findings of `artemis-macros-impl/spec` (see its
//! README): each problem is one error spanned on the user's code, and
//! nothing else fails because of it.
#![allow(unused)]

use artemis_dataloader::{BatchLoader, DataLoader};
use artemis_schema_first::{Enum, InputObject, entity, entity_key, query, resolvers};
use artemis_server::{Ctx, EntityCtx, Representation, Value};

struct Db;

#[derive(Clone)]
struct Loader;

impl BatchLoader for Loader {
    type Key = String;
    type Value = Value;
    type Error = String;

    async fn load_batch(
        &self,
        keys: &[String],
    ) -> Result<std::collections::HashMap<String, Value>, String> {
        Ok(std::collections::HashMap::new())
    }
}

// An #[entity_key] function only maps key fields (or &Representation) to a key.
#[entity_key(Product, loader = Loader)]
fn product_key(ctx: EntityCtx<'_>, rep: Representation, sku: String) -> String {
    sku
}

// The context moved by one parameter and used by another.
#[query]
fn two_contexts(a: &Ctx<'_>, b: Ctx<'_>) -> i32 {
    0
}

// `batch` is a keyword, not a type.
#[entity(batch)]
async fn products(skus: Vec<String>) -> Vec<Value> {
    Vec::new()
}

// `name = "..."` is rejected on naming attributes.
#[query("a", name = "b")]
fn named_twice() -> i32 {
    0
}

// A broken method still has its parameter attributes removed.
struct R;

#[resolvers]
impl R {
    #[query(nmae = "x")]
    fn method(#[data] db: &Db, #[arg("y")] y: i32) -> i32 {
        y
    }
}

// A broken derive still implements `FromValue`: its uses add no errors.
#[derive(InputObject)]
struct Filter {
    #[graphql(nmae = "x")]
    a: i32,
}

#[query]
fn uses_filter(filter: Filter) -> i32 {
    0
}

#[derive(Enum)]
enum Color {
    Red,
    #[graphql(name = "RED")]
    Crimson,
}

fn main() {}
