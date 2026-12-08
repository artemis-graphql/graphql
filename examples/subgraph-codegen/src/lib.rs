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
//!   type aliases binding `schema::Product`, `schema::Warehouse`, and
//!   `schema::Viewer` directly to the shared domain structs (via
//!   `Config::map_type`), an argument struct per field with arguments
//!   (`schema::QueryProductArgs`), the `Product` entity key
//!   (`schema::ProductKey`), and a resolver trait per type that needs code
//!   (`schema::QueryResolvers`, `schema::MutationResolvers`,
//!   `schema::SubscriptionResolvers`, `schema::ProductResolvers`,
//!   `schema::ProductEntity`);
//! - [`InventoryResolvers`] implements those traits with typed arguments,
//!   typed parents (`&Product` via `Ctx::parent::<Product>()`), and domain
//!   results — no converter functions or field-by-field copies: leaving a
//!   method out, or giving it the wrong signature, does not compile;
//! - `schema::register` adds the SDL, the `DateTime` coercion and every
//!   resolver in one [`Registration`](artemis_server::Registration);
//! - `SubscriptionResolvers::stock_changed` returns the store's changes as
//!   a typed `EventStream<Product>`, and `QueryResolvers::products`
//!   (`Config::list_stream`) the stream of its items.
//!
//! The transports (GraphQL over HTTP and SSE at `/graphql`, WebSocket at
//! `/graphql/ws`) are the hand-written example's [`routes`].
//!
//! Run it with `cargo run -p artemis-example-subgraph-codegen`.

use std::future::Future;
use std::sync::Arc;

use artemis_axum::Shutdown;
use artemis_server::{Ctx, EntityCtx, Error, EventStream, Server, codes};
use axum::Router;

pub use artemis_example_subgraph::{
    DateTime, Inventory, InventoryError, Product, ProductLoader, SCHEMA, USER_HEADER, Viewer,
    Warehouse, WarehouseLoader, routes, serve_with,
};

include!(concat!(env!("OUT_DIR"), "/artemis_schema.rs"));

use schema::{
    MutationRestockArgs, ProductKey, QueryProductArgs, QueryProductsArgs,
    SubscriptionStockChangedArgs,
};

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
        Ok(ctx.loader::<ProductLoader>()?.load(args.sku).await?)
    }

    /// An async list (`Config::list_stream`): the stream of its items.
    fn products(
        &self,
        ctx: &Ctx<'_>,
        args: QueryProductsArgs,
    ) -> Result<EventStream<Product>, Error> {
        let products = ctx
            .data::<Inventory>()?
            .list(args.first.unwrap_or(10), args.updated_since);
        Ok(Box::pin(artemis_server::stream::iter(
            products.into_iter().map(Ok),
        )))
    }

    fn me(&self, ctx: &Ctx<'_>) -> Result<Option<Viewer>, Error> {
        Ok(ctx.data_opt::<Viewer>().cloned())
    }
}

impl schema::MutationResolvers for InventoryResolvers {
    fn restock(&self, ctx: &Ctx<'_>, args: MutationRestockArgs) -> Result<Product, Error> {
        if ctx.data_opt::<Viewer>().is_none() {
            return Err(
                Error::new(format!("restocking requires the {USER_HEADER} header"))
                    .with_code(codes::UNAUTHENTICATED),
            );
        }
        Ok(ctx.data::<Inventory>()?.restock(&args.sku, args.quantity)?)
    }
}

impl schema::SubscriptionResolvers for InventoryResolvers {
    /// The store's stock changes as shared `Product`s.
    fn stock_changed(
        &self,
        ctx: &Ctx<'_>,
        args: SubscriptionStockChangedArgs,
    ) -> Result<EventStream<Product>, Error> {
        let changes = ctx
            .data::<Inventory>()?
            .stock_changes(args.sku, |record| Ok(record.clone()));
        Ok(Box::pin(changes))
    }
}

impl schema::ProductResolvers for InventoryResolvers {
    /// A product's warehouse, batched per level by the warehouse loader;
    /// receives `&Product` via the typed-parent fast path (`Ctx::parent`).
    fn warehouse<'a>(
        &'a self,
        ctx: &Ctx<'_>,
        parent: &Product,
    ) -> impl Future<Output = Result<Warehouse, Error>> + Send + use<'a> {
        let loader = ctx.loader::<WarehouseLoader>();
        let code = parent.warehouse.clone();
        async move {
            loader?
                .load(code.clone())
                .await?
                .ok_or_else(|| Error::internal_message(format!("warehouse {code} is missing")))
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
        Ok(ctx.loader::<ProductLoader>()?.load(key.sku).await?)
    }
}

/// Build the subgraph's GraphQL server over `inventory`.
pub fn server(inventory: &Arc<Inventory>) -> Result<Server, artemis_server::BuildError> {
    Server::builder()
        // `@defer` / `@stream`: multipart over HTTP, payloads over SSE and WS.
        .incremental_delivery(true)
        .app_data_arc(Arc::clone(inventory))
        .loader(ProductLoader(Arc::clone(inventory)))
        .loader(WarehouseLoader(Arc::clone(inventory)))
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
