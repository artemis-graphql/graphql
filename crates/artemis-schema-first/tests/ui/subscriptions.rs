//! Subscription root fields take subscribe resolvers (`#[subscription]`):
//! a `#[resolver]` on one is refused at compile time, pointing to
//! `#[subscription]`, and `#[subscription]` is checked against the SDL (the
//! field, its arguments, its events) and its own rules (a stream is
//! returned, there is no parent value).
#![allow(unused)]

use artemis_schema_first::{resolvers, subscription};
use artemis_server::stream::{Iter, Stream, iter};

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-schema-first/tests/fixtures/subscriptions.graphql")]
impl Resolvers {
    #[query]
    fn hello() -> Option<String> {
        None
    }

    #[resolver(Subscription.ticks)]
    fn ticks() -> i32 {
        0
    }

    // Unknown field (did you mean).
    #[subscription]
    fn tick() -> impl Stream<Item = i32> + Send + 'static {
        iter(0..1)
    }

    // Events of the wrong type.
    #[subscription]
    fn countdown(from: i32) -> impl Stream<Item = Result<String, std::fmt::Error>> + Send + 'static {
        iter([Ok(String::new())])
    }

    // An argument of the wrong type; boxed streams are seen through.
    #[subscription]
    fn words(prefix: i32) -> std::pin::Pin<Box<dyn Stream<Item = Option<i32>> + Send>> {
        Box::pin(iter([None]))
    }

    // A missing required argument.
    #[subscription]
    fn guarded() -> Iter<std::ops::Range<i32>> {
        iter(0..1)
    }

    // No parent value.
    #[subscription]
    fn me(#[parent] parent: String) -> Iter<std::vec::IntoIter<Option<String>>> {
        iter(vec![None])
    }
}

// Nothing to stream.
#[subscription(schema = "../../../../crates/artemis-schema-first/tests/fixtures/subscriptions.graphql")]
fn ticks() {}

// A schema without a subscription root.
#[subscription(schema = "../../../../crates/artemis-schema-first/tests/fixtures/library.graphql")]
fn books() -> Iter<std::ops::Range<i32>> {
    iter(0..1)
}

fn main() {}
