//! Valid code checked against `tests/fixtures/library.graphql` at compile
//! time (every macro with `schema = ...`) compiles and serves the schema.
//! The failing cases are in `tests/ui`.

// Async test resolvers exercise the async registration paths without
// awaiting anything.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::unnecessary_wraps
)]

use std::sync::Arc;

use artemis_schema_first::{Enum, InputObject, Scalar, entity, resolvers};
use artemis_server::{Error, Request, Server, Value};

const SCHEMA: &str = include_str!("fixtures/library.graphql");

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
#[graphql(schema = "tests/fixtures/library.graphql")]
enum Genre {
    ScienceFiction,
    Poetry,
    History,
}

#[derive(InputObject)]
#[graphql(schema = "tests/fixtures/library.graphql")]
struct BookFilter {
    title_contains: Option<String>,
    limit: i64,
}

#[derive(InputObject)]
#[graphql(schema = "tests/fixtures/library.graphql")]
struct BookInput {
    title: String,
    genre: Genre,
    published: Option<DateTime>,
    pages: i32,
}

/// Seconds since the epoch, passed through as an integer.
#[derive(Scalar, Debug, Clone, Copy)]
#[graphql(schema = "tests/fixtures/library.graphql")]
struct DateTime(i64);

struct Shelf {
    books: Vec<(String, String, Genre)>,
}

fn book_value(id: &str, title: &str, genre: Genre) -> Value {
    Value::object([
        ("id", Value::from(id)),
        ("title", Value::from(title)),
        ("genre", artemis_server::IntoValue::into_value(genre)),
        ("authorId", Value::from("a1")),
    ])
}

struct Library;

#[resolvers(schema = "tests/fixtures/library.graphql")]
impl Library {
    #[query]
    fn book(id: String, #[data] shelf: &Shelf) -> Option<Value> {
        shelf
            .books
            .iter()
            .find(|(i, ..)| *i == id)
            .map(|(i, t, g)| book_value(i, t, *g))
    }

    #[query]
    async fn books(
        first: i64,
        genre: Option<Genre>,
        filter: Option<BookFilter>,
        #[data] shelf: Arc<Shelf>,
    ) -> Result<Vec<Value>, Error> {
        let limit = filter.as_ref().map_or(first, |f| f.limit.min(first));
        let contains = filter.and_then(|f| f.title_contains);
        Ok(shelf
            .books
            .iter()
            .filter(|(_, t, g)| {
                genre.is_none_or(|want| *g == want)
                    && contains.as_ref().is_none_or(|c| t.contains(c.as_str()))
            })
            .take(usize::try_from(limit).unwrap_or(0))
            .map(|(i, t, g)| book_value(i, t, *g))
            .collect())
    }

    #[query]
    fn count(#[data] shelf: &Shelf) -> i32 {
        i32::try_from(shelf.books.len()).unwrap_or(i32::MAX)
    }

    #[query]
    fn titles(#[data] shelf: &Shelf) -> Vec<String> {
        shelf.books.iter().map(|(_, t, _)| t.clone()).collect()
    }

    #[query]
    fn rating(id: String) -> Option<f64> {
        (id == "b1").then_some(4.5)
    }

    #[mutation]
    fn add_book(input: BookInput) -> Value {
        let mut book = book_value("new", &input.title, input.genre);
        if let (Value::Object(map), Some(p)) = (&mut book, input.published) {
            map.insert("published".to_owned(), Value::Int(p.0));
        }
        assert!(input.pages > 0);
        book
    }

    #[resolver(Book)]
    fn author(#[parent("authorId")] id: String) -> Value {
        Value::object([("id", Value::from(id)), ("name", Value::from("Frank"))])
    }

    #[entity(Book)]
    fn book_ref(id: String, #[data] shelf: &Shelf) -> Option<Value> {
        Self::book(id, shelf)
    }
}

#[entity(Author, schema = "tests/fixtures/library.graphql")]
fn author_ref(id: String) -> Value {
    Value::object([("id", Value::from(id)), ("name", Value::from("Ursula"))])
}

#[derive(Clone)]
struct BookLoader;

impl artemis_dataloader::BatchLoader for BookLoader {
    type Key = String;
    type Value = Value;
    type Error = std::convert::Infallible;

    async fn load(
        &self,
        keys: &[String],
    ) -> Result<std::collections::HashMap<String, Value>, Self::Error> {
        Ok(keys
            .iter()
            .map(|id| (id.clone(), book_value(id, "Loaded", Genre::ScienceFiction)))
            .collect())
    }
}

#[derive(InputObject)]
struct AuthorKey {
    id: String,
}

struct CheckedEntities;

#[resolvers(schema = "tests/fixtures/library.graphql")]
#[entity(Book, key = "id", loader = BookLoader)]
impl CheckedEntities {
    #[entity(Author, batch)]
    fn authors(keys: Vec<AuthorKey>) -> Vec<Value> {
        keys.into_iter()
            .map(|k| Value::object([("id", Value::from(k.id)), ("name", Value::from("Octavia"))]))
            .collect()
    }
}

struct CheckedKeyProjection;

#[resolvers(schema = "tests/fixtures/library.graphql")]
#[entity(Author, from_representation)]
impl CheckedKeyProjection {
    #[entity_key(Book, loader = BookLoader)]
    fn book_key(id: String) -> Option<String> {
        (!id.is_empty()).then_some(id)
    }
}

#[test]
fn checked_declarative_and_batch_entities_compile_and_run() {
    let server = Server::builder()
        .sdl(SCHEMA)
        .batch_loader(BookLoader)
        .query("book", |_| Ok(Value::Null))
        .query("books", |_| Ok(Vec::<Value>::new()))
        .query("count", |_| Ok(0))
        .query("titles", |_| Ok(Vec::<String>::new()))
        .query("rating", |_| Ok(Value::Null))
        .mutation("addBook", |_| Ok(book_value("x", "X", Genre::History)))
        .resolver("Book", "author", |_| {
            Ok(Value::object([
                ("id", Value::from("a1")),
                ("name", Value::from("A")),
            ]))
        })
        .register(CheckedEntities)
        .build()
        .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let res = rt
        .block_on(server.execute(Request::new(
            r#"{ _entities(representations: [{ __typename: "Book", id: "b1" }, { __typename: "Author", id: "a1" }]) { ... on Book { title } ... on Author { name } } }"#,
        )))
        .to_json_string();
    assert_eq!(
        res,
        r#"{"data":{"_entities":[{"title":"Loaded"},{"name":"Octavia"}]}}"#
    );

    let server2 = Server::builder()
        .sdl(SCHEMA)
        .batch_loader(BookLoader)
        .query("book", |_| Ok(Value::Null))
        .query("books", |_| Ok(Vec::<Value>::new()))
        .query("count", |_| Ok(0))
        .query("titles", |_| Ok(Vec::<String>::new()))
        .query("rating", |_| Ok(Value::Null))
        .mutation("addBook", |_| Ok(book_value("x", "X", Genre::History)))
        .resolver("Book", "author", |_| {
            Ok(Value::object([
                ("id", Value::from("a1")),
                ("name", Value::from("A")),
            ]))
        })
        .register(CheckedKeyProjection)
        .build()
        .unwrap();
    let res2 = rt
        .block_on(server2.execute(Request::new(
            r#"{ _entities(representations: [{ __typename: "Book", id: "b2" }, { __typename: "Author", id: "a2" }]) { ... on Book { title } ... on Author { id } } }"#,
        )))
        .to_json_string();
    assert_eq!(
        res2,
        r#"{"data":{"_entities":[{"title":"Loaded"},{"id":"a2"}]}}"#
    );
}

#[test]
fn checked_code_serves_the_schema() {
    let server = Server::builder()
        .sdl(SCHEMA)
        .app_data(Shelf {
            books: vec![
                ("b1".into(), "Dune".into(), Genre::ScienceFiction),
                ("b2".into(), "Odes".into(), Genre::Poetry),
            ],
        })
        .register((Library, register_author_ref))
        .build()
        .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let run = |q: &str| {
        rt.block_on(server.execute(Request::new(q)))
            .to_json_string()
    };
    assert_eq!(
        run(
            r#"{ book(id: "b1") { title author { name } } books(genre: POETRY) { id } count titles rating(id: "b1") }"#
        ),
        r#"{"data":{"book":{"title":"Dune","author":{"name":"Frank"}},"books":[{"id":"b2"}],"count":2,"titles":["Dune","Odes"],"rating":4.5}}"#
    );
    assert_eq!(
        run(r#"{ books(filter: { titleContains: "u", limit: 5 }) { title } }"#),
        r#"{"data":{"books":[{"title":"Dune"}]}}"#
    );
    assert_eq!(
        run(
            r#"mutation { addBook(input: { title: "Kindred", genre: HISTORY, published: 5, pages: 3 }) { title genre published } }"#
        ),
        r#"{"data":{"addBook":{"title":"Kindred","genre":"HISTORY","published":5}}}"#
    );
    assert_eq!(
        run(
            r#"{ _entities(representations: [{ __typename: "Book", id: "b2" }, { __typename: "Author", id: "a9" }]) { ... on Book { title } ... on Author { name } } }"#
        ),
        r#"{"data":{"_entities":[{"title":"Odes"},{"name":"Ursula"}]}}"#
    );
}
