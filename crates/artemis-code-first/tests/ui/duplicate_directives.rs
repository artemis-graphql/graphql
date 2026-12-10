//! Duplicate keys inside nested directives (`key(...)`, `override_from(...)`)
//! and duplicate non-repeatable directives must fail at macro expansion time.
#![allow(unused)]

use artemis_code_first::{InputObject, Scalar, SimpleObject, object};

#[derive(SimpleObject)]
#[graphql(key(fields = "id", fields = "sku"))]
struct DupKeyFields {
    id: i64,
}

#[derive(SimpleObject)]
#[graphql(key(fields = "id", resolvable = true, resolvable = false))]
struct DupKeyResolvable {
    id: i64,
}

#[derive(SimpleObject)]
#[graphql(shareable, shareable)]
struct DupShareable {
    #[graphql(external, external)]
    a: i64,
    #[graphql(requires = "a", requires = "b")]
    b: i64,
    #[graphql(provides = "x", provides = "y")]
    c: i64,
    #[graphql(override_from = "s1", override_from = "s2")]
    d: i64,
    #[graphql(override_from(from = "s1", from = "s2"))]
    e: i64,
    #[graphql(override_from(from = "s1", label = "a", label = "b"))]
    f: i64,
    #[graphql(inaccessible, inaccessible)]
    g: i64,
}

#[derive(SimpleObject)]
#[graphql(interface_object, interface_object)]
struct DupInterfaceObject {
    id: i64,
}

#[derive(InputObject)]
#[graphql(one_of, one_of)]
struct DupOneOf {
    a: Option<i64>,
    b: Option<String>,
}

#[derive(Scalar)]
#[graphql(specified_by = "https://a.example", specified_by = "https://b.example")]
struct DupSpecifiedBy(String);

struct Query;

#[object(shareable, shareable)]
impl Query {
    #[graphql(inaccessible, inaccessible)]
    fn ping() -> i64 {
        1
    }
}

fn main() {}
