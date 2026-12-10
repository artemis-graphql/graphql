//! `SubgraphBuilder::add_transformed`: building from an already transformed
//! subgraph is equivalent to building from its SDL.

use artemis_federation::{DiagnosticCode, SubgraphBuilder, TransformedSubgraph};

const SDL: &str = r#"
extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@external", "@requires"])
type Query { me: User }
type User @key(fields: "id") { id: ID! name: String @external total: Int @requires(fields: "name") }
extend type Review @key(fields: "id") { id: ID! }
"#;

#[test]
fn building_from_a_transformed_subgraph_matches_building_from_sdl() {
    let from_sdl = SubgraphBuilder::new()
        .add_sdl(SDL)
        .sync_entity_resolver("User", |_ctx, rep| Ok(rep.into_value()))
        .build()
        .expect("builds from SDL");
    let from_transformed = SubgraphBuilder::new()
        .add_transformed(TransformedSubgraph::from_sdl(SDL).expect("transforms"))
        .sync_entity_resolver("User", |_ctx, rep| Ok(rep.into_value()))
        .build()
        .expect("builds from the transform");
    assert_eq!(from_sdl.sdl(), from_transformed.sdl());
    assert_eq!(
        format!("{:?}", from_sdl.metadata()),
        format!("{:?}", from_transformed.metadata())
    );
    let type_names = |s: &artemis_federation::Subgraph| {
        let mut names: Vec<String> = s.schema().types().iter().map(|(n, _)| n.clone()).collect();
        names.sort();
        names
    };
    assert_eq!(type_names(&from_sdl), type_names(&from_transformed));
}

#[test]
fn sdl_added_next_to_a_transformed_subgraph_fails_the_build() {
    let err = SubgraphBuilder::new()
        .add_transformed(TransformedSubgraph::from_sdl(SDL).expect("transforms"))
        .add_sdl("type Extra { id: ID }")
        .build()
        .expect_err("mixed sources are rejected");
    assert!(err.has(DiagnosticCode::InvalidGraphQL));
}
