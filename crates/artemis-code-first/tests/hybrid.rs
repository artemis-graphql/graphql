//! Hybrid subgraph integration test: combining `.graphql` SDL +
//! `artemis-schema-first` + `artemis-code-first` in a single Rust module and
//! single `ServerBuilder` with zero macro collisions.

use artemis_code_first::{
    CodeFirstSchema, External, Id, SimpleObject, define_external_type, object,
};
use artemis_server::{Server, Value};
use artemis_test::Tester;

// ---------------------------------------------------------------------------
// Schema-first side (existing SDL + artemis-schema-first macros)
// ---------------------------------------------------------------------------

const LEGACY_SDL: &str = r#"
    extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])

    type Query {
        legacyUser(id: ID!, filter: LegacyFilter): LegacyUser
    }

    input LegacyFilter {
        includeInactive: Boolean = false
    }

    type LegacyUser @key(fields: "id") {
        id: ID!
        name: String!
    }
"#;

#[derive(artemis_schema_first::InputObject, Debug)]
struct LegacyFilter {
    #[graphql(default = false)]
    include_inactive: bool,
}

struct LegacyResolvers;

#[artemis_schema_first::resolvers]
impl LegacyResolvers {
    #[query]
    fn legacy_user(id: String, filter: Option<LegacyFilter>) -> Option<Value> {
        let include_inactive = filter.is_some_and(|f| f.include_inactive);
        if id == "u1" || (id == "u2" && include_inactive) {
            Some(Value::object([
                ("id", Value::from(id.as_str())),
                (
                    "name",
                    Value::from(if id == "u1" { "Ada" } else { "Grace" }),
                ),
            ]))
        } else {
            None
        }
    }

    #[entity(LegacyUser)]
    fn resolve_legacy_user(id: String) -> Option<Value> {
        (id == "u1")
            .then(|| Value::object([("id", Value::from("u1")), ("name", Value::from("Ada"))]))
    }
}

// ---------------------------------------------------------------------------
// Code-first side (new types + `extend type` on SDL-defined types)
// ---------------------------------------------------------------------------

// Marker to reference the SDL-defined `LegacyUser` type from code-first fields.
define_external_type!(LegacyUser);

/// A review authored by a user, defined purely code-first.
#[derive(SimpleObject, Debug, Clone)]
struct Review {
    id: Id,
    rating: i64,
    body: String,
    author: External<LegacyUser>,
}

/// Input object defined code-first — coexists with `artemis_schema_first::InputObject`.
#[derive(artemis_code_first::InputObject, Debug)]
struct ReviewFilter {
    #[graphql(default = 1)]
    min_rating: i64,
}

struct QueryExt;

#[object(extends, name = "Query")]
impl QueryExt {
    fn top_reviews(filter: Option<ReviewFilter>) -> Vec<Review> {
        let min = filter.map_or(1, |f| f.min_rating);
        let all = vec![
            Review {
                id: Id::from("r1"),
                rating: 5,
                body: "Stellar!".into(),
                author: External::new(Value::object([
                    ("id", Value::from("u1")),
                    ("name", Value::from("Ada")),
                ])),
            },
            Review {
                id: Id::from("r2"),
                rating: 2,
                body: "Okay".into(),
                author: External::new(Value::object([
                    ("id", Value::from("u1")),
                    ("name", Value::from("Ada")),
                ])),
            },
        ];
        all.into_iter().filter(|r| r.rating >= min).collect()
    }
}

struct LegacyUserExt;

#[object(extends, name = "LegacyUser")]
impl LegacyUserExt {
    /// Code-first field added onto the SDL-defined `LegacyUser` entity.
    fn reviews(#[parent("id")] user_id: String) -> Vec<Review> {
        if user_id == "u1" {
            vec![Review {
                id: Id::from("r1"),
                rating: 5,
                body: "Stellar!".into(),
                author: External::new(Value::object([
                    ("id", Value::from("u1")),
                    ("name", Value::from("Ada")),
                ])),
            }]
        } else {
            Vec::new()
        }
    }
}

#[tokio::test]
async fn hybrid_schema_first_and_code_first_subgraph() {
    let code_first = CodeFirstSchema::builder()
        // SDL already carries the federation @link directive.
        .disable_federation_link()
        .extend_object(QueryExt)
        .extend_object(LegacyUserExt)
        .build();

    let server = Server::builder()
        .sdl_named("legacy.graphql", LEGACY_SDL)
        .register(LegacyResolvers)
        .register(code_first)
        .build()
        .expect("hybrid server builds cleanly");

    let tester = Tester::new(server);

    // Query crosses from SDL-defined `Query.legacyUser` -> SDL `LegacyUser` ->
    // code-first `LegacyUser.reviews` -> code-first `Review.author` (SDL `LegacyUser`)!
    tester
        .execute(
            r#"{
                legacyUser(id: "u1") {
                    id
                    name
                    reviews {
                        id
                        rating
                        body
                        author { name }
                    }
                }
                topReviews(filter: { minRating: 4 }) {
                    id
                    rating
                    author { id name }
                }
            }"#,
        )
        .await
        .assert_ok()
        .assert_data(
            r#"{"legacyUser":{"id":"u1","name":"Ada","reviews":[{"id":"r1","rating":5,"body":"Stellar!","author":{"name":"Ada"}}]},"topReviews":[{"id":"r1","rating":5,"author":{"id":"u1","name":"Ada"}}]}"#,
        );

    // Federation `_entities` resolves the SDL entity AND resolves its code-first extended field!
    tester
        .query(
            "query($r: [_Any!]!) {
                _entities(representations: $r) {
                    ... on LegacyUser {
                        id
                        name
                        reviews { id rating }
                    }
                }
            }",
        )
        .variables_json(r#"{"r":[{"__typename":"LegacyUser","id":"u1"}]}"#)
        .execute()
        .await
        .assert_ok()
        .assert_data(
            r#"{"_entities":[{"id":"u1","name":"Ada","reviews":[{"id":"r1","rating":5}]}]}"#,
        );
}
