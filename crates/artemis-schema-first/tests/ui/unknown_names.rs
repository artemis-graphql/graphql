//! The schema path is relative to trybuild's generated project
//! (`target/tests/trybuild/artemis-schema-first`).
#![allow(unused)]

use artemis_schema_first::resolvers;
use artemis_server::Value;

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
impl Resolvers {
    #[query]
    fn bok(id: String) -> Option<Value> {
        None
    }

    #[resolver(Bok.title)]
    fn title() -> String {
        String::new()
    }

    #[resolver(Book.titel)]
    fn book_title() -> String {
        String::new()
    }

    #[resolver(Node.id)]
    fn node_id() -> String {
        String::new()
    }

    #[mutation(name = "removeBook")]
    fn remove(id: String) -> bool {
        true
    }
}

fn main() {}
