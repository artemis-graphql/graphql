//! The schema path is relative to trybuild's generated project
//! (`target/tests/trybuild/artemis-macros`).
#![allow(unused)]

use artemis_macros::resolvers;
use artemis_server::Value;

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-macros/tests/fixtures/library.graphql")]
impl Resolvers {
    // Missing the required `id` argument.
    #[query]
    fn book() -> Option<Value> {
        None
    }

    // Unknown argument, nullable argument without `Option`, wrong scalar.
    #[query]
    fn books(frist: Option<i32>, genre: String, filter: Option<i64>) -> Vec<Value> {
        Vec::new()
    }

    // `ID` arguments are strings.
    #[query]
    fn rating(id: i64) -> Option<f64> {
        None
    }

    // No arguments at all.
    #[query]
    fn count(verbose: bool) -> i32 {
        0
    }
}

fn main() {}
