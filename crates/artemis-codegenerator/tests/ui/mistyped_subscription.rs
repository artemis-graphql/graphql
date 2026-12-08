// The subscription traits are typed too: `greetings` (configured with a
// per-event step of `Person` events) streams `String`s instead, its event
// method `greetings_event` is missing, and `names_event` returns the
// event type instead of the field's.
#[allow(dead_code)]
#[rustfmt::skip]
#[path = "../snapshots/behaviour.rs"]
mod schema;

use artemis_server::{Ctx, Error, EventStream};

struct Resolvers;

impl schema::SubscriptionResolvers for Resolvers {
    fn person(
        &self,
        _: &Ctx<'_>,
        _: schema::SubscriptionPersonArgs,
    ) -> Result<EventStream<Option<schema::Person>>, Error> {
        Ok(Box::pin(artemis_server::stream::iter([])))
    }

    fn greetings(
        &self,
        _: &Ctx<'_>,
        _: schema::SubscriptionGreetingsArgs,
    ) -> Result<EventStream<String>, Error> {
        Ok(Box::pin(artemis_server::stream::iter([])))
    }

    fn names(&self, _: &Ctx<'_>) -> Result<EventStream<schema::Person>, Error> {
        Ok(Box::pin(artemis_server::stream::iter([])))
    }

    async fn names_event(
        &self,
        _: &Ctx<'_>,
        event: schema::Person,
    ) -> Result<schema::Person, Error> {
        Ok(event)
    }
}

fn main() {}
