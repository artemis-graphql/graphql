//! The schema path is relative to trybuild's generated project
//! (`target/tests/trybuild/artemis-schema-first`).
#![allow(unused)]

use artemis_dataloader::DataLoader;
use artemis_schema_first::{entity, entity_key, resolvers};
use artemis_server::{Error, Value};

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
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

    #[entity(Author, loader = String)]
    fn author_old_loader(id: String) -> String {
        id
    }

    #[entity(Author, from_representation)]
    fn author_from_rep_fn(id: String) -> Value {
        Value::Null
    }
}

struct BatchPrimitive;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
impl BatchPrimitive {
    #[entity(Author, batch)]
    fn authors(ids: Vec<String>) -> Vec<Value> {
        Vec::new()
    }
}

struct Loaders;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
impl Loaders {
    #[entity_key(Author, loader = String)]
    fn author_key(id: String) -> Result<String, Error> {
        Ok(id)
    }

    #[entity_key(Book, loader = String)]
    async fn book_key_async(id: String) -> String {
        id
    }
}

struct BadKeyProjection;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
impl BadKeyProjection {
    #[entity_key(Author)]
    fn missing_loader(id: String) -> String {
        id
    }

    #[entity_key(Book, loader = String)]
    fn non_key_field(title: String) -> String {
        title
    }
}

struct DeclarativeErrors;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
#[entity(Book, key = "title", loader = String)]
#[entity(Author, key = "isbn", loader = String)]
#[entity(Shelf, from_representation)]
impl DeclarativeErrors {}

struct DeclarativeAttrErrors;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
#[entity(Book, loader = String)]
#[entity(Author, key = ["id"], loader = String)]
#[entity(Book, from_representation, loader = String)]
impl DeclarativeAttrErrors {}

struct DuplicateEntity;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
#[entity(Author, from_representation)]
impl DuplicateEntity {
    #[entity(Author)]
    fn author(id: String) -> Value {
        Value::Null
    }
}

struct WrongOrder;

#[entity(Author, key = "id", loader = String)]
#[resolvers]
impl WrongOrder {}

#[entity(Author, key = "id", loader = String)]
struct NonUnitStruct {
    x: i32,
}

fn main() {}
