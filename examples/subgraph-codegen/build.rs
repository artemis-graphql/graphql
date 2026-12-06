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
                // `DateTime` is epoch seconds in Rust and RFC 3339 on the
                // wire; the coercion is the hand-written example's.
                .scalar(
                    "DateTime",
                    ScalarType::new("crate::DateTime").coercion(
                        "artemis_example_subgraph::datetime::serialize",
                        "artemis_example_subgraph::datetime::parse_value",
                    ),
                )
                // Dataloader-backed, so async.
                .resolve_async("Query.product")
                // An async list: `@stream` sends each product as it comes.
                .list_stream("Query.products")
                .entity_async("Product")
                // A field resolver instead of a struct field, reading the
                // warehouse code the struct carries but the schema hides.
                .resolve_async("Product.warehouse")
                .extra_field("Product", "warehouseCode", "String"),
        )
        .generate()?;
    Ok(())
}
