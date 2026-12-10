//! Snapshot tests: the generated code for the benchmark corpora (small,
//! medium, large), the federation corpus, the example inventory subgraph
//! and the edge-case fixtures, checked in under `tests/snapshots/`.
//!
//! The large corpus's output (150 copies of the medium corpus's domain
//! module: ~60 000 lines, 2 MB) is snapshotted as a digest — its size and
//! an FNV-1a hash in `tests/snapshots/large.digest` — rather than checked
//! in; the medium snapshot shows (and compiles) the same items.
//!
//! `tests/snapshots_compile.rs` compiles (and, under `cargo clippy
//! --all-targets`, lints) every snapshot. After an intended change to the
//! output, regenerate them with
//!
//! ```text
//! ARTEMIS_UPDATE_SNAPSHOTS=1 cargo test -p artemis-codegenerator --test snapshots
//! ```
//!
//! and review the diff.

use std::path::{Path, PathBuf};

use artemis_bench::corpora::{federation, graphql};
use artemis_codegenerator::{Config, Generator, Layout, ScalarType};

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The corpora's custom scalars: `DateTime` as a string, `JSON` passed
/// through as a `Value`.
fn corpus_config() -> Config {
    small_config().scalar("JSON", ScalarType::new("artemis_server::Value"))
}

/// `DateTime` as a string (the small corpus has no `JSON`).
fn small_config() -> Config {
    Config::new().scalar("DateTime", ScalarType::new("String"))
}

/// Every snapshot, by file name: the generator that produces it. All are
/// rendered as module files (`#[path] mod x;` in the compile test), and
/// SDL is given as strings so the embedded SDL does not depend on where
/// the repository is checked out.
#[allow(clippy::too_many_lines)] // a table of cases
fn cases() -> Vec<(&'static str, Generator)> {
    let inventory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/subgraph/schema/inventory.graphql");
    let inventory = std::fs::read_to_string(inventory).unwrap();
    vec![
        (
            "small",
            Generator::new()
                .schema_str("small.graphql", graphql::SMALL_SDL)
                .config(small_config()),
        ),
        (
            "medium",
            Generator::new()
                .schema_str("medium.graphql", graphql::medium_sdl())
                .config(corpus_config()),
        ),
        (
            "products",
            Generator::new().schema_str("products.graphql", federation::PRODUCTS_SDL),
        ),
        (
            // The configuration of examples/subgraph-codegen.
            "inventory",
            Generator::new()
                .schema_str("inventory.graphql", inventory)
                .config(
                    Config::new()
                        .scalar(
                            "DateTime",
                            ScalarType::new("crate::DateTime").coercion(
                                "crate::datetime::serialize",
                                "crate::datetime::parse_value",
                            ),
                        )
                        .resolver_async("Query.product")
                        .resolver_async("Product.warehouse")
                        .entity_async("Product")
                        .extra_field("Product", "warehouseCode", "String"),
                ),
        ),
        (
            "edge_cases",
            Generator::new()
                .schema_str("edge_cases.graphql", fixture("edge_cases.graphql"))
                .config(
                    Config::new()
                        .resolver("Person.friends")
                        .resolver_async("Tree.children")
                        .type_attribute("Keywords", "#[non_exhaustive]"),
                ),
        ),
        (
            "edge_cases_split",
            Generator::new()
                .schema_str("edge_cases.graphql", fixture("edge_cases.graphql"))
                .config(Config::new().layout(Layout::Split)),
        ),
        (
            "federation",
            Generator::new()
                .schema_str("federation.graphql", fixture("federation.graphql"))
                .config(Config::new().entity_async("Book")),
        ),
        (
            // The fewest items: imports only what is used.
            "minimal",
            Generator::new().schema_str("minimal.graphql", "type Query { hello: String }\n"),
        ),
        (
            // An entity with a key and nothing else.
            "key_only",
            Generator::new().schema_str(
                "key_only.graphql",
                "type Query { t: T }\ntype T @key(fields: \"id\") { id: ID! }\n",
            ),
        ),
        (
            // The schema the compile-fail tests in `tests/ui/` implement.
            "ui",
            Generator::new().schema_str(
                "ui.graphql",
                "type Query { book(id: ID!): Book books: [Book!]! }\n\
                 type Book { id: ID! title(upper: Boolean = false): String! }\n",
            ),
        ),
        (
            // The generated side of the runtime benches
            // (`benches/support/mod.rs`).
            "bench_runtime",
            Generator::new()
                .schema_str("bench_runtime.graphql", fixture("bench_runtime.graphql"))
                .config(
                    Config::new()
                        .resolver("Product.label")
                        .resolver_async("Product.author")
                        .resolver("Listing.summary")
                        .resolver("Listing.badge")
                        .resolver_async("Listing.author")
                        .resolver_async("Query.product")
                        .list_stream("Query.productStream")
                        .list_stream_async("Product.related")
                        .entity_async("Product")
                        .extra_field("Product", "authorId", "String")
                        .extra_field("Listing", "authorId", "String"),
                ),
        ),
        (
            "behaviour",
            Generator::new()
                .schema_str("behaviour.graphql", fixture("behaviour.graphql"))
                .config(behaviour_config()),
        ),
    ]
}

/// The configuration `tests/behaviour.rs` runs with (shared through the
/// snapshot it compiles).
fn behaviour_config() -> Config {
    Config::new()
        .scalar("Json", ScalarType::new("artemis_server::Value"))
        .resolver_async("Query.nodes")
        .resolver("Person.friend")
        .property("Person.greeting")
        .rename_type("Echo", "EchoOutput")
        .subscription_event("Subscription.greetings", "Person")
        .subscription_event_async("Subscription.names", "Person")
        .list_stream("Query.numbers")
        .list_stream_async("Query.people")
        .list_stream_async("Person.posts")
        .enum_derives([
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Hash",
            "PartialOrd",
            "Ord",
        ])
}

fn snapshot_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(format!("{name}.rs"))
}

#[test]
fn snapshots_match() {
    let update = std::env::var_os("ARTEMIS_UPDATE_SNAPSHOTS").is_some();
    let mut stale = Vec::new();
    for (name, generator) in cases() {
        let code = generator
            .module_file()
            .render()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let path = snapshot_path(name);
        let existing = std::fs::read_to_string(&path).ok();
        if existing.as_deref() == Some(code.as_str()) {
            continue;
        }
        if update {
            std::fs::write(&path, &code).unwrap();
        } else {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "snapshots differ from the generated code: {stale:?}\n\
         re-run with ARTEMIS_UPDATE_SNAPSHOTS=1 and review the diff"
    );
}

/// `lines bytes fnv1a64` of `code`.
fn digest(code: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in code.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{} {} {hash:016x}\n", code.lines().count(), code.len())
}

#[test]
fn large_snapshot_digest_matches() {
    // Without the 215 KB of SDL: the generated items are the point.
    let code = Generator::new()
        .schema_str("large.graphql", graphql::large_sdl())
        .config(corpus_config().embed_sdl(false))
        .module_file()
        .render()
        .unwrap();
    let digest = digest(&code);
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/large.digest");
    if std::env::var_os("ARTEMIS_UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, &digest).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&path).ok().as_deref(),
        Some(digest.as_str()),
        "the large corpus's output changed: re-run with ARTEMIS_UPDATE_SNAPSHOTS=1"
    );
}

#[test]
fn output_is_deterministic() {
    for (name, generator) in cases() {
        assert_eq!(
            generator.render().unwrap(),
            generator.render().unwrap(),
            "{name}"
        );
    }
}
