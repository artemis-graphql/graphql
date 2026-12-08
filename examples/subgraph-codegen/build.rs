//! Generates the inventory subgraph's Rust types, resolver traits and
//! registration from its SDL (shared with `examples/subgraph`) into
//! `$OUT_DIR/artemis_schema.rs`.

use artemis_codegenerator::{CodegenError, Config, Generator, ScalarType};

fn main() -> Result<(), CodegenError> {
    Generator::new()
        // A directory: adding an SDL file to it re-runs this script.
        .schema("../subgraph/schema")
        .config(
            Config::new()
                // `DateTime` is the shared newtype from `artemis_example_subgraph`,
                // epoch seconds internally and RFC 3339 on the wire.
                .scalar(
                    "DateTime",
                    ScalarType::new("artemis_example_subgraph::DateTime").coercion(
                        "artemis_example_subgraph::datetime::serialize",
                        "artemis_example_subgraph::datetime::parse_value",
                    ),
                )
                // Bind GraphQL object types directly to the shared domain structs
                // (`#[derive(SimpleObject)]`), using the zero-copy typed-parent fast path.
                .map_type("Product", "artemis_example_subgraph::Product")
                .map_type("Warehouse", "artemis_example_subgraph::Warehouse")
                .map_type("Viewer", "artemis_example_subgraph::Viewer")
                // Match the shared integer types on arguments.
                .arg_type("Query.products", "first", "usize")
                .arg_type("Mutation.restock", "quantity", "i64")
                // Dataloader-backed, so async.
                .resolve_async("Query.product")
                // An async list: `@stream` sends each product as it comes.
                .list_stream("Query.products")
                .entity_async("Product")
                // A field resolver receiving `parent: &Product` (including its
                // `#[graphql(internal)] warehouse` field).
                .resolve_async("Product.warehouse"),
        )
        .generate()?;
    Ok(())
}
