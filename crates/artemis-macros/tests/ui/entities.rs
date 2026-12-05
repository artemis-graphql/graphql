//! The schema path is relative to trybuild's generated project
//! (`target/tests/trybuild/artemis-macros`).
#![allow(unused)]

use artemis_dataloader::DataLoader;
use artemis_macros::resolvers;
use artemis_server::{Error, Value};

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-macros/tests/fixtures/library.graphql")]
impl Resolvers {
    #[entity(Shelf)]
    fn shelf(label: String) -> Value {
        Value::Null
    }

    #[entity(Genre)]
    fn genre(name: String) -> Value {
        Value::Null
    }

    #[entity(Book)]
    fn book(isbn: String, id: i64) -> Value {
        Value::Null
    }

    #[entity(Author, batch)]
    async fn authors(id: String) -> Vec<Value> {
        Vec::new()
    }

    #[entity(Author, batch, loader = String)]
    fn author_conflict(id: String) -> String {
        id
    }
}

struct Loaders;

#[resolvers(schema = "../../../../crates/artemis-macros/tests/fixtures/library.graphql")]
impl Loaders {
    #[entity(Author, loader = String)]
    fn author_key(id: String) -> Result<String, Error> {
        Ok(id)
    }
}

fn main() {}
