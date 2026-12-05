// `QueryResolvers::books` is not implemented.
#[allow(dead_code)]
#[rustfmt::skip]
#[path = "../snapshots/ui.rs"]
mod schema;

use artemis_server::{Ctx, Error};

struct Resolvers;

impl schema::QueryResolvers for Resolvers {
    fn book(&self, _: &Ctx<'_>, _: schema::QueryBookArgs) -> Result<Option<schema::Book>, Error> {
        Ok(None)
    }
}

impl schema::BookResolvers for Resolvers {
    fn title(
        &self,
        _: &Ctx<'_>,
        parent: schema::BookRef<'_>,
        _: schema::BookTitleArgs,
    ) -> Result<String, Error> {
        Ok(parent.id()?.to_owned())
    }
}

fn main() {}
