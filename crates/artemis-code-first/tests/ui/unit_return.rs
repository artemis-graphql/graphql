//! Code-first resolver methods returning `()` must fail to compile unless
//! `#[graphql(ty = "...")]` is given.
#![allow(unused)]

use artemis_code_first::object;
use artemis_server::Error;

struct Query;

#[object]
impl Query {
    fn omitted_return() {}

    fn explicit_unit() -> () {}

    fn fallible_unit() -> Result<(), Error> {
        Ok(())
    }
}

fn main() {}
