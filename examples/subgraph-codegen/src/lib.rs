//! The example inventory subgraph of `artemis-example-subgraph`, written
//! against Rust types and resolver traits that `artemis-codegenerator`
//! generates from its SDL in `build.rs`.
//!
//! Everything except the resolvers — the store, the dataloaders, the
//! domain error, the `DateTime` coercion and the SDL — is shared with the
//! hand-written example, and `tests/equivalence.rs` checks that both
//! servers answer the same requests identically (data, errors and
//! dataloader batches).
//!
//! Compare with `artemis_example_subgraph::server`:
//!
//! - the build script generates [`schema`] from `schema/inventory.graphql`:
//!   a struct per object type (`schema::Product`, `schema::Warehouse`,
//!   `schema::Viewer`), an argument struct per field with arguments
//!   (`schema::QueryProductArgs`), the `Product` entity key
//!   (`schema::ProductKey`), and a resolver trait per type that needs code
//!   (`schema::QueryResolvers`, `schema::MutationResolvers`,
//!   `schema::SubscriptionResolvers`, `schema::ProductResolvers`,
//!   `schema::ProductEntity`);
//! - [`InventoryResolvers`] implements those traits with typed arguments,
//!   parents and results: leaving a method out, or giving it the wrong
//!   signature, does not compile;
//! - `schema::register` adds the SDL, the `DateTime` coercion and every
//!   resolver in one [`Registration`](artemis_server::Registration);
//! - `SubscriptionResolvers::stock_changed` returns the store's changes as
//!   a typed `EventStream<schema::Product>`, and `QueryResolvers::products`
//!   (`Config::list_stream`) the stream of its items.
//!
//! The transports (GraphQL over HTTP and SSE at `/graphql`, WebSocket at
//! `/graphql/ws`) are the hand-written example's [`routes`].
//!
//! Run it with `cargo run -p artemis-example-subgraph-codegen`.

use std::future::Future;
use std::sync::Arc;

use artemis_axum::ws::Shutdown;
use artemis_server::{
    Ctx, EntityCtx, Error, EventStream, FromValue, IntoValue, Server, Value, codes,
};
use axum::Router;

pub use artemis_example_subgraph::{
    Inventory, InventoryError, ProductLoader, SCHEMA, USER_HEADER, Viewer, WarehouseLoader, routes,
    serve_with,
};

include!(concat!(env!("OUT_DIR"), "/artemis_schema.rs"));

use schema::{
    MutationRestockArgs, Product, ProductKey, ProductRef, QueryProductArgs, QueryProductsArgs,
    SubscriptionStockChangedArgs, Warehouse,
};

/// An instant, in seconds since the Unix epoch: the Rust type of the
/// `DateTime` scalar (`Config::scalar` in `build.rs`). Its conversions are
/// to and from the scalar's internal value (an `Int`); the registered
/// coercion turns that into RFC 3339 on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime(pub i64);

impl FromValue for DateTime {
    fn from_value(value: &Value) -> Result<Self, Error> {
        i64::from_value(value).map(Self)
    }
}

impl IntoValue for DateTime {
    fn into_value(self) -> Value {
        Value::Int(self.0)
    }
}

/// A store record as the generated `Product`.
fn product(record: &artemis_example_subgraph::Product) -> Product {
    Product {
        sku: record.sku.clone(),
        name: record.name.clone(),
        stock: i32::try_from(record.stock).unwrap_or(i32::MAX),
        updated_at: DateTime(record.updated_at),
        warehouse_code: record.warehouse.clone(),
    }
}

/// A product as the shared product loader returns it (a `Value`), as the
/// generated `Product`.
fn loaded_product(value: Option<&Value>) -> Result<Option<Product>, Error> {
    value.map(Product::from_value).transpose()
}

/// The subgraph's resolvers.
pub struct InventoryResolvers;

impl schema::QueryResolvers for InventoryResolvers {
    /// Through this request's product loader, so `_entities` and `product`
    /// share one batch and cache.
    async fn product(
        &self,
        ctx: &Ctx<'_>,
        args: QueryProductArgs,
    ) -> Result<Option<Product>, Error> {
        let loader = ctx.loader::<String, ProductLoader>()?;
        loaded_product(loader.load(args.sku).await?.as_ref())
    }

    /// An async list (`Config::list_stream`): the stream of its items.
    fn products(
        &self,
        ctx: &Ctx<'_>,
        args: QueryProductsArgs,
    ) -> Result<EventStream<Product>, Error> {
        let first = match args.first {
            None => 10,
            Some(n) => usize::try_from(n).map_err(|_| {
                Error::new("argument \"first\": expected non-negative Int, found Int")
                    .with_code(codes::BAD_USER_INPUT)
            })?,
        };
        let inventory = ctx.try_data::<Inventory>()?;
        let products = inventory.list(first, args.updated_since.map(|d| d.0));
        let items: Vec<_> = products.iter().map(|p| Ok(product(p))).collect();
        Ok(Box::pin(artemis_server::stream::iter(items)))
    }

    fn me(&self, ctx: &Ctx<'_>) -> Result<Option<schema::Viewer>, Error> {
        Ok(ctx
            .data::<Viewer>()
            .map(|v| schema::Viewer { id: v.id.clone() }))
    }
}

impl schema::MutationResolvers for InventoryResolvers {
    fn restock(&self, ctx: &Ctx<'_>, args: MutationRestockArgs) -> Result<Product, Error> {
        if ctx.data::<Viewer>().is_none() {
            return Err(
                Error::new(format!("restocking requires the {USER_HEADER} header"))
                    .with_code(codes::UNAUTHENTICATED),
            );
        }
        let record = ctx
            .try_data::<Inventory>()?
            .restock(&args.sku, i64::from(args.quantity))?;
        Ok(product(&record))
    }
}

impl schema::SubscriptionResolvers for InventoryResolvers {
    /// The store's stock changes, as generated `Product`s.
    fn stock_changed(
        &self,
        ctx: &Ctx<'_>,
        args: SubscriptionStockChangedArgs,
    ) -> Result<EventStream<Product>, Error> {
        let changes = ctx
            .try_data::<Inventory>()?
            .stock_changes(args.sku, |record| Ok(product(record)));
        Ok(Box::pin(changes))
    }
}

impl schema::ProductResolvers for InventoryResolvers {
    /// A product's warehouse, batched per level by the warehouse loader;
    /// the parent carries the warehouse code (`Config::extra_field`).
    fn warehouse<'a>(
        &'a self,
        ctx: &Ctx<'_>,
        parent: ProductRef<'_>,
    ) -> impl Future<Output = Result<Warehouse, Error>> + Send + use<'a> {
        let loader = ctx.loader::<String, WarehouseLoader>();
        let code = parent.warehouse_code().map(str::to_owned);
        async move {
            let code = code?;
            let warehouse = loader?.load(code.clone()).await?;
            let warehouse = warehouse
                .ok_or_else(|| Error::internal_message(format!("warehouse {code} is missing")))?;
            Warehouse::from_value(&warehouse)
        }
    }
}

impl schema::ProductEntity for InventoryResolvers {
    /// `Product` entities by SKU, through the product loader.
    async fn resolve_reference(
        &self,
        ctx: &EntityCtx<'_>,
        key: ProductKey,
    ) -> Result<Option<Product>, Error> {
        let loader = ctx.loader::<String, ProductLoader>()?;
        loaded_product(loader.load(key.sku).await?.as_ref())
    }
}

/// Build the subgraph's GraphQL server over `inventory`.
pub fn server(inventory: &Arc<Inventory>) -> Result<Server, artemis_server::BuildError> {
    Server::builder()
        // `@defer` / `@stream`: multipart over HTTP, payloads over SSE and WS.
        .incremental_delivery(true)
        .app_data_arc(Arc::clone(inventory))
        .batch_loader(ProductLoader(Arc::clone(inventory)))
        .batch_loader(WarehouseLoader(Arc::clone(inventory)))
        .map_error::<InventoryError>()
        .register(schema::register(InventoryResolvers))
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
