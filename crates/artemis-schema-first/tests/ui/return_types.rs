//! The schema path is relative to trybuild's generated project
//! (`target/tests/trybuild/artemis-schema-first`).
#![allow(unused)]

use artemis_schema_first::{query, resolvers};
use artemis_server::{Error, Id, Value};

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
impl Resolvers {
    #[query]
    fn count() -> Option<i32> {
        None
    }

    #[query]
    fn titles() -> String {
        String::new()
    }

    #[query]
    async fn rating(id: String) -> Result<Vec<f64>, Error> {
        Ok(Vec::new())
    }

    #[resolver(Book.title)]
    fn title() -> i64 {
        0
    }

    #[resolver(Book)]
    fn author() -> String {
        String::new()
    }

    // `Id` is only for `ID`, not `String`.
    #[resolver(Author.name)]
    fn author_name() -> Id {
        Id::from("a")
    }

    // Fine: `Value` and user types are left to rustc and the server.
    #[query]
    fn book(id: String) -> Option<Value> {
        None
    }
}

// Unsupported integer width (`u16` is not in the five accepted `Int` types).
#[query("count", schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
fn count_u16() -> u16 {
    0
}

fn main() {}
