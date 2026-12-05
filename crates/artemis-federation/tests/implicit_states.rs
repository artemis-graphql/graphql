//! Regression tests for the implicit-state bugs found by model-checking
//! `artemis-federation` (see `spec/README.md`). Each test failed before its fix.

mod common;

use artemis_core::{PathSegment, Value};
use artemis_federation::{
    ErrorCode, FederationError, RepresentationEntityResolver, Subgraph, SubgraphBuilder,
};
use common::{reps, run};

fn build(sdl: &str) -> Result<Subgraph, FederationError> {
    SubgraphBuilder::new()
        .add_sdl(sdl)
        .entity_resolver("P", RepresentationEntityResolver)
        .build()
}

fn assert_link_usage_error(sdl: &str, needle: &str) {
    match build(sdl) {
        Ok(s) => panic!(
            "accepted as federation {:?}; entities: {:?}",
            s.metadata().spec.version(),
            s.metadata().entities.keys().collect::<Vec<_>>()
        ),
        Err(err) => {
            assert!(
                err.has_code(ErrorCode::InvalidLinkDirectiveUsage),
                "unexpected errors: {err}"
            );
            assert!(err.to_string().contains(needle), "{err}");
        }
    }
}

// ---------------------------------------------------------------------------
// L-1 (LinkResolutionAsIs.tla, NoIgnoredSpecLink): a federation @link written
// with a directive name other than the link directive was skipped silently,
// and the subgraph was built as federation v1 (its renamed @key was ignored).
// ---------------------------------------------------------------------------

#[test]
fn federation_link_under_the_wrong_directive_name_is_an_error() {
    // The link spec is linked as @lk, then federation is linked with @link.
    assert_link_usage_error(
        r#"
        extend schema
          @lk(url: "https://specs.apollo.dev/link/v1.0", as: "lk")
          @link(url: "https://specs.apollo.dev/federation/v2.3", import: [{ name: "@key", as: "@primaryKey" }])
        type Query { a: Int }
        type P @primaryKey(fields: "id") { id: ID! }
        "#,
        "@link",
    );
}

#[test]
fn federation_link_without_the_link_directive_is_an_error() {
    // Shortest trace: one application, named @lk, with no link-spec bootstrap.
    assert_link_usage_error(
        r#"
        extend schema @lk(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
        type Query { a: Int }
        type P @key(fields: "id") { id: ID! }
        "#,
        "@lk",
    );
}

// ---------------------------------------------------------------------------
// L-2 (LinkResolutionAsIs.tla, LinkNameMatchesNamespace): the link directive
// took the name of whichever application linked the link spec, ignoring its
// `as:`, so the link directive and the link spec's namespace disagreed.
// ---------------------------------------------------------------------------

#[test]
fn link_spec_application_must_use_its_own_as_name() {
    // `as: "lk"` renames the link directive to @lk, so the federation link
    // written as @lk was skipped and the schema was built as federation v1.
    assert_link_usage_error(
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0", as: "lk")
          @lk(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
        type Query { a: Int }
        type P @key(fields: "id") { id: ID! }
        "#,
        "as: \"lk\"",
    );
    // Without `as:` the link directive is @link; generated
    // `directive @lk(..., for: link__Purpose)` mixed the two names.
    assert_link_usage_error(
        r#"
        extend schema
          @lk(url: "https://specs.apollo.dev/link/v1.0")
          @lk(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
        type Query { a: Int }
        type P @key(fields: "id") { id: ID! }
        "#,
        "@lk",
    );
}

#[test]
fn consistently_renamed_link_directive_still_works() {
    let s = build(
        r#"
        extend schema
          @lk(url: "https://specs.apollo.dev/link/v1.0", as: "lk")
          @lk(url: "https://specs.apollo.dev/federation/v2.3", import: [{ name: "@key", as: "@primaryKey" }])
        type Query { a: Int }
        type P @primaryKey(fields: "id") { id: ID! }
        "#,
    )
    .expect("valid subgraph");
    assert!(s.metadata().spec.is_fed2());
    assert_eq!(s.metadata().spec.link_directive_name(), "lk");
    assert!(s.metadata().entity("P").is_some());
}

// ---------------------------------------------------------------------------
// E-1 (EntitiesAsIs.tla, ResultTypeMatches): a batch result was slotted back
// without checking that its __typename is a possible type of the
// representation's type, so a representation of one entity resolved as
// another.
// ---------------------------------------------------------------------------

const ENTITY_SDL: &str = r#"
extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
type Query { a: Int }
type P @key(fields: "id") { id: ID! }
type U @key(fields: "id") { id: ID! name: String }
interface Node @key(fields: "id") { id: ID! }
type N1 implements Node @key(fields: "id") { id: ID! }
"#;

const Q: &str = "query($representations: [_Any!]!) { _entities(representations: $representations) { __typename ... on U { name } } }";

fn returns_a_user() -> Value {
    Value::object([
        ("__typename", Value::from("U")),
        ("id", Value::from("1")),
        ("name", Value::from("not a P")),
    ])
}

fn entity_subgraph() -> Subgraph {
    SubgraphBuilder::new()
        .add_sdl(ENTITY_SDL)
        .entity_resolver_fn("P", |_, _| Ok(returns_a_user()))
        .entity_resolver_fn("Node", |_, _| Ok(returns_a_user()))
        .entity_resolver("U", RepresentationEntityResolver)
        .entity_resolver("N1", RepresentationEntityResolver)
        .build()
        .expect("valid subgraph")
}

fn assert_slot_failed(representation: &str, needle: &str) {
    let subgraph = entity_subgraph();
    let response = run(subgraph.schema(), Q, Some(&reps(representation)));
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[null]}"#,
        "errors: {:?}",
        response.errors
    );
    assert_eq!(response.errors.len(), 1, "{:?}", response.errors);
    assert!(
        response.errors[0].message.contains(needle),
        "{}",
        response.errors[0].message
    );
    assert_eq!(
        response.errors[0].path,
        vec![
            PathSegment::Field("_entities".to_owned()),
            PathSegment::Index(0)
        ]
    );
}

#[test]
fn object_entity_cannot_resolve_to_another_entity_type() {
    assert_slot_failed(r#"[{ __typename: "P", id: "1" }]"#, "\"U\"");
}

#[test]
fn interface_entity_resolves_only_to_its_implementations() {
    assert_slot_failed(r#"[{ __typename: "Node", id: "1" }]"#, "\"U\"");
}
