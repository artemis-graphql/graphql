// `QueryResolvers::book` returns a `String` where the schema has a
// `Book`, and `BookResolvers::title` forgets its arguments.
#[allow(dead_code)]
#[rustfmt::skip]
#[path = "../snapshots/ui.rs"]
mod schema;

use artemis_server::{Ctx, Error};

struct Resolvers;

impl schema::QueryResolvers for Resolvers {
    fn book(&self, _: &Ctx<'_>, args: schema::QueryBookArgs) -> Result<Option<String>, Error> {
        Ok(Some(args.id))
    }

    fn books(&self, _: &Ctx<'_>) -> Result<Vec<schema::Book>, Error> {
        Ok(Vec::new())
    }
}

impl schema::BookResolvers for Resolvers {
    fn title(&self, _: &Ctx<'_>, parent: schema::BookRef<'_>) -> Result<String, Error> {
        Ok(parent.id()?.to_owned())
    }
}

fn main() {}
