# Schema-first resolvers

The SDL is the source of truth, and Rust code is checked against it. There
are three ways to write the Rust side. Each generates the same
`ServerBuilder` calls, so you can mix them in one server:

| Way | Checked | Example |
|---|---|---|
| The runtime API (`ServerBuilder` calls) | at startup (`build`) | `examples/subgraph` |
| `artemis-schema-first` (`#[resolvers]`, derives) | at compile time, when the schema path is configured, and at startup | `examples/subgraph-macros` |
| `artemis-codegenerator` (`build.rs`) | at compile time (generated traits) and at startup | `examples/subgraph-codegen` |

The three examples serve the same schema. Their tests check that all
three answer every request identically.

## The runtime API

A resolver is a closure over a `Ctx`. The context gives typed arguments,
the parent value, request and application data, and dataloaders:

```rust
use artemis_server::{Server, Value};
use artemis_test::Tester;

struct Catalog { currency: &'static str }

let server = Server::builder()
    .sdl(r#"
        type Query { product(sku: ID!): Product }
        type Product { sku: ID! price(withTax: Boolean = false): String! }
    "#)
    // Shared by every request, looked up by type.
    .app_data(Catalog { currency: "EUR" })
    .query("product", |ctx| {
        let sku: String = ctx.arg("sku")?;
        Ok(Value::object([("sku", Value::from(sku)), ("cents", Value::from(1999))]))
    })
    // A field resolver reads its parent.
    .resolver("Product", "price", |ctx| {
        let cents: i64 = ctx.parent_as("cents")?;
        let with_tax: bool = ctx.arg("withTax")?;
        let cents = if with_tax { cents * 120 / 100 } else { cents };
        let catalog = ctx.try_data::<Catalog>()?;
        Ok(format!("{}.{:02} {}", cents / 100, cents % 100, catalog.currency))
    })
    .build()
    .unwrap();

Tester::new(server)
    .execute_blocking(r#"{ product(sku: "a") { price taxed: price(withTax: true) } }"#)
    .assert_data(r#"{"product":{"price":"19.99 EUR","taxed":"23.98 EUR"}}"#);
```

- `query`, `mutation` and `resolver` each accept a synchronous closure
  (`|ctx| Ok(value)`), an async closure (`|ctx| async move { ... }`), a
  fallible-setup async closure (`|ctx| { let x = ctx.arg("x")?; Ok(async move { ... }) }`),
  or (on a list field) a `Stream` of items for `@stream` and list collection.
  For trait-based resolvers whose futures borrow `&self` and `&Ctx<'_>` across
  `.await`, use `field_resolver` (`AsyncResolver`, `DetachedAsyncResolver`, or
  `artemis_core::FieldResolver`).
- Values convert through `IntoValue` (results) and `FromValue` /
  `FromValueRef` (arguments and parents). These are implemented for the
  scalars, `Option`, `Vec`, `Value` and `OrderedMap`, and derived by the
  macros.
- `Registration` groups registrations. `ServerBuilder::register` applies
  them.
- Request data is attached per request with `Request::data` (a transport's
  context hook does this) and read with `ctx.data::<T>()`.

## Local context

When a parent field computes contextual state that only applies to its own
subtree (such as a resolved tenant, locale, currency, or authorization scope)
without polluting sibling fields or smuggling hidden keys into `Value` maps,
return `WithLocal<T>` and read it in descendant resolvers via
`ctx.local::<T>()` / `ctx.try_local::<T>()` (or `#[local]` in macros):

```rust
use artemis_schema_first::resolvers;
use artemis_server::{Server, Value, WithLocal};
use artemis_test::Tester;

#[derive(Clone)]
struct Currency(&'static str);

struct Billing;

#[resolvers]
impl Billing {
    #[query]
    fn org(id: String) -> WithLocal<Value> {
        let cur = if id == "eu" { "EUR" } else { "USD" };
        let org = Value::object([("invoice", Value::object([("cents", Value::Int(1999))]))]);
        WithLocal::new(org, Currency(cur))
    }

    #[resolver(Invoice)]
    fn total(#[parent("cents")] cents: i64, #[local] cur: &Currency) -> String {
        format!("{}.{:02} {}", cents / 100, cents % 100, cur.0)
    }
}

let server = Server::builder()
    .sdl(r#"
        type Query { org(id: ID!): Org! }
        type Org { invoice: Invoice! }
        type Invoice { total: String! }
    "#)
    .register(Billing)
    .build()
    .unwrap();

Tester::new(server)
    .execute_blocking(r#"{ eu: org(id: "eu") { invoice { total } } us: org(id: "us") { invoice { total } } }"#)
    .assert_data(r#"{"eu":{"invoice":{"total":"19.99 EUR"}},"us":{"invoice":{"total":"19.99 USD"}}}"#);
```

- `LocalContext` is a layered, persistent, type-keyed map: child fields can add
  new types with `WithLocal::new` / `.with(...)` without clobbering parent
  types, shadow a parent type for their subtree only, or explicitly replace /
  clear inherited state with `WithLocal::replace` / `WithLocal::clear`.
- `WithLocal<T>` works in `Option<WithLocal<T>>`, `Vec<WithLocal<T>>`
  (per-item local context), `WithLocal<Vec<WithLocal<T>>>`, federation
  entities, subscriptions, `@defer`, and `@stream`.
- Seed initial local context on a request with `Request::local`.

## Macros

Depend on `artemis-schema-first` alongside `artemis-server`. `#[resolvers]`
on an `impl` block registers its marked functions with typed arguments.
Arguments are taken by name, with `#[data]`, `#[parent]` and loader
parameters:

```rust
use artemis_schema_first::resolvers;
use artemis_server::Server;
use artemis_test::Tester;

struct Books;

#[resolvers]
impl Books {
    #[query]
    fn book(id: String) -> Option<String> {
        (id == "1").then(|| "Dune".to_owned())
    }

    #[query]
    fn shout(text: String, times: Option<i64>) -> String {
        text.to_uppercase().repeat(times.unwrap_or(1) as usize)
    }
}

let server = Server::builder()
    .sdl("type Query { book(id: ID!): String shout(text: String!, times: Int): String! }")
    .register(Books)
    .build()
    .unwrap();
Tester::new(server)
    .execute_blocking(r#"{ book(id: "1") shout(text: "hi", times: 2) }"#)
    .assert_data(r#"{"book":"Dune","shout":"HIHI"}"#);
```

With `[package.metadata.artemis] schema = "path/to/schema.graphql"` in
`Cargo.toml`, the macros also check names, `@key` fields and argument types
against the SDL at compile time (see the `artemis-schema-first` crate docs and
`examples/subgraph-macros`). Federation entities can be declared directly on
the `#[resolvers]` impl block when no function body is needed
(`#[entity(Product, key = "sku", loader = ProductLoader)]` or
`#[entity(Product, from_representation)]`), or on methods for custom logic
(`#[entity(Product)]`, `#[entity(Product, batch)]`, or
`#[entity_key(Product, loader = ProductLoader)]`). The derives `InputObject`,
`Enum` and `Scalar` implement the value conversions.

## Code generation

`artemis-codegenerator` runs in `build.rs`. It writes a struct per object
type, an argument struct per field with arguments, and a resolver trait per
type whose fields need code. A missing or mistyped resolver does not
compile. `Generator::render` returns the code without writing it:

```rust
use artemis_codegenerator::{Config, Generator};

let code = Generator::new()
    .schema_str("books.graphql", "type Query { book(id: ID!): Book } type Book { id: ID! title: String! }")
    .config(Config::new().resolve_async("Query.book"))
    .render()
    .unwrap();
assert!(code.contains("pub trait QueryResolvers"));
assert!(code.contains("pub struct QueryBookArgs"));
assert!(code.contains("-> impl Future<Output = Result<Option<Book>, Error>> + Send;"));
```

Async resolvers are configured with `Config::resolve_async`,
`Config::entity_async`, `Config::list_stream_async`, and
`Config::subscription_event_async`:

- Root fields (`Query`, `Mutation`, `Subscription`), federation entities, and
  async list streams return `impl Future<Output = Result<T, Error>> + Send` and
  are implemented as plain `async fn` borrowing `&self` and `&Ctx<'_>` (or
  `&EntityCtx<'_>`) directly across `.await`.
- Non-root object field resolvers return
  `impl Future<Output = Result<T, Error>> + Send + use<'a, Self>` so they stay
  on the executor's zero-clone detached fast path without cloning each parent
  object; extract fields from `ctx` and `{Type}Ref<'_>` before `async move`
  (`&self` can still be borrowed across `.await`, and no `Box::pin` is needed).

In a real crate, `build.rs` calls `generate()`, and the crate includes
`$OUT_DIR/artemis_schema.rs`. See `examples/subgraph-codegen` (its
`build.rs` and `src/lib.rs`) and the `artemis-codegenerator` crate docs.
