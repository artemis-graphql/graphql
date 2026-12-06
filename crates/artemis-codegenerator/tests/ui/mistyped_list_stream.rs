// Async-list methods are typed too: `posts` (configured with
// `list_stream_async`) is missing from one implementation, and the other
// returns the whole list instead of the stream of its items.
#[allow(dead_code)]
#[rustfmt::skip]
#[path = "../snapshots/behaviour.rs"]
mod schema;

use artemis_server::{Ctx, Error};

struct Missing;

impl schema::PersonResolvers for Missing {
    fn friend(&self, _: &Ctx<'_>, _: schema::PersonRef<'_>) -> Result<Option<schema::Person>, Error> {
        Ok(None)
    }
}

struct Whole;

impl schema::PersonResolvers for Whole {
    fn friend(&self, _: &Ctx<'_>, _: schema::PersonRef<'_>) -> Result<Option<schema::Person>, Error> {
        Ok(None)
    }

    fn posts(
        &self,
        _: &Ctx<'_>,
        _: schema::PersonRef<'_>,
        _: schema::PersonPostsArgs,
    ) -> schema::ResolverFuture<Vec<Option<String>>> {
        Box::pin(async move { Ok(Vec::new()) })
    }
}

fn main() {}
