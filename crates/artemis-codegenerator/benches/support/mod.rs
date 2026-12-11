//! Shared workloads for the runtime benches: one schema
//! (`tests/fixtures/bench_runtime.graphql`), one typed store and the same
//! resolver logic, registered twice — by hand with `artemis-server`'s
//! dynamic API, and through the traits `artemis-codegenerator` generates
//! (the checked-in `tests/snapshots/bench_runtime.rs`).
//!
//! Both sides load through the same dataloaders and execute against the
//! same store, so the difference is what the typed layer costs: decoding
//! arguments and parents into structs, building structs and converting them
//! to values, and boxed item streams for list streams.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::missing_panics_doc,
    clippy::unnecessary_wraps,
    clippy::unused_async_trait_impl
)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

use artemis_dataloader::BatchLoader;
use artemis_server::stream::{Stream, iter};
use artemis_server::{
    Ctx, EntityCtx, Error, Request, Response, Server, ServerBuilder, StreamItem, Value,
};

#[allow(clippy::all, clippy::pedantic)]
#[rustfmt::skip]
#[path = "../../tests/snapshots/bench_runtime.rs"]
pub mod generated;

use generated::{
    Author, Listing, ListingFilter, ListingStatus, Order, Product, ProductFilter, ProductKey,
    ProductLookup, ProductRelatedArgs, QueryListingsArgs, QueryLookupArgs, QueryOrdersArgs,
    QueryProductArgs, QueryProductStreamArgs, QueryProductsArgs, SubscriptionProductUpdatesArgs,
};

pub const SDL: &str = include_str!("../../tests/fixtures/bench_runtime.graphql");

/// A product as the store keeps it.
#[derive(Debug, Clone)]
pub struct Record {
    id: String,
    name: String,
    price: i64,
    author_id: String,
}

/// A richer 9-field catalog listing for parent-heavy and conversion workloads.
#[derive(Debug, Clone)]
pub struct ListingRecord {
    id: String,
    sku: String,
    title: String,
    description: String,
    category: String,
    currency: String,
    status: ListingStatus,
    price: i64,
    author_id: String,
}

/// An author as its loader returns it.
#[derive(Debug, Clone)]
pub struct AuthorRecord {
    id: String,
    name: String,
}

/// The in-memory store.
pub struct Store {
    products: Vec<Record>,
    listings: Vec<ListingRecord>,
}

impl Store {
    pub fn new(n: usize) -> Arc<Self> {
        let products = (0..n)
            .map(|i| Record {
                id: format!("p{i}"),
                name: format!("Product {i}"),
                price: i64::try_from(i * 7 % 100).unwrap(),
                author_id: format!("a{}", i % 8),
            })
            .collect();
        let categories = ["books", "electronics", "home", "garden"];
        let statuses = [
            ListingStatus::Active,
            ListingStatus::Active,
            ListingStatus::Draft,
            ListingStatus::Archived,
        ];
        let listings = (0..n)
            .map(|i| ListingRecord {
                id: format!("l{i}"),
                sku: format!("SKU-{i:04}"),
                title: format!("Listing Title {i}"),
                description: format!("Detailed catalog description for listing number {i}"),
                category: categories[i % categories.len()].to_owned(),
                currency: "USD".to_owned(),
                status: statuses[i % statuses.len()],
                price: i64::try_from(10 + (i * 11 % 200)).unwrap(),
                author_id: format!("a{}", i % 8),
            })
            .collect();
        Arc::new(Self { products, listings })
    }

    fn get(&self, id: &str) -> Option<&Record> {
        self.products.iter().find(|p| p.id == id)
    }

    fn get_by_name(&self, name: &str) -> Option<&Record> {
        self.products.iter().find(|p| p.name == name)
    }

    fn list(&self, first: usize, min_price: Option<i64>, contains: Option<&str>) -> Vec<&Record> {
        self.products
            .iter()
            .filter(|p| {
                min_price.is_none_or(|m| p.price >= m)
                    && contains.is_none_or(|c| p.name.contains(c))
            })
            .take(first)
            .collect()
    }

    fn list_listings(
        &self,
        limit: usize,
        status: Option<ListingStatus>,
        min_price: Option<i64>,
        search: Option<&str>,
    ) -> Vec<&ListingRecord> {
        self.listings
            .iter()
            .filter(|l| {
                status.is_none_or(|s| l.status == s)
                    && min_price.is_none_or(|m| l.price >= m)
                    && search.is_none_or(|q| l.title.contains(q))
            })
            .take(limit)
            .collect()
    }
}

/// The request's caller.
pub struct Viewer(pub String);

#[derive(Clone)]
pub struct AuthorLoader;

impl BatchLoader for AuthorLoader {
    type Key = String;
    type Value = AuthorRecord;
    type Error = Infallible;

    fn load_batch(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<HashMap<String, AuthorRecord>, Infallible>> + Send {
        let found = ids
            .iter()
            .map(|id| {
                let author = AuthorRecord {
                    id: id.clone(),
                    name: format!("Author {id}"),
                };
                (id.clone(), author)
            })
            .collect();
        std::future::ready(Ok(found))
    }
}

#[derive(Clone)]
pub struct ProductLoader(pub Arc<Store>);

impl BatchLoader for ProductLoader {
    type Key = String;
    type Value = Record;
    type Error = Infallible;

    fn load_batch(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Record>, Infallible>> + Send {
        let found = ids
            .iter()
            .filter_map(|id| self.0.get(id).map(|p| (id.clone(), p.clone())))
            .collect();
        std::future::ready(Ok(found))
    }
}

fn label(name: &str, price: i64) -> String {
    format!("{name} (${price})")
}

fn summary(title: &str, category: &str) -> String {
    format!("[{category}] {title}")
}

fn badge(currency: &str, price: i64) -> String {
    format!("{currency} {price}")
}

#[derive(Clone)]
pub struct ProductTypedLoader(pub Arc<Store>);

impl BatchLoader for ProductTypedLoader {
    type Key = String;
    type Value = Product;
    type Error = Infallible;

    fn load_batch(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Product>, Infallible>> + Send {
        let found = ids
            .iter()
            .filter_map(|id| self.0.get(id).map(|p| (id.clone(), product(p))))
            .collect();
        std::future::ready(Ok(found))
    }
}

fn base(store: &Arc<Store>) -> ServerBuilder {
    Server::builder()
        .app_data_arc(Arc::clone(store))
        .loader(AuthorLoader)
        .loader(ProductLoader(Arc::clone(store)))
        .loader(ProductTypedLoader(Arc::clone(store)))
        .incremental_delivery(true)
}

// ---------------------------------------------------------------------------
// Dynamic registrations, by hand
// ---------------------------------------------------------------------------

fn record_value(r: &Record) -> Value {
    Value::object([
        ("id", Value::from(r.id.as_str())),
        ("name", Value::from(r.name.as_str())),
        ("price", Value::Int(r.price)),
        ("authorId", Value::from(r.author_id.as_str())),
    ])
}

fn listing_value(r: &ListingRecord) -> Value {
    Value::object([
        ("id", Value::from(r.id.as_str())),
        ("sku", Value::from(r.sku.as_str())),
        ("title", Value::from(r.title.as_str())),
        ("description", Value::from(r.description.as_str())),
        ("category", Value::from(r.category.as_str())),
        ("currency", Value::from(r.currency.as_str())),
        ("status", Value::Enum(r.status.as_str().to_owned())),
        ("price", Value::Int(r.price)),
        ("authorId", Value::from(r.author_id.as_str())),
    ])
}

fn author_value(a: AuthorRecord) -> Value {
    Value::object([("id", Value::from(a.id)), ("name", Value::from(a.name))])
}

/// The registrations written by hand against the dynamic API: values in,
/// values out, parents read field by field.
#[allow(clippy::too_many_lines)]
pub fn dynamic(store: &Arc<Store>) -> Server {
    base(store)
        .sdl(SDL)
        .query("product", |ctx| {
            let loader = ctx.loader::<ProductLoader>()?;
            let id = ctx.arg::<String>("id")?;
            Ok(async move { Ok(loader.load(id).await?.as_ref().map(record_value)) })
        })
        .query("products", |ctx| {
            let first = ctx.arg::<Option<i64>>("first")?.unwrap_or(10);
            let filter = ctx.arg_value("filter").and_then(Value::as_object);
            let min_price = filter
                .and_then(|f| f.get("minPrice"))
                .and_then(Value::as_i64);
            let contains = filter
                .and_then(|f| f.get("nameContains"))
                .and_then(Value::as_str);
            let store = ctx.data::<Store>()?;
            let first = usize::try_from(first).unwrap_or(0);
            Ok(Value::List(
                store
                    .list(first, min_price, contains)
                    .into_iter()
                    .map(record_value)
                    .collect(),
            ))
        })
        .query("listings", |ctx| {
            let filter = ctx.arg_value("filter").and_then(Value::as_object);
            let status = match filter.and_then(|f| f.get("status")) {
                Some(Value::Null) => None,
                Some(v) => Some(match v.as_str() {
                    Some("DRAFT") => ListingStatus::Draft,
                    Some("ACTIVE") => ListingStatus::Active,
                    Some("ARCHIVED") => ListingStatus::Archived,
                    _ => return Err(Error::new("unknown ListingStatus")),
                }),
                None => Some(ListingStatus::Active),
            };
            let min_price = match filter.and_then(|f| f.get("minPrice")) {
                Some(Value::Null) => None,
                Some(v) => v.as_i64(),
                None => Some(0),
            };
            let limit = match filter.and_then(|f| f.get("limit")) {
                Some(Value::Null) | None => 50,
                Some(v) => v.as_i64().unwrap_or(50),
            };
            let search = filter.and_then(|f| f.get("search")).and_then(Value::as_str);
            let store = ctx.data::<Store>()?;
            let limit = usize::try_from(limit).unwrap_or(0);
            Ok(Value::List(
                store
                    .list_listings(limit, status, min_price, search)
                    .into_iter()
                    .map(listing_value)
                    .collect(),
            ))
        })
        .query("viewer", |ctx| {
            Ok(ctx.data_opt::<Viewer>().map(|v| v.0.clone()))
        })
        .resolver("Product", "label", |ctx| {
            let name = ctx.parent_field::<String>("name")?;
            let price = ctx.parent_field::<i64>("price")?;
            Ok(label(&name, price))
        })
        .resolver("Product", "author", |ctx| {
            let loader = ctx.loader::<AuthorLoader>()?;
            let id = ctx.parent_field::<String>("authorId")?;
            Ok(async move {
                let author = loader.load(id.clone()).await?;
                author
                    .map(author_value)
                    .ok_or_else(|| Error::internal_message(format!("no author {id}")))
            })
        })
        .resolver("Listing", "summary", |ctx| {
            let title = ctx.parent_field::<String>("title")?;
            let category = ctx.parent_field::<String>("category")?;
            Ok(summary(&title, &category))
        })
        .resolver("Listing", "badge", |ctx| {
            let currency = ctx.parent_field::<String>("currency")?;
            let price = ctx.parent_field::<i64>("price")?;
            Ok(badge(&currency, price))
        })
        .resolver("Listing", "author", |ctx| {
            let loader = ctx.loader::<AuthorLoader>()?;
            let id = ctx.parent_field::<String>("authorId")?;
            Ok(async move {
                let author = loader.load(id.clone()).await?;
                author
                    .map(author_value)
                    .ok_or_else(|| Error::internal_message(format!("no author {id}")))
            })
        })
        .query("productStream", |ctx| {
            let first = ctx.arg::<Option<i64>>("first")?.unwrap_or(10);
            let store = ctx.data::<Store>()?;
            let first = usize::try_from(first).unwrap_or(0);
            let items: Vec<Value> = store
                .list(first, None, None)
                .into_iter()
                .map(record_value)
                .collect();
            Ok(iter(items))
        })
        .query("orders", |ctx| {
            let first = ctx.arg::<Option<i64>>("first")?.unwrap_or(10);
            let store = ctx.data::<Store>()?;
            let first = usize::try_from(first).unwrap_or(0);
            let items: Vec<Value> = store
                .list(first, None, None)
                .into_iter()
                .enumerate()
                .map(|(i, r)| {
                    Value::object([
                        ("id", Value::from(format!("o{i}"))),
                        ("product", record_value(r)),
                    ])
                })
                .collect();
            Ok(Value::List(items))
        })
        .query("lookup", |ctx| {
            let by = ctx.arg_value("by").and_then(Value::as_object);
            let store = ctx.data::<Store>()?;
            let found = if let Some(id) = by.and_then(|o| o.get("id")).and_then(Value::as_str) {
                store.get(id)
            } else if let Some(name) = by.and_then(|o| o.get("name")).and_then(Value::as_str) {
                store.get_by_name(name)
            } else {
                None
            };
            Ok(found.map(record_value))
        })
        .subscription("productUpdates", |ctx| {
            let first = ctx.arg::<Option<i64>>("first")?.unwrap_or(10);
            let store = ctx.data::<Store>()?;
            let first = usize::try_from(first).unwrap_or(0);
            let items: Vec<Value> = store
                .list(first, None, None)
                .into_iter()
                .map(record_value)
                .collect();
            Ok(iter(items))
        })
        .resolver("Product", "related", |ctx| {
            let first = ctx.arg::<Option<i64>>("first")?;
            let price = ctx.parent_field::<i64>("price")?;
            let store = ctx.data_arc::<Store>()?;
            Ok(async move {
                let first = usize::try_from(first.unwrap_or(3)).unwrap_or(0);
                let items: Vec<Value> = store
                    .list(first, Some(price), None)
                    .into_iter()
                    .map(record_value)
                    .collect();
                Ok(iter(items))
            })
        })
        .entity("Product", |ctx, representation| {
            let loader = ctx.loader::<ProductLoader>()?;
            let id = representation
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    Error::new("representation of Product does not contain its key fields")
                })?;
            Ok(async move { Ok(loader.load(id).await?.as_ref().map(record_value)) })
        })
        .build()
        .expect("dynamic server")
}

// ---------------------------------------------------------------------------
// Careful hand-written typed registrations (`TypedObject` + `TryAsyncFn` + `entity_loader`)
// ---------------------------------------------------------------------------

/// Hand-written registrations using `artemis-server`'s fastest runtime paths:
/// `TypedObject` outputs, detached `TryAsyncFn` async resolvers, zero-copy
/// `ctx.parent::<T>()`, `ctx.arg_ref`, and `ServerBuilder::entity_loader`.
#[allow(clippy::too_many_lines)]
pub fn hand_typed(store: &Arc<Store>) -> Server {
    base(store)
        .sdl(SDL)
        .query("product", |ctx| {
            let loader = ctx.loader::<ProductLoader>()?;
            let id = ctx.arg::<String>("id")?;
            Ok(async move { Ok(loader.load(id).await?.as_ref().map(product)) })
        })
        .query("products", |ctx| {
            let first = ctx.arg::<Option<i32>>("first")?.unwrap_or(10);
            let filter = ctx.arg::<Option<ProductFilter>>("filter")?;
            let (min_price, contains) =
                filter.map_or((None, None), |f| (f.min_price, f.name_contains));
            let store = ctx.data::<Store>()?;
            let first = usize::try_from(first).unwrap_or(0);
            Ok(store
                .list(first, min_price.map(i64::from), contains.as_deref())
                .into_iter()
                .map(product)
                .collect::<Vec<_>>())
        })
        .query("listings", |ctx| {
            let filter = ctx.arg::<Option<ListingFilter>>("filter")?;
            let (status, min_price, limit, search) = filter
                .map_or((Some(ListingStatus::Active), Some(0), 50, None), |f| {
                    (f.status, f.min_price, f.limit.unwrap_or(50), f.search)
                });
            let store = ctx.data::<Store>()?;
            let limit = usize::try_from(limit).unwrap_or(0);
            Ok(store
                .list_listings(limit, status, min_price.map(i64::from), search.as_deref())
                .into_iter()
                .map(listing)
                .collect::<Vec<_>>())
        })
        .query("viewer", |ctx| {
            Ok(ctx.data_opt::<Viewer>().map(|v| v.0.clone()))
        })
        .query("productStream", |ctx| {
            let first =
                usize::try_from(ctx.arg::<Option<i32>>("first")?.unwrap_or(10)).unwrap_or(0);
            let store = ctx.data::<Store>()?;
            let items: Vec<Product> = store
                .list(first, None, None)
                .into_iter()
                .map(product)
                .collect();
            Ok(iter(items))
        })
        .query("orders", |ctx| {
            let first =
                usize::try_from(ctx.arg::<Option<i32>>("first")?.unwrap_or(10)).unwrap_or(0);
            let store = ctx.data::<Store>()?;
            Ok(store
                .list(first, None, None)
                .into_iter()
                .enumerate()
                .map(|(i, r)| Order {
                    id: format!("o{i}"),
                    product: product(r),
                })
                .collect::<Vec<_>>())
        })
        .query("lookup", |ctx| {
            let by = ctx.arg::<ProductLookup>("by")?;
            let store = ctx.data::<Store>()?;
            let found = match &by {
                ProductLookup::Id(id) => store.get(id),
                ProductLookup::Name(name) => store.get_by_name(name),
            };
            Ok(found.map(product))
        })
        .subscription("productUpdates", |ctx| {
            let first =
                usize::try_from(ctx.arg::<Option<i32>>("first")?.unwrap_or(10)).unwrap_or(0);
            let store = ctx.data::<Store>()?;
            let items: Vec<Product> = store
                .list(first, None, None)
                .into_iter()
                .map(product)
                .collect();
            Ok(iter(items))
        })
        .resolver("Product", "label", |ctx| {
            let p = ctx.parent::<Product>()?;
            Ok(label(&p.name, i64::from(p.price)))
        })
        .resolver("Product", "author", |ctx| {
            let loader = ctx.loader::<AuthorLoader>()?;
            let id = ctx.parent::<Product>()?.author_id.clone();
            Ok(async move {
                let author = loader.load(id.clone()).await?;
                author
                    .map(|a| Author {
                        id: a.id,
                        name: a.name,
                    })
                    .ok_or_else(|| Error::internal_message(format!("no author {id}")))
            })
        })
        .resolver("Product", "related", |ctx| {
            let first = ctx.arg::<Option<i32>>("first")?;
            let price = i64::from(ctx.parent::<Product>()?.price);
            let store = ctx.data_arc::<Store>()?;
            Ok(async move {
                let first = usize::try_from(first.unwrap_or(3)).unwrap_or(0);
                let items: Vec<Product> = store
                    .list(first, Some(price), None)
                    .into_iter()
                    .map(product)
                    .collect();
                Ok(iter(items))
            })
        })
        .resolver("Listing", "summary", |ctx| {
            let l = ctx.parent::<Listing>()?;
            Ok(summary(&l.title, &l.category))
        })
        .resolver("Listing", "badge", |ctx| {
            let l = ctx.parent::<Listing>()?;
            Ok(badge(&l.currency, i64::from(l.price)))
        })
        .resolver("Listing", "author", |ctx| {
            let loader = ctx.loader::<AuthorLoader>()?;
            let id = ctx.parent::<Listing>()?.author_id.clone();
            Ok(async move {
                let author = loader.load(id.clone()).await?;
                author
                    .map(|a| Author {
                        id: a.id,
                        name: a.name,
                    })
                    .ok_or_else(|| Error::internal_message(format!("no author {id}")))
            })
        })
        .entity_loader::<ProductTypedLoader>("Product", "id")
        .build()
        .expect("hand_typed server")
}

// ---------------------------------------------------------------------------
// Generated traits
// ---------------------------------------------------------------------------

fn product(r: &Record) -> Product {
    Product {
        id: r.id.clone(),
        name: r.name.clone(),
        price: i32::try_from(r.price).unwrap_or(i32::MAX),
        author_id: r.author_id.clone(),
    }
}

fn listing(r: &ListingRecord) -> Listing {
    Listing {
        id: r.id.clone(),
        sku: r.sku.clone(),
        title: r.title.clone(),
        description: r.description.clone(),
        category: r.category.clone(),
        currency: r.currency.clone(),
        status: r.status,
        price: i32::try_from(r.price).unwrap_or(i32::MAX),
        author_id: r.author_id.clone(),
    }
}

/// The same resolvers, implementing the generated traits.
pub struct Generated;

impl generated::QueryResolvers for Generated {
    async fn product(
        &self,
        ctx: &Ctx<'_>,
        args: QueryProductArgs,
    ) -> Result<Option<Product>, Error> {
        let loader = ctx.loader::<ProductLoader>()?;
        Ok(loader.load(args.id).await?.as_ref().map(product))
    }

    fn products(&self, ctx: &Ctx<'_>, args: QueryProductsArgs) -> Result<Vec<Product>, Error> {
        let first = usize::try_from(args.first.unwrap_or(10)).unwrap_or(0);
        let (min_price, contains) = args
            .filter
            .map_or((None, None), |f| (f.min_price, f.name_contains));
        let store = ctx.data::<Store>()?;
        Ok(store
            .list(first, min_price.map(i64::from), contains.as_deref())
            .into_iter()
            .map(product)
            .collect())
    }

    fn listings(&self, ctx: &Ctx<'_>, args: QueryListingsArgs) -> Result<Vec<Listing>, Error> {
        let (status, min_price, limit, search) = args
            .filter
            .map_or((Some(ListingStatus::Active), Some(0), 50, None), |f| {
                (f.status, f.min_price, f.limit.unwrap_or(50), f.search)
            });
        let store = ctx.data::<Store>()?;
        let limit = usize::try_from(limit).unwrap_or(0);
        Ok(store
            .list_listings(limit, status, min_price.map(i64::from), search.as_deref())
            .into_iter()
            .map(listing)
            .collect())
    }

    fn viewer(&self, ctx: &Ctx<'_>) -> Result<Option<String>, Error> {
        Ok(ctx.data_opt::<Viewer>().map(|v| v.0.clone()))
    }

    fn product_stream(
        &self,
        ctx: &Ctx<'_>,
        args: QueryProductStreamArgs,
    ) -> Result<impl Stream<Item: StreamItem<Product>> + Send + use<>, Error> {
        let first = usize::try_from(args.first.unwrap_or(10)).unwrap_or(0);
        let store = ctx.data::<Store>()?;
        let items: Vec<Product> = store
            .list(first, None, None)
            .into_iter()
            .map(product)
            .collect();
        Ok(iter(items))
    }

    fn orders(&self, ctx: &Ctx<'_>, args: QueryOrdersArgs) -> Result<Vec<Order>, Error> {
        let first = usize::try_from(args.first.unwrap_or(10)).unwrap_or(0);
        let store = ctx.data::<Store>()?;
        Ok(store
            .list(first, None, None)
            .into_iter()
            .enumerate()
            .map(|(i, r)| Order {
                id: format!("o{i}"),
                product: product(r),
            })
            .collect())
    }

    fn lookup(&self, ctx: &Ctx<'_>, args: QueryLookupArgs) -> Result<Option<Product>, Error> {
        let store = ctx.data::<Store>()?;
        let found = match &args.by {
            ProductLookup::Id(id) => store.get(id),
            ProductLookup::Name(name) => store.get_by_name(name),
        };
        Ok(found.map(product))
    }
}

impl generated::SubscriptionResolvers for Generated {
    fn product_updates(
        &self,
        ctx: &Ctx<'_>,
        args: SubscriptionProductUpdatesArgs,
    ) -> Result<impl Stream<Item: StreamItem<Product>> + Send + use<>, Error> {
        let first = usize::try_from(args.first.unwrap_or(10)).unwrap_or(0);
        let store = ctx.data::<Store>()?;
        let items: Vec<Product> = store
            .list(first, None, None)
            .into_iter()
            .map(product)
            .collect();
        Ok(iter(items))
    }
}

impl generated::ProductResolvers for Generated {
    fn label(&self, _: &Ctx<'_>, parent: &Product) -> Result<String, Error> {
        Ok(label(&parent.name, i64::from(parent.price)))
    }

    async fn author(&self, ctx: &Ctx<'_>, parent: &Product) -> Result<Author, Error> {
        let id = &parent.author_id;
        let author = ctx.loader::<AuthorLoader>()?.load(id.clone()).await?;
        author
            .map(|a| Author {
                id: a.id,
                name: a.name,
            })
            .ok_or_else(|| Error::internal_message(format!("no author {id}")))
    }

    async fn related(
        &self,
        ctx: &Ctx<'_>,
        parent: &Product,
        args: ProductRelatedArgs,
    ) -> Result<impl Stream<Item: StreamItem<Product>> + Send + use<>, Error> {
        let first = usize::try_from(args.first.unwrap_or(3)).unwrap_or(0);
        let store = ctx.data::<Store>()?;
        let items: Vec<Product> = store
            .list(first, Some(i64::from(parent.price)), None)
            .into_iter()
            .map(product)
            .collect();
        Ok(iter(items))
    }
}

impl generated::ListingResolvers for Generated {
    fn summary(&self, _: &Ctx<'_>, parent: &Listing) -> Result<String, Error> {
        Ok(summary(&parent.title, &parent.category))
    }

    fn badge(&self, _: &Ctx<'_>, parent: &Listing) -> Result<String, Error> {
        Ok(badge(&parent.currency, i64::from(parent.price)))
    }

    async fn author(&self, ctx: &Ctx<'_>, parent: &Listing) -> Result<Author, Error> {
        let id = &parent.author_id;
        let author = ctx.loader::<AuthorLoader>()?.load(id.clone()).await?;
        author
            .map(|a| Author {
                id: a.id,
                name: a.name,
            })
            .ok_or_else(|| Error::internal_message(format!("no author {id}")))
    }
}

impl generated::ProductEntity for Generated {
    async fn resolve_reference(
        &self,
        ctx: &EntityCtx<'_>,
        key: ProductKey,
    ) -> Result<Option<Product>, Error> {
        let loader = ctx.loader::<ProductLoader>()?;
        Ok(loader.load(key.id).await?.as_ref().map(product))
    }
}

/// The registrations generated from the SDL.
pub fn generated(store: &Arc<Store>) -> Server {
    base(store)
        .register(generated::register(Generated))
        .build()
        .expect("generated server")
}

/// How a workload is executed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Query,
    Incremental,
    Subscribe,
}

/// A benchmarked request.
pub struct Workload {
    pub name: &'static str,
    pub query: String,
    pub viewer: bool,
    pub mode: Mode,
}

/// A workload's result: one response, or every incremental payload.
pub enum Outcome {
    One(Response),
    Payloads(Vec<Response>),
}

impl Outcome {
    pub fn errors(&self) -> usize {
        match self {
            Self::One(r) => r.errors.len(),
            Self::Payloads(p) => p.iter().map(|r| r.errors.len()).sum(),
        }
    }

    pub fn to_json_string(&self) -> String {
        match self {
            Self::One(r) => r.to_json_string(),
            Self::Payloads(p) => p
                .iter()
                .map(Response::to_json_string)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

impl Workload {
    pub fn all() -> Vec<Self> {
        let reps: Vec<String> = (0..50)
            .map(|i| format!("{{ __typename: \"Product\", id: \"p{i}\" }}"))
            .collect();
        vec![
            Self {
                name: "root arguments + data",
                query: "{ products(first: 20, filter: { minPrice: 10 }) { id name price } viewer }"
                    .into(),
                viewer: true,
                mode: Mode::Query,
            },
            Self {
                name: "all-leaf objects (100)",
                query: "{ products(first: 100) { id name price } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "nested objects (50)",
                query: "{ orders(first: 50) { id product { id name price } } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "@oneOf input lookup",
                query: r#"{ a: lookup(by: { id: "p10" }) { id name } b: lookup(by: { name: "Product 20" }) { id name } }"#.into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "parent fields (sync)",
                query: "{ products(first: 100) { label } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "dataloader fields (async)",
                query: "{ products(first: 100) { author { name } } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "async root + loader",
                query: r#"{ a: product(id: "p1") { name } b: product(id: "p2") { name } c: product(id: "p404") { name } }"#.into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "_entities (50, loader)",
                query: format!(
                    "{{ _entities(representations: [{}]) {{ ... on Product {{ id label }} }} }}",
                    reps.join(", ")
                ),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "parent-heavy list (sync)",
                query: "{ listings(filter: {}) { summary badge } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "parent-heavy list (async)",
                query: "{ listings(filter: {}) { author { name } } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "input defaults + enum",
                query: "{ listings(filter: {}) { id status } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "async list (collected)",
                query: "{ productStream(first: 100) { id name } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "async list (@stream)",
                query: "{ productStream(first: 100) @stream(initialCount: 10) { id name } }"
                    .into(),
                viewer: false,
                mode: Mode::Incremental,
            },
            Self {
                name: "async list per parent (async)",
                query: "{ products(first: 20) { related(first: 5) { id } } }".into(),
                viewer: false,
                mode: Mode::Query,
            },
            Self {
                name: "subscription (20 events)",
                query: "subscription { productUpdates(first: 20) { id name } }".into(),
                viewer: false,
                mode: Mode::Subscribe,
            },
        ]
    }

    /// Run this workload on `server`.
    pub async fn run(&self, server: &Server) -> Outcome {
        match self.mode {
            Mode::Query => Outcome::One(server.execute(self.request()).await),
            Mode::Incremental => match server.execute_incremental(self.request()).await {
                Err(response) => Outcome::One(response),
                Ok(mut stream) => {
                    let mut payloads = Vec::new();
                    while let Some(payload) = stream.next().await {
                        payloads.push(payload);
                    }
                    Outcome::Payloads(payloads)
                }
            },
            Mode::Subscribe => match server.subscribe(self.request()).await {
                Err(response) => Outcome::One(response),
                Ok(mut stream) => {
                    let mut payloads = Vec::new();
                    while let Some(payload) = stream.next().await {
                        payloads.push(payload);
                    }
                    Outcome::Payloads(payloads)
                }
            },
        }
    }

    pub fn request(&self) -> Request {
        let request = Request::new(self.query.clone());
        if self.viewer {
            request.data(Viewer("ada".into()))
        } else {
            request
        }
    }

    /// Both servers answer this workload identically and without errors.
    pub fn assert_equivalent(
        &self,
        rt: &tokio::runtime::Runtime,
        dynamic: &Server,
        generated: &Server,
    ) {
        let x = rt.block_on(self.run(dynamic));
        let y = rt.block_on(self.run(generated));
        assert_eq!(x.errors(), 0, "{}: {}", self.name, x.to_json_string());
        if self.mode != Mode::Query {
            assert!(
                matches!(x, Outcome::Payloads(ref p) if p.len() > 2),
                "{}",
                self.name
            );
        }
        assert_eq!(x.to_json_string(), y.to_json_string(), "{}", self.name);
    }
}
