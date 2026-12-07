//! Async-list resolvers (`stream`): checked against the SDL (the field is a
//! list, its items match, the arguments match) and their own rules (a
//! stream is returned, `stream` is a keyword given once, last); a field
//! resolver returning a stream is told what its field can do.
#![allow(unused)]

use artemis_schema_first::{query, resolver, resolvers, subscription};
use artemis_server::stream::{Iter, Stream, iter};

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/list_streams.graphql")]
impl Resolvers {
    // Not a list.
    #[query(stream)]
    fn count() -> impl Stream<Item = i32> + Send + 'static {
        iter(0..1)
    }

    // Items of the wrong type.
    #[query(stream)]
    fn numbers(to: i32) -> impl Stream<Item = Result<String, std::fmt::Error>> + Send + 'static {
        iter([Ok(String::new())])
    }

    // Nullable items for a list of non-null items (boxed streams are seen
    // through).
    #[resolver(Shelf.books, stream)]
    fn books() -> std::pin::Pin<Box<dyn Stream<Item = Option<i32>> + Send>> {
        Box::pin(iter([None]))
    }

    // Nothing to stream.
    #[mutation("log", stream)]
    fn log(n: i32) {}

    // A list field's resolver returning a stream without `stream`.
    #[query]
    fn words() -> impl Stream<Item = Option<String>> + Send + 'static {
        iter([None])
    }

    // A field that returns one value, returning a stream.
    #[resolver(Shelf.label)]
    fn label() -> impl Stream<Item = String> + Send + 'static {
        iter([])
    }
}

// `stream` is a keyword, not a type.
#[resolver(stream)]
fn reviews() -> Iter<std::ops::Range<i32>> {
    iter(0..1)
}

// `stream` given twice.
#[query(stream, stream)]
fn twice() -> Iter<std::ops::Range<i32>> {
    iter(0..1)
}

// A second argument that is not `stream` (reported as before `stream`
// existed).
#[query("a", "b")]
fn second() -> Iter<std::ops::Range<i32>> {
    iter(0..1)
}

// `stream` belongs to list fields; a subscription always streams events.
#[subscription(stream)]
fn events() -> Iter<std::ops::Range<i32>> {
    iter(0..1)
}

// Without a schema, a field resolver returning a stream is told both ways.
#[query]
fn unknown() -> impl Stream<Item = i32> + Send + 'static {
    iter(0..1)
}

fn main() {}
