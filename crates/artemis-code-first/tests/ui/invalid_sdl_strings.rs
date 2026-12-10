//! Invalid `default_sdl` and `directive` strings must fail at macro expansion
//! time on the string literal's span instead of panicking at startup.
#![allow(unused)]

use artemis_code_first::{Enum, InputObject, Interface, Scalar, SimpleObject, Union, object};

#[derive(InputObject)]
struct BadInputDefault {
    #[graphql(default_sdl = "[1,")]
    values: Option<Vec<i64>>,
}

#[derive(SimpleObject)]
#[graphql(directive = "@auth(role: )")]
struct BadObjDirective {
    id: i64,
}

#[derive(Enum)]
#[graphql(directive = "@a @b")]
enum MultipleDirectivesInOne {
    One,
}

#[derive(Scalar)]
#[graphql(directive = "@auth(role: $var)")]
struct VarInDirective(String);

#[derive(SimpleObject)]
struct Leaf {
    id: i64,
}

#[derive(Union)]
#[graphql(directive = "@ok scalar Extra")]
enum TrailingDefDirective {
    Leaf(Leaf),
}

#[derive(Interface)]
#[graphql(field(
    name = "id",
    ty = "i64",
    arg(name = "limit", ty = "Option<i64>", default_sdl = "1 2")
))]
enum BadInterfaceDefault {
    Leaf(Leaf),
}

struct Query;

#[object(directive = "")]
impl Query {
    fn search(#[graphql(default_sdl = "$not_const")] q: Option<String>) -> String {
        q.unwrap_or_default()
    }
}

fn main() {}
