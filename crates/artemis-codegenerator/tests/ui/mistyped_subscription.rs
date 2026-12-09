// The subscription traits are typed too: `greetings` (configured with a
// per-event step of `Person` events) streams `String`s instead, its event
// method `greetings_event` is missing, and `names_event` returns the
// event type instead of the field's.
#[allow(dead_code)]
#[rustfmt::skip]
#[path = "../snapshots/behaviour.rs"]
mod schema;

use artemis_server::stream::{Stream, iter};
use artemis_server::{Ctx, Error, StreamItem};

struct Resolvers;

impl schema::SubscriptionResolvers for Resolvers {
    fn person(
        &self,
        _: &Ctx<'_>,
        _: schema::SubscriptionPersonArgs,
    ) -> Result<impl Stream<Item: StreamItem<Option<schema::Person>>> + Send + use<>, Error> {
        Ok(iter(std::iter::empty::<Option<schema::Person>>()))
    }

    fn greetings(
        &self,
        _: &Ctx<'_>,
        _: schema::SubscriptionGreetingsArgs,
    ) -> Result<impl Stream<Item: StreamItem<String>> + Send + use<>, Error> {
        Ok(iter(std::iter::empty::<String>()))
    }

    fn names(
        &self,
        _: &Ctx<'_>,
    ) -> Result<impl Stream<Item: StreamItem<schema::Person>> + Send + use<>, Error> {
        Ok(iter(std::iter::empty::<schema::Person>()))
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
