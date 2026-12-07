//! The schema path is relative to trybuild's generated project
//! (`target/tests/trybuild/artemis-schema-first`).
#![allow(unused)]

use artemis_schema_first::resolvers;
use artemis_server::{Error, Value};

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

    // Fine: `Value` and user types are left to rustc and the server.
    #[query]
    fn book(id: String) -> Option<Value> {
        None
    }
}

fn main() {}
