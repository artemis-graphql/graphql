// `BookResolvers` is not implemented: `register` names it.
#[allow(dead_code)]
#[rustfmt::skip]
#[path = "../snapshots/ui.rs"]
mod schema;

use artemis_server::{Ctx, Error, Server};

struct Resolvers;

impl schema::QueryResolvers for Resolvers {
    fn book(&self, _: &Ctx<'_>, _: schema::QueryBookArgs) -> Result<Option<schema::Book>, Error> {
        Ok(None)
    }

    fn books(&self, _: &Ctx<'_>) -> Result<Vec<schema::Book>, Error> {
        Ok(Vec::new())
    }
}

fn main() {
    let _ = Server::builder().register(schema::register(Resolvers)).build();
}
