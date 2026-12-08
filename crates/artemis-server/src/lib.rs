//! Shared GraphQL server runtime for Artemis (the DGS / Spring GraphQL
//! analog).
//!
//! The SDL is the source of truth. A [`ServerBuilder`] loads it (strings,
//! files, directories), and you register code against its type and field
//! names: field resolvers, type resolvers, custom scalars, directive
//! wirings, federation entity resolvers, dataloaders, application data and
//! error mappers. [`ServerBuilder::build`] checks every registration
//! against the schema and fails at startup — listing every problem at once
//! — when a resolver names a type or field that does not exist, when a
//! field that needs a resolver has none (see [`ResolverRequirements`]),
//! when something is registered twice, or when a federation entity has no
//! entity resolver.
//!
//! The resulting [`Server`] executes transport-independent [`Request`]s:
//!
//! - **Context and DI.** Resolvers receive a [`Ctx`]: typed arguments
//!   ([`Ctx::arg`]), application data registered once
//!   ([`ServerBuilder::app_data`]) and request data attached by the
//!   transport ([`Request::data`]), both looked up by type
//!   ([`Ctx::data`]).
//! - **Dataloaders.** Loaders are registered once ([`ServerBuilder::loader`])
//!   and created fresh for every request; `artemis-core`'s executor
//!   dispatches them through its batch-dispatch hook whenever the current
//!   level of resolvers has yielded, so an N+1 query becomes one batch per
//!   level — no timers.
//! - **Federation.** When the SDL is a federation subgraph (it links the
//!   federation spec, or uses `@key`), the schema is built by
//!   `artemis-federation` and entity resolvers registered with
//!   [`ServerBuilder::entity`], [`ServerBuilder::entity_batch`] or
//!   [`ServerBuilder::entity_loader`] (backed by a dataloader) serve
//!   `_entities`. Plain schemas work the same way without it.
//! - **Subscriptions.** A subscription field gets a *subscribe resolver*
//!   ([`ServerBuilder::subscription`]) returning a stream of events, and
//!   optionally an event resolver ([`ServerBuilder::subscription_event`])
//!   mapping each event; [`Server::subscribe`] returns a [`ResponseStream`]
//!   of one response per event, executed like a query with fresh
//!   dataloaders per event. [`Server::execute`] answers a subscription
//!   operation with a request error. Transports (WebSocket, SSE) drive the
//!   response stream and close it by dropping it.
//! - **Incremental delivery.** With
//!   [`ServerBuilder::incremental_delivery`] (off by default), `@defer` and
//!   `@stream` exist and [`Server::execute_incremental`] answers with the
//!   initial result and then one payload per batch of deferred fragments
//!   and streamed items; list fields returning a [`stream::Stream`] from
//!   [`ServerBuilder::query`], [`ServerBuilder::mutation`], or
//!   [`ServerBuilder::resolver`] produce their items as a stream.
//! - **Errors.** Resolvers return [`Result<T, Error>`](Error); internal
//!   errors are hidden from clients unless mapped ([`ToFieldError`],
//!   [`ServerBuilder::error_mapper`]) or explicitly exposed.
//!
//! Everything is plain method calls — no macros are needed. Front-end
//! crates such as `artemis-schema-first` (proc macros with compile-time
//! SDL checks) and `artemis-codegenerator` (`build.rs` code generation)
//! generate these same [`ServerBuilder`] calls. Group registrations with
//! [`Registration`] and apply them with [`ServerBuilder::register`]. The
//! crate depends on no async runtime and knows nothing about HTTP.
//!
//! # Example
//!
//! ```
//! use std::collections::HashMap;
//! use std::future::Future;
//!
//! use artemis_dataloader::BatchLoader;
//! use artemis_server::{Request, Server, Value};
//!
//! #[derive(Clone)]
//! struct AuthorLoader;
//!
//! impl BatchLoader for AuthorLoader {
//!     type Key = i64;
//!     type Value = Value;
//!     type Error = std::convert::Infallible;
//!     fn load(&self, ids: &[i64]) -> impl Future<Output = Result<HashMap<i64, Value>, Self::Error>> + Send {
//!         let found = ids.iter().map(|&id| (id, Value::object([("name", Value::from(format!("Author {id}")))])));
//!         std::future::ready(Ok(found.collect()))
//!     }
//! }
//!
//! let server = Server::builder()
//!     .sdl(r#"
//!         type Query { books: [Book!]! }
//!         type Book { title: String! authorId: Int! author: Author! }
//!         type Author { name: String! }
//!     "#)
//!     .batch_loader(AuthorLoader)
//!     .query("books", |_ctx| {
//!         Ok((1..=3_i64)
//!             .map(|i| Value::object([("title", Value::from(format!("Book {i}"))), ("authorId", Value::Int(i % 2))]))
//!             .collect::<Vec<_>>())
//!     })
//!     .resolver("Book", "author", |ctx| {
//!         let loader = ctx.loader::<AuthorLoader>()?;
//!         let id = ctx.parent_as::<i64>("authorId")?;
//!         Ok(async move { Ok(loader.load(id).await?.unwrap_or(Value::Null)) })
//!     })
//!     .build()
//!     .expect("valid server");
//!
//! let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
//! let response = rt.block_on(server.execute(Request::new("{ books { title author { name } } }")));
//! assert!(response.errors.is_empty(), "{:?}", response.errors);
//! ```

mod builder;
mod context;
mod diagnostics;
mod directive;
mod entity;
mod error;
mod handler;
mod lifecycle;
mod loaders;
mod local;
mod pipeline;
mod registration;
mod resolver;
mod scalar;
mod sdl;
mod server;
mod subscription;
mod value;

pub use artemis_core::{
    APOLLO_MANIFEST_FORMAT, APOLLO_MANIFEST_VERSION, APQ_VERSION, ApqConfig,
    CANNOT_SEND_PQ_ID_AND_BODY_CODE, CANNOT_SEND_PQ_ID_AND_BODY_MESSAGE,
    DEFAULT_DOCUMENT_CACHE_MAX_BYTES, DEFAULT_DOCUMENT_CACHE_MAX_DOCUMENT_BYTES,
    DEFAULT_DOCUMENT_CACHE_MAX_ENTRIES, DEFAULT_MAX_DEPTH, DocumentCache, DocumentCacheConfig,
    DocumentCacheStats, DocumentKey, FieldError, LocalContext, LocalContextTree,
    LocalContextUpdate, ManifestError, ManifestOperation, OPERATION_NOT_ALLOWED_CODE,
    OperationManifest, OperationStore, OperationTypes, OrderedMap,
    PERSISTED_QUERY_HASH_MISMATCH_CODE, PERSISTED_QUERY_HASH_MISMATCH_MESSAGE,
    PERSISTED_QUERY_NOT_FOUND_CODE, PERSISTED_QUERY_NOT_FOUND_MESSAGE,
    PERSISTED_QUERY_NOT_IN_LIST_CODE, PERSISTED_QUERY_NOT_SUPPORTED_CODE,
    PERSISTED_QUERY_NOT_SUPPORTED_MESSAGE, PERSISTED_QUERY_ONLY_CODE, PERSISTED_QUERY_ONLY_MESSAGE,
    PERSISTED_QUERY_UNSUPPORTED_VERSION_MESSAGE, PathSegment, PersistedOperations, ResolvedValue,
    Sha256, StoredOperation, TrustedOperationsConfig, Value, encode_sha256_hex, parse_sha256_hex,
    persisted_query_not_found_response, persisted_query_not_supported_response, sha256, sha256_hex,
};
pub use artemis_federation::{
    FEDERATED_TRACING_EXTENSION_KEY, FEDERATED_TRACING_HEADER_NAME, FEDERATED_TRACING_HEADER_VALUE,
    FederatedTraceRequest, FederatedTracingErrors, FederatedTracingInstrumentation,
    FederatedTracingOptions, Representation,
};
pub use builder::{FederationMode, ResolverRequirements, ServerBuilder};
pub use context::{Ctx, EntityCtx};
pub use diagnostics::{BuildError, Diagnostic, DiagnosticCode};
pub use directive::{DirectiveLocation, DirectiveSite, DirectiveWiring};
pub use entity::AsyncEntityResolver;
pub use error::{
    Error, ErrorPolicy, INTERNAL_ERROR_MESSAGE, InternalErrorHook, Result, ToFieldError, codes,
};
pub use handler::{
    EntityOutput, FieldItem, FieldOutput, IntoEntityResolver, IntoFieldResolver,
    IntoListStreamResolver, IntoSubscriptionResolver, ResolveOutput, StreamOutput, marker,
};
pub use local::{IntoResolveOutput, WithLocal};
pub use registration::Registration;
pub use resolver::{
    AsyncResolver, DetachedAsyncResolver, MapResult, PropertyResolver, map_future_err,
    map_future_ok,
};
pub use server::{Request, Response, Server};
pub use subscription::{AsyncStreamResolver, EventStream, IntoEvent, ResponseStream};

/// Streams for subscriptions: the [`Stream`](stream::Stream) trait
/// (`futures-core`'s) and [`iter`](stream::iter), a stream over an
/// iterator, for sources that need no stream library.
pub mod stream {
    pub use artemis_core::Stream;
    pub use artemis_core::subscription::{Iter, iter};
}
pub use value::{
    FromValue, FromValueRef, IntoValue, enum_value, input_field, input_field_or_else,
    input_field_ref, input_object, unknown_enum_value,
};
