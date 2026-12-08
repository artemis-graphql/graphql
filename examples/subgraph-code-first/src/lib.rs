//! The example inventory subgraph of `artemis-example-subgraph`, defined
//! completely code-first with `artemis-code-first` (no `.graphql` file).
//!
//! Everything except the schema definition and registrations — the store,
//! the dataloaders, the domain error, the `DateTime` coercion and the HTTP/WS
//! routes — is shared with `artemis-example-subgraph`. `tests/equivalence.rs`
//! checks that both servers answer every request identically (data, errors,
//! federation `_entities`, dataloader batches, SSE and WebSocket transcripts).
//!
//! Run it with `cargo run -p artemis-example-subgraph-code-first`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use artemis_axum::Shutdown;
use artemis_code_first::{CodeFirstSchema, Id, Scalar, SimpleObject, object};
use artemis_dataloader::{BatchLoader, DataLoader};
use artemis_example_subgraph::datetime;
use artemis_server::stream::{Iter, Stream, iter};
use artemis_server::{Error, Server, Value, codes};
use axum::Router;

pub use artemis_example_subgraph::{
    DateTime as StoreDateTime, Inventory, InventoryError, Product as StoreProduct, ProductLoader,
    USER_HEADER, Viewer as RequestViewer, Warehouse as StoreWarehouse, WarehouseLoader, routes,
    serve_with,
};

/// An instant in UTC, as an RFC 3339 string: `2024-01-31T12:00:00Z`.
#[derive(Scalar, Debug, Clone, Copy, PartialEq, Eq)]
#[graphql(serialize = datetime::serialize, parse = datetime::parse_value)]
pub struct DateTime(pub i64);

/// A product stocked by this subgraph; other subgraphs extend it by SKU.
#[derive(SimpleObject, Debug, Clone)]
#[graphql(key = "sku", complex)]
pub struct Product {
    /// Stock keeping unit.
    pub sku: Id,
    /// Product display name.
    pub name: String,
    /// Units currently in stock.
    pub stock: i64,
    /// Last modification timestamp.
    pub updated_at: DateTime,
    /// Hidden warehouse code used by the `warehouse` field resolver.
    #[graphql(internal)]
    pub warehouse_code: String,
}

impl From<&StoreProduct> for Product {
    fn from(p: &StoreProduct) -> Self {
        Self {
            sku: p.sku.clone(),
            name: p.name.clone(),
            stock: p.stock,
            updated_at: DateTime(p.updated_at.0),
            warehouse_code: p.warehouse.clone(),
        }
    }
}

impl From<StoreProduct> for Product {
    fn from(p: StoreProduct) -> Self {
        Self {
            sku: p.sku,
            name: p.name,
            stock: p.stock,
            updated_at: DateTime(p.updated_at.0),
            warehouse_code: p.warehouse,
        }
    }
}

/// Batch-loads code-first [`Product`]s by delegating to the shared
/// [`ProductLoader`], so `Query.product` and `_entities` share one batch and
/// cache while returning the code-first `Product` type directly.
#[derive(Clone)]
struct CodeFirstProductLoader(ProductLoader);

impl BatchLoader for CodeFirstProductLoader {
    type Key = String;
    type Value = Product;
    type Error = Infallible;

    async fn load(&self, skus: &[String]) -> Result<HashMap<String, Product>, Infallible> {
        let loaded = self.0.load(skus).await?;
        Ok(loaded
            .into_iter()
            .map(|(k, v)| (k, Product::from(v)))
            .collect())
    }
}

#[object(complex)]
#[entity(key = "sku", loader = CodeFirstProductLoader)]
impl Product {
    /// The warehouse holding this product, batched per level by the warehouse loader.
    async fn warehouse(&self, warehouses: DataLoader<WarehouseLoader>) -> Result<Warehouse, Error> {
        let code = self.warehouse_code.clone();
        let loaded = warehouses
            .load(code.clone())
            .await?
            .ok_or_else(|| Error::internal_message(format!("warehouse {code} is missing")))?;
        Ok(Warehouse::from(loaded))
    }
}

/// A warehouse holding inventory.
#[derive(SimpleObject, Debug, Clone)]
pub struct Warehouse {
    /// Short warehouse code.
    pub code: Id,
    /// City where the warehouse is located.
    pub city: String,
}

impl From<StoreWarehouse> for Warehouse {
    fn from(w: StoreWarehouse) -> Self {
        Self {
            code: w.code,
            city: w.city,
        }
    }
}

/// The authenticated caller identified by `x-user-id`.
#[derive(SimpleObject, Debug, Clone)]
pub struct Viewer {
    /// Caller identifier.
    pub id: Id,
}

/// Root query operations.
pub struct Query;

#[object]
impl Query {
    /// A product by SKU, or null if there is none.
    async fn product(
        sku: Id,
        products: DataLoader<CodeFirstProductLoader>,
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
        let products = inventory.list(
            first.unwrap_or(10),
            updated_since.map(|d| StoreDateTime(d.0)),
        );
        iter(products.into_iter().map(Product::from).collect::<Vec<_>>())
    }

    /// The caller identified by the `x-user-id` header.
    fn me(#[data] viewer: Option<&RequestViewer>) -> Option<Viewer> {
        viewer.map(|v| Viewer { id: v.id.clone() })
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
        #[data] viewer: Option<&RequestViewer>,
        #[data] inventory: &Inventory,
    ) -> Result<Product, Error> {
        if viewer.is_none() {
            return Err(
                Error::new(format!("restocking requires the {USER_HEADER} header"))
                    .with_code(codes::UNAUTHENTICATED),
            );
        }
        Ok(Product::from(inventory.restock(&sku, quantity)?))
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
        inventory.stock_changes(sku.map(Id::into_inner), |p| Product::from(p))
    }
}

/// Build the code-first schema definition (useful for inspecting `.to_sdl()`).
pub fn schema() -> CodeFirstSchema {
    CodeFirstSchema::builder()
        .query(Query)
        .mutation(Mutation)
        .subscription(Subscription)
        .build()
}

/// Build the subgraph's GraphQL server over `inventory`.
pub fn server(inventory: &Arc<Inventory>) -> Result<Server, artemis_server::BuildError> {
    Server::builder()
        .incremental_delivery(true)
        .app_data_arc(Arc::clone(inventory))
        .loader(CodeFirstProductLoader(ProductLoader(Arc::clone(inventory))))
        .loader(WarehouseLoader(Arc::clone(inventory)))
        .map_error::<InventoryError>()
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

// Keep `Value` import used in doc examples/tests if needed.
#[allow(dead_code)]
fn _value_check(_: Value) {}
