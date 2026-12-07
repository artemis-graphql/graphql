//! The example inventory subgraph of `artemis-example-subgraph`, with its
//! registrations written with `artemis-schema-first` instead of by hand.
//!
//! Everything except the registrations — the store, the dataloaders, the
//! domain error, the `DateTime` coercion and the SDL — is shared with the
//! hand-written example, and `tests/equivalence.rs` checks that both
//! servers answer the same requests identically (data, errors and
//! dataloader batches).
//!
//! Compare [`server`] with `artemis_example_subgraph::server`:
//!
//! - resolver functions take typed GraphQL arguments, injected data
//!   (`#[data]`), dataloaders and parent fields (`#[parent("...")]`) as
//!   parameters instead of pulling them out of a `Ctx`;
//! - `#[resolvers]` turns the impl block into one
//!   [`Registration`](artemis_server::Registration), registered with
//!   `ServerBuilder::register`;
//! - the `DateTime` scalar is a `#[derive(Scalar)]` newtype, used as an
//!   argument type and registering its own coercion;
//! - the `stockChanged` subscription is a `#[subscription]` function
//!   returning the store's stream of changes, and `products` a
//!   `#[query(stream)]` function returning the stream of its items;
//! - every name, argument and type is checked against
//!   `schema/inventory.graphql` at compile time (configured once in this
//!   crate's `Cargo.toml` under `[package.metadata.artemis]`).
//!
//! The transports (GraphQL over HTTP and SSE at `/graphql`, WebSocket at
//! `/graphql/ws`) are the hand-written example's [`routes`].
//!
//! Run it with `cargo run -p artemis-example-subgraph-macros`.

use std::sync::Arc;

use artemis_axum::ws::Shutdown;
use artemis_dataloader::DataLoader;
use artemis_example_subgraph::datetime;
use artemis_schema_first::{Scalar, resolvers};
use artemis_server::stream::{Iter, Stream, iter};
use artemis_server::{Error, Server, Value, codes};
use axum::Router;

pub use artemis_example_subgraph::{
    Inventory, InventoryError, Product, ProductLoader, SCHEMA, USER_HEADER, Viewer,
    WarehouseLoader, routes, serve_with,
};

/// An instant, in seconds since the Unix epoch; RFC 3339 on the wire.
#[derive(Scalar, Debug, Clone, Copy, PartialEq, Eq)]
#[graphql(serialize = datetime::serialize, parse = datetime::parse_value)]
pub struct DateTime(pub i64);

/// The subgraph's resolvers.
pub struct InventoryResolvers;

#[resolvers]
impl InventoryResolvers {
    /// A product by SKU, through this request's product loader (so
    /// `_entities` and `product` share one batch and cache).
    #[query]
    async fn product(
        sku: String,
        products: DataLoader<String, ProductLoader>,
    ) -> Result<Option<Value>, Error> {
        Ok(products.load(sku).await?)
    }

    /// Products in SKU order, as an async list: with `@stream` each is
    /// sent as the stream yields it.
    #[query(stream)]
    fn products(
        first: Option<usize>,
        updated_since: Option<DateTime>,
        #[data] inventory: &Inventory,
    ) -> Iter<std::vec::IntoIter<Value>> {
        let products = inventory.list(first.unwrap_or(10), updated_since.map(|d| d.0));
        iter(products.iter().map(Product::to_value).collect::<Vec<_>>())
    }

    /// The caller, if the request names one.
    #[query]
    fn me(#[data] viewer: Option<&Viewer>) -> Option<Value> {
        viewer.map(|v| Value::object([("id", Value::from(v.id.as_str()))]))
    }

    /// Add stock; requires a caller.
    #[mutation]
    fn restock(
        sku: String,
        quantity: i64,
        #[data] viewer: Option<&Viewer>,
        #[data] inventory: &Inventory,
    ) -> Result<Value, Error> {
        if viewer.is_none() {
            return Err(
                Error::new(format!("restocking requires the {USER_HEADER} header"))
                    .with_code(codes::UNAUTHENTICATED),
            );
        }
        Ok(inventory.restock(&sku, quantity)?.to_value())
    }

    /// Each product as `restock` changes it (only `sku`'s when given).
    #[subscription]
    fn stock_changed(
        sku: Option<String>,
        #[data] inventory: &Inventory,
    ) -> impl Stream<Item = Value> + Send + use<> {
        inventory.stock_changes(sku, Product::to_value)
    }

    /// A product's warehouse, batched per level by the warehouse loader.
    #[resolver(Product)]
    async fn warehouse(
        #[parent("warehouseCode")] code: String,
        warehouses: DataLoader<String, WarehouseLoader>,
    ) -> Result<Value, Error> {
        warehouses
            .load(code.clone())
            .await?
            .ok_or_else(|| Error::internal_message(format!("warehouse {code} is missing")))
    }

    /// `Product` entities: the `sku` key is the product loader's key.
    #[entity(Product, loader = ProductLoader)]
    fn product_reference(sku: String) -> String {
        sku
    }
}

/// Build the subgraph's GraphQL server over `inventory`.
pub fn server(inventory: &Arc<Inventory>) -> Result<Server, artemis_server::BuildError> {
    Server::builder()
        .sdl_named("inventory.graphql", SCHEMA)
        // `@defer` / `@stream`: multipart over HTTP, payloads over SSE and WS.
        .incremental_delivery(true)
        .app_data_arc(Arc::clone(inventory))
        .batch_loader(ProductLoader(Arc::clone(inventory)))
        .batch_loader(WarehouseLoader(Arc::clone(inventory)))
        .map_error::<InventoryError>()
        .register((DateTime::register_scalar, InventoryResolvers))
        .build()
}

/// The HTTP application: the shared routes (GraphQL over HTTP and SSE,
/// WebSocket, health) over this crate's [`server`].
pub fn app(inventory: &Arc<Inventory>) -> Result<Router, artemis_server::BuildError> {
    Ok(routes(server(inventory)?, &Shutdown::new()))
}

/// Serve the subgraph on `listener` until `shutdown` resolves.
pub async fn serve(
    listener: tokio::net::TcpListener,
    inventory: Arc<Inventory>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let server = server(&inventory).map_err(std::io::Error::other)?;
    serve_with(listener, server, shutdown).await
}
