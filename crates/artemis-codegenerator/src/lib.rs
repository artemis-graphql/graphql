//! Build-script code generation for `artemis-server`: Rust types,
//! resolver traits and one-call registration from GraphQL SDL.
//!
//! From a schema, the generator writes:
//!
//! - a struct per object and input object type, an enum per GraphQL enum,
//!   an enum per interface and union (one variant per concrete type), and
//!   an alias per custom scalar or mapped type — with `Option` for
//!   nullable types, `Vec` for lists, descriptions as doc comments,
//!   `@deprecated` as `#[deprecated]`, input defaults applied, `Box` where
//!   types are recursive, and conversions to and from `artemis_server`'s
//!   `Value` (`FromValue`/`IntoValue`);
//! - a borrowed `{Type}Ref<'_>` view per object type, which resolver
//!   methods receive as their parent: it reads fields from the parent value
//!   on demand (`TryFrom` gives the owned struct);
//! - an argument struct per field with arguments, and a key type per
//!   federation entity (an enum when it has several `@key`s);
//! - a `{Type}Resolvers` trait per type whose fields need code, with a
//!   typed method per such field (a list field configured with
//!   [`Config::list_stream`] returns a stream of items), and a
//!   `{Type}Entity` trait per entity
//!   with a typed reference resolver — **a missing method, or one with the
//!   wrong argument, parent or return type, does not compile**;
//! - `register(resolvers)`, an `artemis_server::Registration` that adds
//!   the SDL, the scalar coercions and every resolver to a
//!   `ServerBuilder`.
//!
//! The generated code uses only the public API of `artemis-server`: it
//! makes the builder calls (`sdl_named`, `resolver`, `resolver_impl`,
//! `subscription`, `subscription_impl`, `subscription_event`,
//! `subscription_event_impl`, `list_stream_impl`, `entity`,
//! `entity_impl`, `scalar`, `default_resolver`) a hand-written server
//! would.
//!
//! # Use
//!
//! In `Cargo.toml`, the generator is a build dependency and the generated
//! code needs `artemis-server`:
//!
//! ```toml
//! [dependencies]
//! artemis-server = "..."
//!
//! [build-dependencies]
//! artemis-codegenerator = "..."
//! ```
//!
//! In `build.rs`, add the schema (files, directories or strings, merged as
//! `artemis-server` merges them), configure the mapping and generate:
//!
//! ```no_run
//! use artemis_codegenerator::{CodegenError, Config, Generator, ScalarType};
//!
//! fn main() -> Result<(), CodegenError> {
//!     Generator::new()
//!         .schema("schema") // every .graphql/.graphqls/.gql file below it
//!         .config(
//!             Config::new()
//!                 .scalar("DateTime", ScalarType::new("crate::DateTime"))
//!                 .resolve_async("Product.warehouse")
//!                 .entity_async("Product"),
//!         )
//!         .generate()?;
//!     Ok(())
//! }
//! ```
//!
//! The code goes to `$OUT_DIR/artemis_schema.rs`, wrapped in
//! `pub mod schema`; include it in the crate:
//!
//! ```text
//! // src/lib.rs
//! include!(concat!(env!("OUT_DIR"), "/artemis_schema.rs"));
//! ```
//!
//! `generate` prints `cargo:rerun-if-changed` for every file and directory
//! it read (so adding a file to a schema directory regenerates), and on
//! failure returns every problem found, each with its file, line and
//! column and, where there is one, the configuration that fixes it:
//!
//! ```text
//! artemis-codegenerator found 1 problem:
//! schema/inventory.graphql:12:14: custom scalar `DateTime` has no Rust type
//!   help: configure one: `Config::scalar("DateTime", ScalarType::new("path::to::Type"))` (`artemis_server::Value` passes any value through)
//! ```
//!
//! To commit the generated code instead (to read it in review, or build
//! without the build script), see [`Generator::write_to`].
//!
//! # What is generated
//!
//! For this schema:
//!
//! ```graphql
//! type Query { book(id: ID!): Book }
//! type Book { id: ID! title(upper: Boolean = false): String! }
//! ```
//!
//! the generator writes (doc comments and conversions elided):
//!
//! ```text
//! pub struct Book {
//!     pub id: String,
//! }
//!
//! pub struct QueryBookArgs {
//!     pub id: String,
//! }
//!
//! pub struct BookTitleArgs {
//!     pub upper: Option<bool>,
//! }
//!
//! pub trait BookResolvers {
//!     fn title(&self, ctx: &Ctx<'_>, parent: BookRef<'_>, args: BookTitleArgs) -> Result<String, Error>;
//! }
//!
//! pub trait QueryResolvers {
//!     fn book(&self, ctx: &Ctx<'_>, args: QueryBookArgs) -> Result<Option<Book>, Error>;
//! }
//!
//! pub trait Resolvers: BookResolvers + QueryResolvers + Send + Sync + 'static {}
//!
//! pub fn register<R: Resolvers>(resolvers: R) -> impl Registration { .. }
//! ```
//!
//! `Book.id` is a struct field, served from the parent value by the
//! executor's default property resolver; `Book.title` takes arguments, so
//! it is a trait method. You implement the traits on one type and
//! register it:
//!
//! ```text
//! struct Library;
//!
//! impl schema::QueryResolvers for Library {
//!     fn book(&self, ctx: &Ctx<'_>, args: schema::QueryBookArgs) -> Result<Option<schema::Book>, Error> {
//!         let shelf = ctx.data::<Shelf>()?;
//!         Ok(shelf.find(&args.id).map(|b| schema::Book { id: b.id.clone() }))
//!     }
//! }
//!
//! impl schema::BookResolvers for Library {
//!     fn title(&self, ctx: &Ctx<'_>, parent: schema::BookRef<'_>, args: schema::BookTitleArgs) -> Result<String, Error> {
//!         let title = ctx.data::<Shelf>()?.title(parent.id()?);
//!         Ok(if args.upper == Some(true) { title.to_uppercase() } else { title })
//!     }
//! }
//!
//! let server = Server::builder()
//!     .app_data(shelf)
//!     .register(schema::register(Library))
//!     .build()?;
//! ```
//!
//! Every method gets the resolver context (`&Ctx` or, for entities,
//! `&EntityCtx`) for app data, request data and dataloaders. The
//! `examples/subgraph-codegen` crate is a complete subgraph built this
//! way, and its tests check that it answers exactly as the hand-written
//! `examples/subgraph` does.
//!
//! ## Which fields are methods
//!
//! The fields that need code are the ones `artemis-server`'s
//! `ResolverRequirements` requires by default: root fields and fields with
//! arguments, never federation `@external` fields. Every other field is a
//! struct field. [`Config::resolve`] and [`Config::resolve_async`] make a
//! field a method (a computed field, or one loaded through a dataloader);
//! [`Config::property`] keeps a field with arguments on the struct.
//!
//! This is configuration rather than a default method you override
//! because registration cannot see which default methods a type
//! overrides, and registering a resolver for every field would replace
//! the executor's property fast path for all of them.
//!
//! ## Subscription fields
//!
//! A field of the subscription root is a method too, but it subscribes
//! rather than resolves: it returns the field's source stream,
//! `Result<EventStream<T>, Error>` (or `impl Future<Output =
//! Result<EventStream<T>, Error>> + Send`, implemented as `async fn`,
//! when async), where `T` is the field's type and
//! `artemis_server::EventStream<T>` is a boxed `Stream` of `Result<T,
//! Error>` events. It is registered with `ServerBuilder::subscription`
//! (or `subscription_impl`), and each event is executed against the
//! subscription's selection set as the field's value.
//!
//! [`Config::subscription_event`] adds the optional per-event step: the
//! stream then carries source events of a Rust type you name (a generated
//! struct, a mapped type, anything with `FromValue` and `IntoValue`), and a
//! second method, `{field}_event(&self, ctx, event, args) -> Result<T,
//! Error>`, maps each event to the field's value with the field's
//! arguments and the event's own dataloaders. It is registered with
//! `ServerBuilder::subscription_event` (or `subscription_event_impl` with
//! [`Config::subscription_event_async`]); an `Err` there is a field error of
//! that event's response, and the subscription goes on.
//!
//! ```text
//! // Config::new().subscription_event("Subscription.stockChanged", "crate::StockEvent")
//! pub trait SubscriptionResolvers {
//!     fn stock_changed(&self, ctx: &Ctx<'_>, args: SubscriptionStockChangedArgs)
//!         -> Result<EventStream<crate::StockEvent>, Error>;
//!     fn stock_changed_event(&self, ctx: &Ctx<'_>, event: crate::StockEvent,
//!         args: SubscriptionStockChangedArgs) -> Result<Product, Error>;
//! }
//! ```
//!
//! ## Async lists
//!
//! [`Config::list_stream`] (or [`Config::list_stream_async`]) makes a list
//! field's method return a stream of the list's items rather than the
//! list: `Result<EventStream<Item>, Error>` (or `impl Future<Output =
//! Result<EventStream<Item>, Error>> + Send`, implemented as `async fn`),
//! where `Item` is the item type (`[Product!]!` streams `Product`,
//! `[String]` streams `Option<String>`). It is registered with
//! `ServerBuilder::resolver` (or `list_stream_impl` when async): with `@stream` the
//! server sends each item as the stream produces it, and otherwise
//! collects the stream into the list. An `Err` item ends the list with
//! that field error. The option on a field that is not a list, or on a
//! subscription root field, is a generator error located in the SDL.
//!
//! ```text
//! // Config::new().list_stream("Query.products")
//! pub trait QueryResolvers {
//!     fn products(&self, ctx: &Ctx<'_>, args: QueryProductsArgs)
//!         -> Result<EventStream<Product>, Error>;
//! }
//! ```
//!
//! ## Async methods
//!
//! Async trait methods use return-position `impl Future<Output = Result<T,
//! Error>> + Send` — no `Box::pin` and no boxed future alias in user code:
//!
//! - **Root fields** (`Query`, `Mutation`, `Subscription` subscribe and
//!   event methods), **federation entities** ([`Config::entity_async`]),
//!   and **async list streams** ([`Config::list_stream_async`]) return
//!   `impl Future<Output = Result<T, Error>> + Send`. Implement them as
//!   plain `async fn`: the future can borrow `&self`, `&Ctx<'_>` (or
//!   `&EntityCtx<'_>`), and `parent` across `.await` without hoisting.
//! - **Non-root object field resolvers** ([`Config::resolve_async`] on a
//!   non-root type) return `impl Future<Output = Result<T, Error>> + Send +
//!   use<'a, Self>` with `&'a self`. The executor compacts each parent
//!   object in place on its zero-clone detached fast path
//!   (`FieldResolver::resolve_detached_borrowed`), so the future cannot
//!   borrow `ctx` or the borrowed `{Type}Ref<'_>` parent across `.await`
//!   without cloning the parent object on every list element. Extract what
//!   the future needs from `ctx` and `parent` before `async move { .. }`;
//!   `&self` can still be borrowed across `.await`, and there is no
//!   hand-written `Box::pin`.
//!
//! ## Names
//!
//! Types and enum values become `UpperCamelCase`, fields and arguments
//! `snake_case` ([`naming`]); Rust keywords become raw identifiers
//! (`r#type`) or get a trailing underscore (`self_`), names that collide
//! after conversion get numeric suffixes, and runtime items whose names a
//! schema type takes (`Value`, `Error`, `Option`, ...) are written with
//! their full paths.
//!
//! # Configuration
//!
//! [`Config`]: scalar mappings with their wire coercion
//! ([`ScalarType`]), per-field and per-argument Rust type overrides
//! ([`Config::field_type`], [`Config::arg_type`]), mapping GraphQL types to
//! existing Rust types ([`Config::map_type`], passing `parent: &T` via
//! `Ctx::parent::<T>()`), renames, resolver and async choices, Rust-only
//! struct fields ([`Config::extra_field`]), derives and attributes, the
//! module layout ([`Layout`]), and whether the SDL is embedded. See
//! [`artemis-server`'s built-in scalar mapping](https://docs.rs/artemis-server/latest/artemis_server/#built-in-scalar-mapping)
//! for `artemis_server::Id` and the five accepted `Int` integer types.
//!
//! # Generated code and lints
//!
//! The output is deterministic (the same schema and configuration give
//! byte-identical code) and laid out for reading, wrapped at 100 columns.
//! The emitter writes text itself, so the generator has no
//! `proc-macro2`/`quote`/`prettyplease` dependencies; its layout is close
//! to rustfmt's but not identical.
//!
//! Generated code passes `clippy::pedantic` and the workspace lints
//! except for a fixed set that depends on the schema rather than the
//! generator (`non_camel_case_types` for schema names, `doc_markdown` for
//! descriptions, `too_many_lines` and `large_enum_variant` for big types,
//! ...); the module allows those and nothing else. The tests compile and
//! lint every checked-in snapshot.
//!
//! # Example
//!
//! [`Generator::render`] returns the code without writing it:
//!
//! ```
//! use artemis_codegenerator::Generator;
//!
//! let code = Generator::new()
//!     .schema_str(
//!         "library.graphql",
//!         "type Query { book(id: ID!): Book }\n\
//!          type Book { id: ID! title(upper: Boolean = false): String! }",
//!     )
//!     .render()?;
//! assert!(code.contains("pub struct Book {"));
//! assert!(code.contains("pub struct BookRef<'a> {"));
//! assert!(code.contains("parent: BookRef<'_>,"));
//! assert!(code.contains("pub fn register<R: Resolvers>(resolvers: R) -> impl Registration {"));
//! # Ok::<(), artemis_codegenerator::CodegenError>(())
//! ```

mod arena;
mod classify;
mod config;
mod emit;
mod error;
mod generator;
mod hash;
mod model;
pub mod naming;
mod output;
mod paths;
mod plan;
mod source;
mod writer;

pub use config::{Config, Layout, ScalarType};
pub use error::{CodegenError, Diagnostic, Location};
pub use generator::{DEFAULT_MODULE, DEFAULT_OUT_FILE, Generated, Generator};
