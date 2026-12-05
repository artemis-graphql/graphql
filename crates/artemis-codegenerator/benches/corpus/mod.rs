//! The generation benches' inputs: the shared benchmark corpora, with
//! their custom scalars mapped.

use artemis_bench::corpora::graphql;
use artemis_codegenerator::{Config, Generator, ScalarType};

/// `(name, generator)` for the small, medium and large corpora.
pub(crate) fn all() -> Vec<(&'static str, Generator)> {
    let config = Config::new().scalar("DateTime", ScalarType::new("String"));
    let with_json = config
        .clone()
        .scalar("JSON", ScalarType::new("artemis_server::Value"));
    vec![
        (
            "small",
            Generator::new()
                .schema_str("small.graphql", graphql::SMALL_SDL)
                .config(config),
        ),
        (
            "medium",
            Generator::new()
                .schema_str("medium.graphql", graphql::medium_sdl())
                .config(with_json.clone()),
        ),
        (
            "large",
            Generator::new()
                .schema_str("large.graphql", graphql::large_sdl())
                .config(with_json),
        ),
    ]
}
