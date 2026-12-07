//! Attribute arguments and placement.
#![allow(unused)]

use artemis_schema_first::{query, resolver, resolvers};

#[query(nmae = "hello")]
fn hello() -> i32 {
    0
}

#[resolver]
fn no_type() -> i32 {
    0
}

#[resolver("Book.title")]
fn quoted() -> i32 {
    0
}

#[query]
struct NotAFunction;

#[resolvers]
struct NotAnImpl;

struct R;

#[resolvers]
impl R {
    #[query(schema = "x.graphql")]
    fn method_schema() -> i32 {
        0
    }

    #[query]
    #[mutation]
    fn twice() -> i32 {
        0
    }

    #[query]
    fn dup() -> i32 {
        0
    }

    #[query("dup")]
    fn dup_again() -> i32 {
        0
    }
}

fn main() {}
