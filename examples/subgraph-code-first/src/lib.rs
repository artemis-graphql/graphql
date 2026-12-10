//! The example inventory subgraph of `artemis-example-subgraph`, defined
//! completely code-first with `artemis-code-first` (no `.graphql` file).
//!
//! Everything except the root schema objects and resolvers — the domain types
//! (`Product`, `Warehouse`, `Viewer`, `DateTime`), the store, the dataloaders,
//! the domain error, the `DateTime` coercion and the HTTP/WS routes — is
//! shared directly with `artemis-example-subgraph` because the unified derives
//! emit both value conversions and schema metadata. `tests/equivalence.rs`
//! checks that both servers answer every request identically (data, errors,
//! federation `_entities`, dataloader batches, SSE and WebSocket transcripts).
//!
//! Run it with `cargo run -p artemis-example-subgraph-code-first`.

use std::sync::Arc;

use artemis_axum::Shutdown;
use artemis_code_first::{CodeFirstSchema, Id, object};
use artemis_dataloader::DataLoader;
use artemis_server::stream::{Iter, Stream, iter};
use artemis_server::{Error, Server, codes};
use axum::Router;

pub use artemis_example_subgraph::{
    DateTime, Inventory, InventoryError, Product, ProductLoader, USER_HEADER, Viewer, Warehouse,
    WarehouseLoader, routes, serve_with,
};

/// Computed fields and federation entity resolver for the shared [`Product`]
/// domain type.
struct ProductResolvers;

#[object(extends, name = "Product")]
#[entity(key = "sku", loader = ProductLoader)]
impl ProductResolvers {
    /// The warehouse holding this product, batched per level by the warehouse loader.
    async fn warehouse(
        #[parent] product: &Product,
        warehouses: DataLoader<WarehouseLoader>,
    ) -> Result<Warehouse, Error> {
        warehouses
            .load(product.warehouse.clone())
            .await?
            .ok_or_else(|| {
                Error::internal_message(format!("warehouse {} is missing", product.warehouse))
            })
    }
}

/// Root query operations.
pub struct Query;

#[object]
impl Query {
    /// A product by SKU, or null if there is none.
    async fn product(
        sku: Id,
        products: DataLoader<ProductLoader>,
    ) -> Result<Option<Product>, Error> {
        Ok(products.load(sku.into_inner()).await?)
    }

    /// Products in SKU order, optionally only those updated at or after `updatedSince`.
    #[graphql(stream)]
    fn products(
        #[graphql(default = 10)] first: Option<usize>,
        updated_since: Option<DateTime>,
        #[data] inventory: &Inventory,
    ) -> Iter<std::vec::IntoIter<Product>> {
        iter(inventory.list(first.unwrap_or(10), updated_since))
    }

    /// The caller identified by the `x-user-id` header.
    fn me(#[data] viewer: Option<&Viewer>) -> Option<Viewer> {
        viewer.cloned()
    }
}

/// Root mutation operations.
pub struct Mutation;

#[object]
impl Mutation {
    /// Add `quantity` units to a product's stock. Requires an `x-user-id` header.
    fn restock(
        sku: Id,
        quantity: i64,
        #[data] viewer: Option<&Viewer>,
        #[data] inventory: &Inventory,
    ) -> Result<Product, Error> {
        if viewer.is_none() {
            return Err(
                Error::new(format!("restocking requires the {USER_HEADER} header"))
                    .with_code(codes::UNAUTHENTICATED),
            );
        }
        Ok(inventory.restock(&sku, quantity)?)
    }
}

/// Root subscription operations.
pub struct Subscription;

#[object(subscription)]
impl Subscription {
    /// Each product as `restock` changes it; only `sku`'s changes when given.
    fn stock_changed(
        sku: Option<Id>,
        #[data] inventory: &Inventory,
    ) -> impl Stream<Item = Product> + Send + use<> {
        inventory.stock_changes(sku.map(Id::into_inner), Product::clone)
    }
}

/// Build the code-first schema definition (useful for inspecting `.to_sdl()`).
pub fn schema() -> CodeFirstSchema {
    CodeFirstSchema::builder()
        .query(Query)
        .mutation(Mutation)
        .subscription(Subscription)
        .extend_object(ProductResolvers)
        .build()
}

/// Build the subgraph's GraphQL server over `inventory`.
pub fn server(inventory: &Arc<Inventory>) -> Result<Server, artemis_server::BuildError> {
    Server::builder()
        .incremental_delivery(true)
        .app_data_arc(Arc::clone(inventory))
        .loader(ProductLoader(Arc::clone(inventory)))
        .loader(WarehouseLoader(Arc::clone(inventory)))
        .map_error_impl::<InventoryError>()
        .register(schema())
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
