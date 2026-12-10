//! The in-memory inventory store, its dataloaders and its domain error.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::fmt;
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use artemis_dataloader::BatchLoader;
use artemis_schema_first::SimpleObject;
use artemis_server::stream::Stream;
use artemis_server::{FieldError, Id, ToFieldError, Value, codes};
use tokio::sync::broadcast;

use crate::datetime::DateTime;

/// How many stock changes a subscriber may fall behind before it misses
/// some (see [`StockChanges`]).
pub const CHANGES_CAPACITY: usize = 64;

/// A product stocked by this subgraph; other subgraphs extend it by SKU.
#[derive(SimpleObject, Debug, Clone, PartialEq, Eq)]
#[graphql(key = "sku", resolvers = "warehouse")]
pub struct Product {
    /// Stock keeping unit (the entity key).
    pub sku: Id,
    /// Display name.
    pub name: String,
    /// Units in stock.
    pub stock: i64,
    /// Last change, in seconds since the Unix epoch (`DateTime` scalar).
    pub updated_at: DateTime,
    /// Code of the warehouse holding the stock (resolved to a [`Warehouse`]
    /// by `Product.warehouse`; never serialized directly).
    #[graphql(skip)]
    pub warehouse: String,
}

/// A warehouse holding inventory.
#[derive(SimpleObject, Debug, Clone, PartialEq, Eq)]
pub struct Warehouse {
    /// Short warehouse code.
    pub code: Id,
    /// City where the warehouse is located.
    pub city: String,
}

/// A domain error, mapped to GraphQL errors with `extensions.code` by
/// [`ToFieldError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InventoryError {
    /// No product has this SKU.
    UnknownSku(String),
    /// A restock quantity must be positive.
    InvalidQuantity(i64),
}

impl fmt::Display for InventoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSku(sku) => write!(f, "no product with SKU \"{sku}\""),
            Self::InvalidQuantity(q) => write!(f, "quantity must be positive, got {q}"),
        }
    }
}

impl std::error::Error for InventoryError {}

impl ToFieldError for InventoryError {
    fn to_field_error(&self) -> FieldError {
        let code = match self {
            Self::UnknownSku(_) => codes::NOT_FOUND,
            Self::InvalidQuantity(_) => codes::BAD_USER_INPUT,
        };
        FieldError::new(self.to_string()).with_extension("code", Value::from(code))
    }
}

/// The store: products by SKU and warehouses by code, the broadcast of
/// stock changes, plus counters of batch loads (to observe dataloader
/// batching).
#[derive(Debug)]
pub struct Inventory {
    products: RwLock<BTreeMap<String, Product>>,
    warehouses: HashMap<String, String>,
    changes: broadcast::Sender<Product>,
    product_batches: AtomicUsize,
    warehouse_batches: AtomicUsize,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            products: RwLock::default(),
            warehouses: HashMap::new(),
            changes: broadcast::Sender::new(CHANGES_CAPACITY),
            product_batches: AtomicUsize::new(0),
            warehouse_batches: AtomicUsize::new(0),
        }
    }
}

fn now() -> DateTime {
    DateTime(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)),
    )
}

impl Inventory {
    /// A store with a few products in two warehouses.
    pub fn seeded() -> Arc<Self> {
        let products = [
            ("apollo-1", "Lunar Module", 3, "HOU"),
            ("artemis-1", "Orion Capsule", 1, "KSC"),
            ("artemis-2", "Space Launch System", 0, "KSC"),
            ("gemini-7", "Gemini Capsule", 2, "HOU"),
        ];
        let mut store = BTreeMap::new();
        for (i, (sku, name, stock, warehouse)) in products.into_iter().enumerate() {
            store.insert(
                sku.to_owned(),
                Product {
                    sku: Id::from(sku),
                    name: name.to_owned(),
                    stock,
                    // 2024-01-01T00:00:00Z plus i days.
                    updated_at: DateTime(1_704_067_200 + 86_400 * i64::try_from(i).unwrap_or(0)),
                    warehouse: warehouse.to_owned(),
                },
            );
        }
        Arc::new(Self {
            products: RwLock::new(store),
            warehouses: [("HOU", "Houston"), ("KSC", "Cape Canaveral")]
                .into_iter()
                .map(|(c, n)| (c.to_owned(), n.to_owned()))
                .collect(),
            ..Self::default()
        })
    }

    /// Products in SKU order updated at or after `since`, at most `first`.
    pub fn list(&self, first: usize, since: Option<DateTime>) -> Vec<Product> {
        let products = self.products.read().expect("lock");
        products
            .values()
            .filter(|p| since.is_none_or(|s| p.updated_at >= s))
            .take(first)
            .cloned()
            .collect()
    }

    /// Add `quantity` units of `sku`.
    pub fn restock(&self, sku: &str, quantity: i64) -> Result<Product, InventoryError> {
        if quantity <= 0 {
            return Err(InventoryError::InvalidQuantity(quantity));
        }
        let mut products = self.products.write().expect("lock");
        let product = products
            .get_mut(sku)
            .ok_or_else(|| InventoryError::UnknownSku(sku.to_owned()))?;
        product.stock += quantity;
        product.updated_at = now();
        let changed = product.clone();
        // No subscriber is not an error.
        let _ = self.changes.send(changed.clone());
        Ok(changed)
    }

    /// The stock changes from now on (of `sku` only, when given), each
    /// mapped by `map`: the source of `Subscription.stockChanged`.
    pub fn stock_changes<T, F>(&self, sku: Option<String>, map: F) -> StockChanges<F>
    where
        F: Fn(&Product) -> T + Send + 'static,
    {
        StockChanges {
            next: Box::pin(receive(self.changes.subscribe())),
            sku,
            map,
        }
    }

    /// Number of open stock change streams.
    pub fn subscribers(&self) -> usize {
        self.changes.receiver_count()
    }

    /// Number of product batch loads so far.
    pub fn product_batches(&self) -> usize {
        self.product_batches.load(Ordering::SeqCst)
    }

    /// Number of warehouse batch loads so far.
    pub fn warehouse_batches(&self) -> usize {
        self.warehouse_batches.load(Ordering::SeqCst)
    }
}

type Received = (
    Result<Product, broadcast::error::RecvError>,
    broadcast::Receiver<Product>,
);

async fn receive(mut receiver: broadcast::Receiver<Product>) -> Received {
    (receiver.recv().await, receiver)
}

/// The stock changes one subscription sees ([`Inventory::stock_changes`]),
/// a `Stream` over the store's broadcast. It holds no lock and buffers
/// nothing itself: the broadcast keeps the last [`CHANGES_CAPACITY`]
/// changes, and a subscriber that falls further behind skips the ones it
/// missed (it is not ended). Dropping it unsubscribes.
pub struct StockChanges<F> {
    next: Pin<Box<dyn Future<Output = Received> + Send>>,
    sku: Option<String>,
    map: F,
}

impl<T, F: Fn(&Product) -> T + Unpin> Stream for StockChanges<F> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        loop {
            let Poll::Ready((result, rx)) = self.next.as_mut().poll(cx) else {
                return Poll::Pending;
            };
            self.next = Box::pin(receive(rx));
            match result {
                Ok(product) if self.sku.as_ref().is_none_or(|sku| product.sku == *sku) => {
                    return Poll::Ready(Some((self.map)(&product)));
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Poll::Ready(None),
            }
        }
    }
}

/// Batch-loads products by SKU (used by `Query.product` and `_entities`).
#[derive(Clone)]
pub struct ProductLoader(pub Arc<Inventory>);

impl BatchLoader for ProductLoader {
    type Key = String;
    type Value = Product;
    type Error = Infallible;

    fn load_batch(
        &self,
        skus: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Product>, Infallible>> + Send {
        self.0.product_batches.fetch_add(1, Ordering::SeqCst);
        let products = self.0.products.read().expect("lock");
        let found = skus
            .iter()
            .filter_map(|sku| products.get(sku).map(|p| (sku.clone(), p.clone())))
            .collect();
        ready(Ok(found))
    }
}

/// Batch-loads warehouses by code (used by `Product.warehouse`).
#[derive(Clone)]
pub struct WarehouseLoader(pub Arc<Inventory>);

impl BatchLoader for WarehouseLoader {
    type Key = String;
    type Value = Warehouse;
    type Error = Infallible;

    fn load_batch(
        &self,
        codes: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Warehouse>, Infallible>> + Send {
        self.0.warehouse_batches.fetch_add(1, Ordering::SeqCst);
        let found = codes
            .iter()
            .filter_map(|code| {
                self.0.warehouses.get(code).map(|city| {
                    (
                        code.clone(),
                        Warehouse {
                            code: Id::from(code),
                            city: city.clone(),
                        },
                    )
                })
            })
            .collect();
        ready(Ok(found))
    }
}
