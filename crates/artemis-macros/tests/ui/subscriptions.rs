//! Subscription root fields take subscribe resolvers (a stream of events),
//! which the macros do not generate: a `#[resolver]` on one is refused at
//! compile time rather than at server startup.
#![allow(unused)]

use artemis_macros::resolvers;

struct Resolvers;

#[resolvers(schema = "../../../../crates/artemis-macros/tests/fixtures/subscriptions.graphql")]
impl Resolvers {
    #[query]
    fn hello() -> String {
        String::new()
    }

    #[resolver(Subscription.ticks)]
    fn ticks() -> i32 {
        0
    }
}

fn main() {}
