//! The in-memory inventory store, its dataloaders and its domain error.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::fmt;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use artemis_dataloader::BatchLoader;
use artemis_server::{FieldError, ToFieldError, Value, codes};

/// A product record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Product {
    /// Stock keeping unit (the entity key).
    pub sku: String,
    /// Display name.
    pub name: String,
    /// Units in stock.
    pub stock: i64,
    /// Last change, in seconds since the Unix epoch.
    pub updated_at: i64,
    /// Code of the warehouse holding the stock.
    pub warehouse: String,
}

impl Product {
    /// The GraphQL value resolvers return (`updatedAt` is serialized by the
    /// `DateTime` scalar; `warehouse` is resolved from `warehouseCode`).
    pub fn to_value(&self) -> Value {
        Value::object([
            ("__typename", Value::from("Product")),
            ("sku", Value::from(self.sku.as_str())),
            ("name", Value::from(self.name.as_str())),
            ("stock", Value::Int(self.stock)),
            ("updatedAt", Value::Int(self.updated_at)),
            ("warehouseCode", Value::from(self.warehouse.as_str())),
        ])
    }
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

/// The store: products by SKU and warehouses by code, plus counters of
/// batch loads (to observe dataloader batching).
#[derive(Debug, Default)]
pub struct Inventory {
    products: RwLock<BTreeMap<String, Product>>,
    warehouses: HashMap<String, String>,
    product_batches: AtomicUsize,
    warehouse_batches: AtomicUsize,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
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
                    sku: sku.to_owned(),
                    name: name.to_owned(),
                    stock,
                    // 2024-01-01T00:00:00Z plus i days.
                    updated_at: 1_704_067_200 + 86_400 * i64::try_from(i).unwrap_or(0),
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
    pub fn list(&self, first: usize, since: Option<i64>) -> Vec<Product> {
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
        Ok(product.clone())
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

/// Batch-loads products by SKU (used by `Query.product` and `_entities`).
#[derive(Clone)]
pub struct ProductLoader(pub Arc<Inventory>);

impl BatchLoader<String> for ProductLoader {
    type Value = Value;
    type Error = Infallible;

    fn load(
        &self,
        skus: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Value>, Infallible>> + Send {
        self.0.product_batches.fetch_add(1, Ordering::SeqCst);
        let products = self.0.products.read().expect("lock");
        let found = skus
            .iter()
            .filter_map(|sku| products.get(sku).map(|p| (sku.clone(), p.to_value())))
            .collect();
        ready(Ok(found))
    }
}

/// Batch-loads warehouses by code (used by `Product.warehouse`).
#[derive(Clone)]
pub struct WarehouseLoader(pub Arc<Inventory>);

impl BatchLoader<String> for WarehouseLoader {
    type Value = Value;
    type Error = Infallible;

    fn load(
        &self,
        codes: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Value>, Infallible>> + Send {
        self.0.warehouse_batches.fetch_add(1, Ordering::SeqCst);
        let found = codes
            .iter()
            .filter_map(|code| {
                self.0.warehouses.get(code).map(|city| {
                    let value = Value::object([
                        ("code", Value::from(code.as_str())),
                        ("city", Value::from(city.as_str())),
                    ]);
                    (code.clone(), value)
                })
            })
            .collect();
        ready(Ok(found))
    }
}
