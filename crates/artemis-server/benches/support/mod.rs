//! Shared workloads for the `artemis-server` benches.
//!
//! Every workload is built twice over the same SDL and the same resolver
//! logic: once with the server's runtime API and once directly on
//! `artemis-core` (or `artemis-federation`), wired by hand the way an
//! application without the framework would. The difference between the two
//! is the framework's "abstraction tax".

#![allow(dead_code, unreachable_pub, clippy::missing_panics_doc)]

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use artemis_bench::corpora::federation::{EntityMix, PRODUCTS_SDL, representations};
use artemis_bench::corpora::graphql;
use artemis_core::{
    BatchDispatcher, BoxFuture, ExecutionRequest, ExecutionResponse, FieldError, OrderedMap,
    ScalarCoercer, Schema, SchemaBuilder, TypeDef, Value, execute,
};
use artemis_dataloader::{BatchLoader, DataLoader, LoaderRegistry};
use artemis_federation::{RepresentationEntityResolver, SubgraphBuilder};
use artemis_server::{Error, Request, Response, Server, ServerBuilder, ToFieldError};

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

/// A plain (non-federated) schema of moderate size.
pub const SHOP_SDL: &str = r"
scalar Money

type Query {
  products(first: Int = 10): [Product!]!
  product(id: ID!): Product
  categories: [Category!]!
  viewer: User
}

type Mutation {
  addToCart(productId: ID!, quantity: Int!): Cart!
  checkout: Order!
}

type Product { id: ID! name: String! price: Money! category: Category! reviews(first: Int): [Review!]! }
type Category { id: ID! name: String! products(first: Int): [Product!]! }
type Review { id: ID! rating: Int! body: String author: User! }
type User { id: ID! name: String! cart: Cart orders(first: Int): [Order!]! }
type Cart { id: ID! items: [CartItem!]! total: Money! }
type CartItem { product: Product! quantity: Int! }
type Order { id: ID! total: Money! items: [CartItem!]! }
";

/// Coordinates `(type, field)` needing a resolver under the default
/// requirements (root fields and fields with arguments, minus `@external`).
pub fn required_fields(schema: &Schema) -> Vec<(String, String)> {
    let roots: Vec<&str> = [
        Some(schema.query_type_name()),
        schema.mutation_type_name(),
        schema.subscription_type_name(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut out = Vec::new();
    for (name, def) in schema.types() {
        let TypeDef::Object(obj) = def else { continue };
        if name.starts_with("__") || name.starts_with('_') {
            continue;
        }
        for f in obj.fields.values() {
            if f.name.starts_with('_') || f.directives.iter().any(|d| d.name == "external") {
                continue;
            }
            if roots.contains(&name.as_str()) || !f.arguments.is_empty() {
                out.push((name.clone(), f.name.clone()));
            }
        }
    }
    out
}

/// A startup workload: SDL plus the resolvers it needs.
pub struct Startup {
    pub name: &'static str,
    pub sdl: String,
    pub fields: Vec<(String, String)>,
    pub entities: Vec<String>,
    pub federated: bool,
}

impl Startup {
    pub fn all() -> Vec<Self> {
        let medium = graphql::medium_sdl();
        let medium_sg = SubgraphBuilder::new().add_sdl(&medium).build().unwrap();
        let products_sg = SubgraphBuilder::new()
            .add_sdl(PRODUCTS_SDL)
            .build()
            .unwrap();
        let shop = SchemaBuilder::new().add_sdl(SHOP_SDL).build().unwrap();
        vec![
            Self {
                name: "shop (plain)",
                fields: required_fields(&shop),
                entities: Vec::new(),
                sdl: SHOP_SDL.to_owned(),
                federated: false,
            },
            Self {
                name: "products (federated)",
                fields: required_fields(products_sg.schema()),
                entities: products_sg.metadata().entities.keys().cloned().collect(),
                sdl: PRODUCTS_SDL.to_owned(),
                federated: true,
            },
            Self {
                name: "medium_sdl (federated)",
                fields: required_fields(medium_sg.schema()),
                entities: medium_sg.metadata().entities.keys().cloned().collect(),
                sdl: medium,
                federated: true,
            },
        ]
    }

    /// Build with the server runtime API (load, register, verify).
    pub fn server(&self) -> Server {
        let mut b = Server::builder().sdl(self.sdl.as_str());
        for (t, f) in &self.fields {
            b = b.resolver(t.as_str(), f.as_str(), |_| Ok(Value::Null));
        }
        for e in &self.entities {
            b = b.entity_from_representation(e.as_str());
        }
        b.build().expect("server builds")
    }

    /// Build the same thing directly on core / federation (no verification).
    pub fn core(&self) -> Schema {
        if self.federated {
            let mut b = SubgraphBuilder::new().add_sdl(&self.sdl);
            for (t, f) in &self.fields {
                b = b.sync_resolver(t.as_str(), f.as_str(), |_| Ok(Value::Null));
            }
            for e in &self.entities {
                b = b.entity_resolver(e.as_str(), RepresentationEntityResolver);
            }
            b.build().expect("subgraph builds").into_schema()
        } else {
            let mut b = SchemaBuilder::new().add_sdl(&self.sdl);
            for (t, f) in &self.fields {
                b = b.sync_resolver(t.as_str(), f.as_str(), |_| Ok(Value::Null));
            }
            b.build().expect("schema builds")
        }
    }
}

// ---------------------------------------------------------------------------
// Per-request workloads
// ---------------------------------------------------------------------------

/// One request workload, runnable on the server and on raw core.
pub struct Workload {
    pub name: &'static str,
    /// Resolved fields per request (for per-field normalisation).
    pub fields: u64,
    pub server: Server,
    pub server_request: Box<dyn Fn() -> Request + Send + Sync>,
    pub core: Arc<Schema>,
    pub core_request: Box<dyn Fn() -> ExecutionRequest + Send + Sync>,
}

impl Workload {
    pub async fn run_server(&self) -> Response {
        self.server.execute((self.server_request)()).await
    }

    pub async fn run_core(&self) -> ExecutionResponse {
        execute(&self.core, (self.core_request)()).await
    }

    /// Check both paths produce the same response.
    pub fn assert_equivalent(&self, rt: &tokio::runtime::Runtime) {
        let s = rt.block_on(self.run_server());
        let c = rt.block_on(self.run_core());
        assert_eq!(
            s.to_json_string(),
            c.to_json_string(),
            "{}: server and core responses differ",
            self.name
        );
    }

    pub fn all() -> Vec<Self> {
        vec![
            context_di(),
            dispatch(),
            dataloader(),
            scalars(),
            errors(),
            entities(),
        ]
    }
}

fn items(n: i64) -> Value {
    Value::List(
        (0..n)
            .map(|i| {
                Value::object([
                    ("id", Value::Int(i)),
                    ("name", Value::from(format!("item {i}"))),
                ])
            })
            .collect(),
    )
}

// -- context & DI -----------------------------------------------------------

struct Catalog {
    currency: &'static str,
}

struct Viewer {
    name: &'static str,
}

const CONTEXT_SDL: &str = r"
type Query { items(n: Int!): [Item!]! }
type Item { id: Int! name: String! label(prefix: String!): String! price: String! viewer: String }
";
const CONTEXT_QUERY: &str = r#"{ items(n: 50) { id name label(prefix: "no.") price viewer } }"#;

/// Typed arguments, application data and request data on every item.
fn context_di() -> Workload {
    let server = Server::builder()
        .sdl(CONTEXT_SDL)
        .app_data(Catalog { currency: "EUR" })
        .query("items", |ctx| Ok(items(ctx.arg::<i64>("n")?)))
        .resolver("Item", "label", |ctx| {
            let prefix: String = ctx.arg("prefix")?;
            let id: i64 = ctx.parent_as("id")?;
            Ok(format!("{prefix}{id}"))
        })
        .resolver("Item", "price", |ctx| {
            let catalog = ctx.try_data::<Catalog>()?;
            let id: i64 = ctx.parent_as("id")?;
            Ok(format!("{id} {}", catalog.currency))
        })
        .resolver("Item", "viewer", |ctx| {
            Ok(ctx.data::<Viewer>().map(|v| v.name))
        })
        .build()
        .unwrap();

    let catalog = Arc::new(Catalog { currency: "EUR" });
    let core = SchemaBuilder::new()
        .add_sdl(CONTEXT_SDL)
        .sync_resolver("Query", "items", |ctx| {
            let n = ctx
                .arg("n")
                .and_then(Value::as_i64)
                .ok_or_else(|| FieldError::new("n"))?;
            Ok(items(n))
        })
        .sync_resolver("Item", "label", |ctx| {
            let prefix = ctx
                .arg("prefix")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or_default();
            Ok(Value::String(format!("{prefix}{id}")))
        })
        .sync_resolver("Item", "price", |ctx| {
            let catalog = ctx
                .data::<Catalog>()
                .ok_or_else(|| FieldError::new("catalog"))?;
            let id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or_default();
            Ok(Value::String(format!("{id} {}", catalog.currency)))
        })
        .sync_resolver("Item", "viewer", |ctx| {
            Ok(ctx
                .data::<Viewer>()
                .map_or(Value::Null, |v| Value::from(v.name)))
        })
        .build()
        .unwrap();

    Workload {
        name: "context + DI (50 items)",
        fields: 1 + 50 * 5,
        server,
        server_request: Box::new(|| Request::new(CONTEXT_QUERY).data(Viewer { name: "ada" })),
        core: Arc::new(core),
        core_request: Box::new(move || {
            ExecutionRequest::new(CONTEXT_QUERY)
                .with_data_arc(Arc::clone(&catalog))
                .with_data(Viewer { name: "ada" })
        }),
    }
}

// -- dynamic resolver dispatch ----------------------------------------------

const DISPATCH_FIELDS: usize = 16;

fn dispatch_sdl() -> String {
    let fields: Vec<String> = (0..DISPATCH_FIELDS)
        .map(|i| format!("f{i}: Int!"))
        .collect();
    format!(
        "type Query {{ rows(n: Int!): [Row!]! }}\ntype Row {{ id: Int! {} }}",
        fields.join(" ")
    )
}

fn dispatch_query() -> String {
    let fields: Vec<String> = (0..DISPATCH_FIELDS).map(|i| format!("f{i}")).collect();
    format!("{{ rows(n: 100) {{ id {} }} }}", fields.join(" "))
}

/// Many resolver-backed fields: pure per-call dispatch overhead.
fn dispatch() -> Workload {
    let sdl = dispatch_sdl();
    let mut sb = Server::builder()
        .sdl(sdl.as_str())
        .query("rows", |ctx| Ok(items(ctx.arg::<i64>("n")?)));
    let mut cb = SchemaBuilder::new()
        .add_sdl(&sdl)
        .sync_resolver("Query", "rows", |ctx| {
            Ok(items(
                ctx.arg("n").and_then(Value::as_i64).unwrap_or_default(),
            ))
        });
    for i in 0..DISPATCH_FIELDS {
        let k = i64::try_from(i).unwrap();
        sb = sb.resolver("Row", format!("f{i}"), move |ctx| {
            Ok(ctx.parent_as::<i64>("id")? * k)
        });
        cb = cb.sync_resolver("Row", format!("f{i}"), move |ctx| {
            let id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or_default();
            Ok(Value::Int(id * k))
        });
    }
    let query = dispatch_query();
    let q2 = query.clone();
    Workload {
        name: "resolver dispatch (100 x 17)",
        fields: 1 + 100 * (1 + DISPATCH_FIELDS as u64),
        server: sb.build().unwrap(),
        server_request: Box::new(move || Request::new(query.as_str())),
        core: Arc::new(cb.build().unwrap()),
        core_request: Box::new(move || ExecutionRequest::new(q2.as_str())),
    }
}

// -- dataloader -------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct AuthorLoader;

impl BatchLoader<i64> for AuthorLoader {
    type Value = Value;
    type Error = std::convert::Infallible;
    fn load(
        &self,
        keys: &[i64],
    ) -> impl Future<Output = Result<HashMap<i64, Value>, Self::Error>> + Send {
        std::future::ready(Ok(keys
            .iter()
            .map(|&k| {
                (
                    k,
                    Value::object([
                        ("id", Value::Int(k)),
                        ("name", Value::from(format!("author {k}"))),
                    ]),
                )
            })
            .collect()))
    }
}

#[derive(Clone, Copy)]
pub struct OrgLoader;

impl BatchLoader<i64> for OrgLoader {
    type Value = Value;
    type Error = std::convert::Infallible;
    fn load(
        &self,
        keys: &[i64],
    ) -> impl Future<Output = Result<HashMap<i64, Value>, Self::Error>> + Send {
        std::future::ready(Ok(keys
            .iter()
            .map(|&k| {
                (
                    k,
                    Value::object([("name", Value::from(format!("org {k}")))]),
                )
            })
            .collect()))
    }
}

/// The adapter an application without the framework writes by hand.
struct RegistryDispatcher(Arc<LoaderRegistry>);

impl BatchDispatcher for RegistryDispatcher {
    fn has_pending(&self) -> bool {
        self.0.has_pending()
    }

    fn dispatch(&self) -> BoxFuture<'_, usize> {
        Box::pin(self.0.dispatch_all())
    }
}

const LOADER_SDL: &str = r"
type Query { posts(n: Int!): [Post!]! }
type Post { id: Int! author: Author! }
type Author { id: Int! name: String! org: Org! }
type Org { name: String! }
";
const LOADER_QUERY: &str = "{ posts(n: 100) { id author { name org { name } } } }";

fn post_items(n: i64) -> Value {
    Value::List(
        (0..n)
            .map(|i| Value::object([("id", Value::Int(i))]))
            .collect(),
    )
}

/// N+1 across two levels: 100 posts → 20 authors → 5 orgs, one batch per
/// level, with a per-request loader registry.
fn dataloader() -> Workload {
    let server = Server::builder()
        .sdl(LOADER_SDL)
        .batch_loader(AuthorLoader)
        .batch_loader(OrgLoader)
        .query("posts", |ctx| Ok(post_items(ctx.arg::<i64>("n")?)))
        .resolver_async("Post", "author", |ctx| {
            let loader = ctx.loader::<i64, AuthorLoader>();
            let id = ctx.parent_as::<i64>("id");
            async move { Ok(loader?.load(id? % 20).await?) }
        })
        .resolver_async("Author", "org", |ctx| {
            let loader = ctx.loader::<i64, OrgLoader>();
            let id = ctx.parent_as::<i64>("id");
            async move { Ok(loader?.load(id? % 5).await?) }
        })
        .build()
        .unwrap();

    let core = SchemaBuilder::new()
        .add_sdl(LOADER_SDL)
        .sync_resolver("Query", "posts", |ctx| {
            Ok(post_items(
                ctx.arg("n").and_then(Value::as_i64).unwrap_or_default(),
            ))
        })
        .async_resolver("Post", "author", |ctx| {
            let reg = ctx.data_arc::<LoaderRegistry>();
            let id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or_default();
            async move {
                let reg = reg.ok_or_else(|| FieldError::new("no registry"))?;
                let loader = reg
                    .get::<i64, AuthorLoader>()
                    .ok_or_else(|| FieldError::new("no loader"))?;
                Ok(loader
                    .load(id % 20)
                    .await
                    .map_err(|e| -> FieldError { match e {} })?
                    .unwrap_or(Value::Null))
            }
        })
        .async_resolver("Author", "org", |ctx| {
            let reg = ctx.data_arc::<LoaderRegistry>();
            let id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or_default();
            async move {
                let reg = reg.ok_or_else(|| FieldError::new("no registry"))?;
                let loader = reg
                    .get::<i64, OrgLoader>()
                    .ok_or_else(|| FieldError::new("no loader"))?;
                Ok(loader
                    .load(id % 5)
                    .await
                    .map_err(|e| -> FieldError { match e {} })?
                    .unwrap_or(Value::Null))
            }
        })
        .build()
        .unwrap();

    Workload {
        name: "dataloader N+1 (100 posts, 2 levels)",
        fields: 1 + 100 * 5,
        server,
        server_request: Box::new(|| Request::new(LOADER_QUERY)),
        core: Arc::new(core),
        core_request: Box::new(|| {
            let reg = Arc::new(
                LoaderRegistry::new()
                    .with(DataLoader::new(AuthorLoader))
                    .with(DataLoader::new(OrgLoader)),
            );
            ExecutionRequest::new(LOADER_QUERY)
                .with_data_arc(Arc::clone(&reg))
                .with_dispatcher(Arc::new(RegistryDispatcher(reg)))
        }),
    }
}

// -- custom scalars ---------------------------------------------------------

const SCALAR_SDL: &str =
    "scalar Money type Query { prices(n: Int!): [Money!]! total(amounts: [Money!]!): Money! }";
const SCALAR_QUERY: &str =
    r#"{ prices(n: 200) total(amounts: ["1.25", "2.50", "3.75", "10.00"]) }"#;

fn money_out(cents: i64) -> Value {
    Value::String(format!("{}.{:02}", cents / 100, cents % 100))
}

fn money_in(v: &Value) -> Option<i64> {
    let (units, cents) = v.as_str()?.split_once('.')?;
    Some(units.parse::<i64>().ok()? * 100 + cents.parse::<i64>().ok()?)
}

struct MoneyCoercer;

impl ScalarCoercer for MoneyCoercer {
    fn serialize(&self, value: &Value) -> Result<Value, FieldError> {
        value
            .as_i64()
            .map(money_out)
            .ok_or_else(|| FieldError::new("Money"))
    }

    fn parse_value(&self, value: &Value) -> Result<Value, FieldError> {
        money_in(value)
            .map(Value::Int)
            .ok_or_else(|| FieldError::new("Money"))
    }
}

/// 200 custom-scalar serialisations plus parsed list input.
fn scalars() -> Workload {
    let prices = |n: i64| Value::List((0..n).map(|i| Value::Int(i * 101)).collect());
    let server = Server::builder()
        .sdl(SCALAR_SDL)
        .scalar_fn(
            "Money",
            |v| v.as_i64().map(money_out).ok_or_else(|| Error::new("Money")),
            |v| {
                money_in(v)
                    .map(Value::Int)
                    .ok_or_else(|| Error::new("Money"))
            },
        )
        .query("prices", move |ctx| Ok(prices(ctx.arg::<i64>("n")?)))
        .query("total", |ctx| {
            Ok(ctx.arg::<Vec<i64>>("amounts")?.iter().sum::<i64>())
        })
        .build()
        .unwrap();
    let core = SchemaBuilder::new()
        .add_sdl(SCALAR_SDL)
        .scalar_coercer("Money", MoneyCoercer)
        .sync_resolver("Query", "prices", move |ctx| {
            Ok(prices(
                ctx.arg("n").and_then(Value::as_i64).unwrap_or_default(),
            ))
        })
        .sync_resolver("Query", "total", |ctx| {
            let sum = ctx
                .arg("amounts")
                .and_then(Value::as_list)
                .map_or(0, |l| l.iter().filter_map(Value::as_i64).sum::<i64>());
            Ok(Value::Int(sum))
        })
        .build()
        .unwrap();
    Workload {
        name: "custom scalars (200 out, 4 in)",
        fields: 2,
        server,
        server_request: Box::new(|| Request::new(SCALAR_QUERY)),
        core: Arc::new(core),
        core_request: Box::new(|| ExecutionRequest::new(SCALAR_QUERY)),
    }
}

// -- error mapping ----------------------------------------------------------

#[derive(Debug)]
pub struct OutOfStock(i64);

impl std::fmt::Display for OutOfStock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} out of stock", self.0)
    }
}

impl std::error::Error for OutOfStock {}

impl ToFieldError for OutOfStock {
    fn to_field_error(&self) -> FieldError {
        FieldError::new(format!("Item {} is out of stock", self.0))
            .with_extension("code", Value::from("OUT_OF_STOCK"))
    }
}

const ERROR_SDL: &str = "type Query { items(n: Int!): [Item!]! } type Item { id: Int! stock: Int }";
const ERROR_QUERY: &str = "{ items(n: 50) { id stock } }";

/// 50 field errors from a domain error type mapped to `extensions.code`.
fn errors() -> Workload {
    let server = Server::builder()
        .sdl(ERROR_SDL)
        .map_error::<OutOfStock>()
        .query("items", |ctx| Ok(items(ctx.arg::<i64>("n")?)))
        .resolver("Item", "stock", |ctx| -> Result<i64, Error> {
            Err(OutOfStock(ctx.parent_as("id")?))?
        })
        .build()
        .unwrap();
    let core = SchemaBuilder::new()
        .add_sdl(ERROR_SDL)
        .sync_resolver("Query", "items", |ctx| {
            Ok(items(
                ctx.arg("n").and_then(Value::as_i64).unwrap_or_default(),
            ))
        })
        .sync_resolver("Item", "stock", |ctx| {
            let id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or_default();
            Err(OutOfStock(id).to_field_error())
        })
        .build()
        .unwrap();
    Workload {
        name: "error mapping (50 errors)",
        fields: 1 + 50 * 2,
        server,
        server_request: Box::new(|| Request::new(ERROR_QUERY)),
        core: Arc::new(core),
        core_request: Box::new(|| ExecutionRequest::new(ERROR_QUERY)),
    }
}

// -- federation entities ----------------------------------------------------

const ENTITY_COUNT: usize = 100;

fn representations_value(count: usize, mix: EntityMix) -> Value {
    let src = representations(count, mix);
    let ast = artemis_parser::parse_const_value(&src).expect("valid representations");
    Value::from_const_ast(&ast).expect("constant representations")
}

fn product(rep: artemis_federation::Representation) -> Value {
    let mut fields = rep.into_fields();
    if !fields.contains_key("id") {
        let id = fields
            .get("sku")
            .and_then(Value::as_str)
            .map_or_else(String::new, |s| format!("id-{s}"));
        fields.insert("id".to_owned(), Value::String(id));
    }
    Value::Object(fields)
}

fn products_builder() -> ServerBuilder {
    Server::builder()
        .sdl(PRODUCTS_SDL)
        .query("product", |_| Ok(Value::Null))
        .query("deprecatedProduct", |_| Ok(Value::Null))
        .resolver("User", "averageProductsCreatedPerYear", |ctx| {
            let total: Option<i64> = ctx.parent_as("totalProductsCreated")?;
            let years: Option<i64> = ctx.parent_as("yearsOfEmployment")?;
            Ok(match (total, years) {
                (Some(t), Some(y)) if y != 0 => Some(t / y),
                _ => None,
            })
        })
        .entity_fn("Product", |_ctx, rep| Ok(product(rep)))
        .entity_fn("ProductResearch", |_ctx, rep| Ok(rep.into_value()))
        .entity_fn("User", |_ctx, rep| Ok(rep.into_value()))
        .entity_fn("DeprecatedProduct", |_ctx, rep| Ok(rep.into_value()))
        .entity_fn("Inventory", |_ctx, rep| Ok(rep.into_value()))
}

fn products_core() -> Schema {
    SubgraphBuilder::new()
        .add_sdl(PRODUCTS_SDL)
        .sync_resolver("Query", "product", |_| Ok(Value::Null))
        .sync_resolver("Query", "deprecatedProduct", |_| Ok(Value::Null))
        .sync_resolver("User", "averageProductsCreatedPerYear", |ctx| {
            let obj = ctx.parent.as_object();
            let total = obj
                .and_then(|o| o.get("totalProductsCreated"))
                .and_then(Value::as_i64);
            let years = obj
                .and_then(|o| o.get("yearsOfEmployment"))
                .and_then(Value::as_i64);
            Ok(match (total, years) {
                (Some(t), Some(y)) if y != 0 => Value::Int(t / y),
                _ => Value::Null,
            })
        })
        .entity_resolver_fn("Product", |_ctx, rep| Ok(product(rep)))
        .entity_resolver_fn("ProductResearch", |_ctx, rep| Ok(rep.into_value()))
        .entity_resolver_fn("User", |_ctx, rep| Ok(rep.into_value()))
        .entity_resolver_fn("DeprecatedProduct", |_ctx, rep| Ok(rep.into_value()))
        .entity_resolver_fn("Inventory", |_ctx, rep| Ok(rep.into_value()))
        .build()
        .unwrap()
        .into_schema()
}

const ENTITIES_QUERY: &str = artemis_bench::corpora::federation::ENTITIES_QUERY;

/// `_entities` with 100 mixed-type representations (incl. `@requires`).
fn entities() -> Workload {
    let reps = representations_value(ENTITY_COUNT, EntityMix::MixedTypes);
    let vars = {
        let mut m = OrderedMap::with_capacity(1);
        m.insert("representations".to_owned(), reps);
        m
    };
    let v2 = vars.clone();
    Workload {
        name: "_entities (100 mixed reps)",
        fields: ENTITY_COUNT as u64,
        server: products_builder().build().unwrap(),
        server_request: Box::new(move || Request::new(ENTITIES_QUERY).variables(vars.clone())),
        core: Arc::new(products_core()),
        core_request: Box::new(move || ExecutionRequest::new(ENTITIES_QUERY).variables(v2.clone())),
    }
}
