//! [`ServerBuilder`]: SDL, registrations, and startup verification.

use std::any::{TypeId, type_name};
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt::Write as _;
use std::future::Future;
use std::hash::Hash;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use artemis_core::incremental::ListStreamResolver;
use artemis_core::{
    ApqConfig, DEFAULT_MAX_DEPTH, DocumentCache, DocumentCacheConfig, FieldResolver,
    FnTypeResolver, Instrumentation, PersistedOperations, RequestData, ResolveContext,
    ResolveFuture, ResolverRegistry, ScalarCoercer, Schema, SchemaBuilder, Stream,
    SubscriptionResolver, TrustedOperationsConfig, TypeDef, TypeResolver, Value, is_builtin_scalar,
    is_introspection_type,
};
use artemis_dataloader::{BatchLoader, DataLoader, LoaderConfig};
use artemis_federation::{
    EntityResolver, FederatedTracingInstrumentation, FederatedTracingOptions, FederationDirective,
    FederationError, Representation, RepresentationEntityResolver, SubgraphBuilder,
    SubgraphMetadata, TransformedSubgraph, transform,
};
use artemis_parser::{self as ast, OperationType};

use crate::context::{Ctx, EntityCtx, Shared};
use crate::diagnostics::{BuildError, Diagnostic, DiagnosticCode, hint};
use crate::directive::{DirectiveLocation, DirectiveSite, DirectiveWiring};
use crate::entity::{
    AsyncEntityResolver, BorrowingEntityAsyncFn, EntityAsyncFn, EntityBatchFn, EntityFn,
    EntityTryAsyncFn, LoaderEntity,
};
use crate::error::{
    Error, ErrorPolicy, InternalErrorHook, RegisteredMapper, ToFieldError, mapper_for,
};
use crate::lifecycle::{
    BUILTIN_DIRECTIVES, BuildEvent, Detection, DirectiveKnowledge, Federation, Stage,
    decide_federation, transition,
};
use crate::loaders::{LoaderFactory, LoaderKey, LoaderLookup, LoaderType};
use crate::local::IntoResolveOutput;
use crate::pipeline::{
    PersistedDecision, PersistedHooks, TrustedSetting, UserHooks, assemble, decide_persisted,
};
use crate::registration::Registration;
use crate::resolver::{
    AsyncFn, AsyncResolver, BorrowingAsyncFn, DetachedAsyncFn, DetachedAsyncResolver,
    PropertyResolver, SyncFn, TryAsyncFn,
};
use crate::scalar::FnScalar;
use crate::sdl::{FnvBuildHasher, Kind, SchemaIndex, SdlSource, read_path};
use crate::server::{BuiltSchema, FederationInfo, INST_STRIPES, Server, ServerInner};
use crate::subscription::{
    AsyncStreamResolver, BorrowingListStreamAsyncFn, BorrowingSubscribeAsyncFn, IntoEvent,
    ListStreamAsyncFn, ListStreamFn, SubscribeAsyncFn, SubscribeFn, TrySubscribeAsyncFn,
};

/// Whether the server builds a federation subgraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FederationMode {
    /// A subgraph if the SDL links the federation spec
    /// (`@link(url: "https://specs.apollo.dev/federation/v2.x")`, under
    /// whatever name the link directive has) or uses `@key` / `@extends`
    /// (federation v1); a plain GraphQL schema otherwise. While a source
    /// fails to load or parse this is undecided, and checks that depend on
    /// it are skipped.
    #[default]
    Auto,
    /// Always a federation subgraph (a schema without a federation `@link`
    /// is a federation v1 subgraph).
    Enabled,
    /// Always a plain GraphQL schema.
    Disabled,
}

/// Which fields must have a resolver, checked at startup.
///
/// A field without a registered resolver is served by the default property
/// resolver, which reads the field's name from the parent object value
/// (graphql-java's `PropertyDataFetcher`). That cannot work for:
///
/// - **root fields** (`Query`, `Mutation`, `Subscription`): there is no
///   parent object, so a missing resolver always returns `null`;
/// - **fields with arguments**: the property resolver ignores arguments,
///   so a field declaring them almost certainly needs code.
///
/// These are required by default (as Spring GraphQL's schema inspection
/// and DGS's root-field checks report them). Federation `@external` fields
/// are never required — their values come from the representation. Mark a
/// field that really is served by its parent's property with
/// [`ServerBuilder::default_resolver`].
///
/// In a federation subgraph every entity type with a resolvable `@key`
/// needs an entity resolver ([`ResolverRequirements::entity_resolvers`]);
/// use [`ServerBuilder::entity_from_representation`] for entities whose
/// fields all come from the representation or from field resolvers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResolverRequirements {
    /// Every root operation field needs a resolver (default `true`).
    pub root_fields: bool,
    /// Every object field declaring arguments needs a resolver (default
    /// `true`).
    pub fields_with_arguments: bool,
    /// Every resolvable entity type needs an entity resolver (default
    /// `true`).
    pub entity_resolvers: bool,
    /// Every custom scalar declared in the SDL needs an implementation
    /// (default `false`: a custom scalar without one passes values through
    /// unchanged, which suits JSON-like scalars).
    pub scalar_coercers: bool,
}

impl Default for ResolverRequirements {
    fn default() -> Self {
        Self {
            root_fields: true,
            fields_with_arguments: true,
            entity_resolvers: true,
            scalar_coercers: false,
        }
    }
}

impl ResolverRequirements {
    /// No requirements: only registrations that do not match the schema fail
    /// the build.
    pub const fn none() -> Self {
        Self {
            root_fields: false,
            fields_with_arguments: false,
            entity_resolvers: false,
            scalar_coercers: false,
        }
    }
}

/// Which type a field registration targets.
enum Target {
    Type(String),
    Root(OperationType),
}

impl Target {
    fn describe(&self) -> String {
        match self {
            Self::Type(t) => t.clone(),
            Self::Root(op) => format!("<{} root>", op.as_str()),
        }
    }
}

type FastHashMap<K, V> = HashMap<K, V, FnvBuildHasher>;
type FastHashSet<K> = HashSet<K, FnvBuildHasher>;

type MakeResolver = Box<dyn FnOnce(&Arc<Shared>) -> Arc<dyn FieldResolver>>;
type MakeListStream = Box<dyn FnOnce(&Arc<Shared>) -> Arc<dyn ListStreamResolver>>;

/// How a field registration's resolver is made.
enum Make {
    Field(MakeResolver),
    FieldReady(Arc<dyn FieldResolver>),
    ListStream(MakeListStream),
    ListStreamReady(Arc<dyn ListStreamResolver>),
}
type MakeSubscriber = Box<dyn FnOnce(&Arc<Shared>) -> Arc<dyn SubscriptionResolver>>;
enum SubscriberMake {
    Factory(MakeSubscriber),
    Ready(Arc<dyn SubscriptionResolver>),
}
type InstallScalar = Box<dyn FnOnce(&Arc<Shared>, SchemaBuilder) -> SchemaBuilder>;
type InstallTypeResolver = Box<dyn FnOnce(&mut ResolverRegistry)>;

/// What a field registration is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    /// A field resolver (not allowed on root subscription fields).
    Resolver,
    /// The per-event step of a root subscription field
    /// ([`ServerBuilder::subscription_event`]).
    SubscriptionEvent,
    /// An async-list resolver ([`ServerBuilder::list_stream`]): on a list
    /// field that is not a root subscription field.
    ListStream,
}

struct FieldRegistration {
    target: Target,
    field: String,
    kind: FieldKind,
    make: Make,
}

/// A subscribe resolver registration.
struct SubscriberRegistration {
    target: Target,
    field: String,
    make: SubscriberMake,
}

enum EntityMake {
    Ready(Arc<dyn EntityResolver>),
    Factory(Box<dyn EntityFactory>),
}

impl EntityMake {
    fn loader(&self) -> Option<(LoaderLookup<'_>, LoaderType)> {
        match self {
            Self::Ready(_) => None,
            Self::Factory(f) => f.loader(),
        }
    }

    fn make(self, shared: &Arc<Shared>) -> Arc<dyn EntityResolver> {
        match self {
            Self::Ready(r) => r,
            Self::Factory(f) => f.make(shared),
        }
    }
}

struct EntityRegistration {
    type_name: String,
    make: EntityMake,
}

/// Creates an entity resolver once the error policy is known, and says
/// which dataloader it uses (a trait object, so the loader check costs no
/// field on registrations that use none).
trait EntityFactory {
    /// The dataloader the resolver looks up, and its type.
    fn loader(&self) -> Option<(LoaderLookup<'_>, LoaderType)>;
    fn make(self: Box<Self>, shared: &Arc<Shared>) -> Arc<dyn EntityResolver>;
}

/// An entity resolver that uses no dataloader.
struct PlainEntity<F>(F);

impl<F> EntityFactory for PlainEntity<F>
where
    F: FnOnce(&Arc<Shared>) -> Arc<dyn EntityResolver>,
{
    fn loader(&self) -> Option<(LoaderLookup<'_>, LoaderType)> {
        None
    }

    fn make(self: Box<Self>, shared: &Arc<Shared>) -> Arc<dyn EntityResolver> {
        (self.0)(shared)
    }
}

/// A dataloader-backed entity resolver ([`LoaderEntity`]).
struct LoaderEntityFactory<K, L, KF> {
    key: KF,
    name: Option<String>,
    _types: PhantomData<fn() -> (K, L)>,
}

impl<K, L, KF> EntityFactory for LoaderEntityFactory<K, L, KF>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
    L::Value: IntoResolveOutput,
    L::Error: Into<Error>,
    KF: Fn(&Representation) -> Option<K> + Send + Sync + 'static,
{
    fn loader(&self) -> Option<(LoaderLookup<'_>, LoaderType)> {
        let loader_type = LoaderType::of::<K, L>();
        let lookup = match &self.name {
            None => LoaderLookup::Type(loader_type),
            Some(name) => LoaderLookup::Named(name),
        };
        Some((lookup, loader_type))
    }

    fn make(self: Box<Self>, shared: &Arc<Shared>) -> Arc<dyn EntityResolver> {
        let Self { key, name, .. } = *self;
        Arc::new(LoaderEntity::<K, L, _> {
            key,
            name,
            shared: Arc::clone(shared),
            _types: PhantomData,
        })
    }
}

/// Wrapper so `#[derive(Default)]` on [`ServerBuilder`] defaults `max_depth`
/// to `Some(DEFAULT_MAX_DEPTH)` instead of `None`.
struct MaxDepthSetting(Option<usize>);

impl Default for MaxDepthSetting {
    fn default() -> Self {
        Self(Some(DEFAULT_MAX_DEPTH))
    }
}

/// How [`ServerBuilder`] configures the built-in [`DocumentCache`].
#[derive(Default)]
enum DocumentCacheSetting {
    /// Enabled with [`DocumentCacheConfig::default()`].
    #[default]
    Default,
    /// Disabled (`ServerBuilder::document_cache(None)`).
    Disabled,
    /// Enabled with an explicit [`DocumentCacheConfig`].
    Config(DocumentCacheConfig),
    /// Enabled using a caller-supplied shared [`DocumentCache`].
    Shared(Arc<DocumentCache>),
}

/// A schema source added to [`ServerBuilder`]: raw SDL text or an already
/// constructed [`ast::Document`] (for example from `artemis-code-first`).
enum SchemaInput {
    Sdl(SdlSource),
    Ast(ast::Document),
}

/// Builds a [`Server`]: load SDL, register resolvers and everything else
/// against type and field names, then [`build`](ServerBuilder::build),
/// which verifies every registration against the schema and fails with all
/// problems at once.
///
/// Registration calls are plain, explicit method calls taking type and
/// field names; `artemis-schema-first`, `artemis-code-first`, and
/// `artemis-codegenerator` generate the same calls.
#[derive(Default)]
#[must_use]
pub struct ServerBuilder {
    sources: Vec<SchemaInput>,
    read_errors: Vec<Diagnostic>,
    federation: FederationMode,
    requirements: ResolverRequirements,
    fields: Vec<FieldRegistration>,
    subscribers: Vec<SubscriberRegistration>,
    defaults: Vec<(Target, String)>,
    type_resolvers: Vec<(String, InstallTypeResolver)>,
    scalars: Vec<(String, InstallScalar)>,
    directives: Vec<(String, Arc<dyn DirectiveWiring>)>,
    entities: Vec<EntityRegistration>,
    loaders: Vec<LoaderFactory>,
    app: RequestData,
    app_types: Vec<(TypeId, &'static str)>,
    mappers: Vec<(&'static str, RegisteredMapper)>,
    expose_internal: bool,
    internal_hook: Option<Arc<InternalErrorHook>>,
    instrumentations: Vec<Arc<dyn Instrumentation>>,
    document_cache: DocumentCacheSetting,
    federated_tracing: Option<FederatedTracingOptions>,
    apq: Option<ApqConfig>,
    trusted_operations: Option<TrustedOperationsConfig>,
    persisted_operations: Option<Arc<PersistedOperations>>,
    max_depth: MaxDepthSetting,
    incremental_delivery: bool,
}

impl ServerBuilder {
    /// An empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    // ------------------------------------------------------------------
    // SDL
    // ------------------------------------------------------------------

    /// Add an SDL document. Call it several times for multi-file schemas;
    /// all documents are merged (types may be extended across documents).
    pub fn sdl(mut self, sdl: impl Into<String>) -> Self {
        self.sources.push(SchemaInput::Sdl(SdlSource {
            name: None,
            text: sdl.into(),
        }));
        self
    }

    /// Add an SDL document with a name used in diagnostics.
    pub fn sdl_named(mut self, name: impl Into<String>, sdl: impl Into<String>) -> Self {
        self.sources.push(SchemaInput::Sdl(SdlSource {
            name: Some(name.into()),
            text: sdl.into(),
        }));
        self
    }

    /// Add an already-constructed type-system [`ast::Document`] (for example
    /// from `artemis-code-first`). Documents added this way are merged with
    /// any SDL strings or files in registration order without printing and
    /// re-parsing.
    pub fn sdl_ast(mut self, doc: ast::Document) -> Self {
        self.sources.push(SchemaInput::Ast(doc));
        self
    }

    /// Add an SDL file, or every `.graphql` / `.graphqls` / `.gql` file
    /// under a directory (recursively, in path order). Read errors are
    /// reported by [`ServerBuilder::build`].
    pub fn sdl_file(mut self, path: impl AsRef<Path>) -> Self {
        let mut loaded = Vec::new();
        read_path(path.as_ref(), &mut loaded, &mut self.read_errors);
        self.sources
            .extend(loaded.into_iter().map(SchemaInput::Sdl));
        self
    }

    /// Add several SDL files or directories.
    pub fn sdl_files<P: AsRef<Path>>(mut self, paths: impl IntoIterator<Item = P>) -> Self {
        let mut loaded = Vec::new();
        for p in paths {
            read_path(p.as_ref(), &mut loaded, &mut self.read_errors);
        }
        self.sources
            .extend(loaded.into_iter().map(SchemaInput::Sdl));
        self
    }

    /// Apply a [`Registration`]: a function, a tuple of registrations, or a
    /// type generated by `artemis-schema-first`'s `#[resolvers]` — everything a
    /// module defines, in one call.
    ///
    /// ```
    /// # use artemis_server::{Server, ServerBuilder};
    /// fn greetings(builder: ServerBuilder) -> ServerBuilder {
    ///     builder.query("hello", |_ctx| Ok("Hello!"))
    /// }
    ///
    /// let server = Server::builder()
    ///     .sdl("type Query { hello: String! }")
    ///     .register(greetings)
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn register(self, registration: impl Registration) -> Self {
        registration.register(self)
    }

    /// Choose whether the schema is a federation subgraph (default:
    /// [`FederationMode::Auto`]).
    pub fn federation(mut self, mode: FederationMode) -> Self {
        self.federation = mode;
        self
    }

    /// Choose which fields must have resolvers (see
    /// [`ResolverRequirements`]).
    pub fn requirements(mut self, requirements: ResolverRequirements) -> Self {
        self.requirements = requirements;
        self
    }

    // ------------------------------------------------------------------
    // Field resolvers
    // ------------------------------------------------------------------

    fn push_field(self, target: Target, field: impl Into<String>, make: MakeResolver) -> Self {
        self.push_field_kind(target, field, FieldKind::Resolver, make)
    }

    fn push_field_kind(
        mut self,
        target: Target,
        field: impl Into<String>,
        kind: FieldKind,
        make: MakeResolver,
    ) -> Self {
        self.fields.push(FieldRegistration {
            target,
            field: field.into(),
            kind,
            make: Make::Field(make),
        });
        self
    }

    // ------------------------------------------------------------------
    // Incremental delivery
    // ------------------------------------------------------------------

    /// Enable incremental delivery: the schema defines `@defer` and
    /// `@stream`, and [`Server::execute_incremental`] (and
    /// [`Server::subscribe`], for queries and mutations) answers operations
    /// using them with a stream of payloads (see
    /// [`artemis_core::incremental`]). Off by default: the directives do not
    /// exist and validation rejects them. [`Server::execute`] always returns
    /// the complete, merged result.
    ///
    /// ```
    /// use artemis_server::{Request, Server};
    ///
    /// let server = Server::builder()
    ///     .sdl("type Query { fast: String! slow: String! }")
    ///     .incremental_delivery(true)
    ///     .query("fast", |_| Ok("now"))
    ///     .query("slow", |_| Ok("later"))
    ///     .build()
    ///     .unwrap();
    ///
    /// let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    /// rt.block_on(async {
    ///     let mut stream = server
    ///         .execute_incremental(Request::new("{ fast ... @defer { slow } }"))
    ///         .await
    ///         .unwrap();
    ///     assert_eq!(
    ///         stream.next().await.unwrap().to_json_string(),
    ///         r#"{"data":{"fast":"now"},"pending":[{"id":"0","path":[]}],"hasNext":true}"#
    ///     );
    ///     assert_eq!(
    ///         stream.next().await.unwrap().to_json_string(),
    ///         r#"{"incremental":[{"id":"0","data":{"slow":"later"}}],"completed":[{"id":"0"}],"hasNext":false}"#
    ///     );
    /// });
    /// ```
    pub fn incremental_delivery(mut self, enabled: bool) -> Self {
        self.incremental_delivery = enabled;
        self
    }

    fn push_list_stream(
        mut self,
        target: Target,
        field: impl Into<String>,
        make: MakeListStream,
    ) -> Self {
        self.fields.push(FieldRegistration {
            target,
            field: field.into(),
            kind: FieldKind::ListStream,
            make: Make::ListStream(make),
        });
        self
    }

    /// Register an async-list resolver for the list field
    /// `type_name.field_name`: it returns a stream of the list's items
    /// instead of the whole list (the graphql-js async iterable).
    ///
    /// With an active `@stream` on the field, the first `initialCount`
    /// items go in the initial result and every later item in its own
    /// payload as the stream produces it; the stream is dropped as soon as
    /// the client goes away or the list's place in the response disappears.
    /// Everywhere else the stream is collected into the list.
    ///
    /// Items are values ([`IntoResolveOutput`], including any
    /// [`crate::IntoValue`] or [`crate::WithLocal`]) or `Result<T, E>` with
    /// `E: Into<Error>`; an `Err` item ends the list with a field error at
    /// the list field, mapped and masked by the error policy. The stream is
    /// `'static`: take what it needs (a dataloader, application data) from
    /// the [`Ctx`] first. Counts as the field's resolver for
    /// [`ResolverRequirements`] and duplicate checks.
    ///
    /// ```
    /// use artemis_server::{Server, stream};
    ///
    /// let server = Server::builder()
    ///     .sdl("type Query { numbers(to: Int!): [Int!]! }")
    ///     .list_stream("Query", "numbers", |ctx| {
    ///         let to: i64 = ctx.arg("to")?;
    ///         Ok(stream::iter(1..=to))
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn list_stream<F, S>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<S, Error> + Send + Sync + 'static,
        S: Stream + Send + 'static,
        S::Item: IntoEvent,
    {
        self.push_list_stream(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(ListStreamFn {
                    f,
                    shared: Arc::clone(shared),
                    _stream: PhantomData,
                })
            }),
        )
    }

    /// Register an async-list resolver whose setup awaits (see
    /// [`list_stream`](Self::list_stream)).
    pub fn list_stream_async<F, Fut, S>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(Ctx<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<S, Error>> + Send + 'static,
        S: Stream + Send + 'static,
        S::Item: IntoEvent,
    {
        self.push_list_stream(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(ListStreamAsyncFn {
                    f,
                    shared: Arc::clone(shared),
                    _stream: PhantomData,
                })
            }),
        )
    }

    /// Register an [`AsyncStreamResolver`] for the list field
    /// `type_name.field_name` whose async setup may borrow `&self` and [`Ctx`].
    pub fn async_list_stream<R>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: R,
    ) -> Self
    where
        R: AsyncStreamResolver,
        <R::Stream as Stream>::Item: IntoEvent,
    {
        self.push_list_stream(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(BorrowingListStreamAsyncFn {
                    resolver,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register any `artemis-core` [`ListStreamResolver`] for the list
    /// field `type_name.field_name` (the escape hatch).
    pub fn list_stream_resolver(
        mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: impl ListStreamResolver + 'static,
    ) -> Self {
        self.fields.push(FieldRegistration {
            target: Target::Type(type_name.into()),
            field: field_name.into(),
            kind: FieldKind::ListStream,
            make: Make::ListStreamReady(Arc::new(resolver)),
        });
        self
    }

    /// Register a synchronous resolver for `type_name.field_name`.
    ///
    /// ```
    /// # use artemis_server::{Server, Value};
    /// let server = Server::builder()
    ///     .sdl("type Query { greeting(name: String!): String! }")
    ///     .resolver("Query", "greeting", |ctx| {
    ///         let name: String = ctx.arg("name")?;
    ///         Ok(format!("Hello, {name}!"))
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn resolver<F, T>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<T, Error> + Send + Sync + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_field(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(SyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register an async resolver for `type_name.field_name`. Take what the
    /// future needs from the [`Ctx`] (arguments, [`Ctx::data_arc`],
    /// [`Ctx::loader`]) before the `async move` block.
    pub fn resolver_async<F, Fut, T>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(Ctx<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_field(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(AsyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register an async resolver for `type_name.field_name` whose synchronous
    /// setup (reading arguments, data and loaders from [`Ctx`]) may fail
    /// before creating the future.
    ///
    /// Compared to [`resolver_async`](Self::resolver_async), `?` works
    /// directly in the setup closure so setup errors short-circuit without
    /// boxing a future and the returned future can be an `async fn` directly
    /// without an outer `async move` wrapper.
    pub fn try_resolver_async<F, Fut, T, E>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<Fut, Error> + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: IntoResolveOutput + 'static,
        E: Into<Error> + 'static,
    {
        self.push_field(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(TryAsyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register an [`AsyncResolver`] for `type_name.field_name` whose future
    /// may borrow `&self` and [`Ctx`].
    pub fn async_resolver<R>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: R,
    ) -> Self
    where
        R: AsyncResolver,
    {
        self.push_field(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(BorrowingAsyncFn {
                    resolver,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register a [`DetachedAsyncResolver`] for `type_name.field_name` whose
    /// future may borrow `&self` while staying on the executor's zero-clone
    /// detached fast path.
    pub fn detached_async_resolver<R>(
        self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: R,
    ) -> Self
    where
        R: DetachedAsyncResolver,
    {
        self.push_field(
            Target::Type(type_name.into()),
            field_name,
            Box::new(move |shared| {
                Arc::new(DetachedAsyncFn {
                    resolver,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register any `artemis-core` [`FieldResolver`] for
    /// `type_name.field_name` (the escape hatch for resolvers that borrow
    /// from the context across an await).
    pub fn field_resolver(
        mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: impl FieldResolver + 'static,
    ) -> Self {
        self.fields.push(FieldRegistration {
            target: Target::Type(type_name.into()),
            field: field_name.into(),
            kind: FieldKind::Resolver,
            make: Make::FieldReady(Arc::new(resolver)),
        });
        self
    }

    /// Register a synchronous resolver on the query root type (whatever it
    /// is named).
    pub fn query<F, T>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<T, Error> + Send + Sync + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.root_sync(OperationType::Query, field_name, f)
    }

    /// Register an async resolver on the query root type.
    pub fn query_async<F, Fut, T>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.root_async(OperationType::Query, field_name, f)
    }

    /// Register an async resolver on the query root type whose synchronous
    /// setup may fail before creating the future (see
    /// [`try_resolver_async`](Self::try_resolver_async)).
    ///
    /// ```
    /// # use artemis_server::{Error, Server};
    /// async fn double(n: i32) -> Result<i32, Error> {
    ///     Ok(n * 2)
    /// }
    ///
    /// let server = Server::builder()
    ///     .sdl("type Query { double(n: Int!): Int! }")
    ///     .try_query_async("double", |ctx| Ok(double(ctx.arg::<i32>("n")?)))
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn try_query_async<F, Fut, T, E>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<Fut, Error> + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: IntoResolveOutput + 'static,
        E: Into<Error> + 'static,
    {
        self.root_try_async(OperationType::Query, field_name, f)
    }

    /// Register a synchronous resolver on the mutation root type. Mutation
    /// root fields run one after another, in document order.
    pub fn mutation<F, T>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<T, Error> + Send + Sync + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.root_sync(OperationType::Mutation, field_name, f)
    }

    /// Register an async resolver on the mutation root type.
    pub fn mutation_async<F, Fut, T>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.root_async(OperationType::Mutation, field_name, f)
    }

    /// Register an async resolver on the mutation root type whose synchronous
    /// setup may fail before creating the future (see
    /// [`try_resolver_async`](Self::try_resolver_async)).
    pub fn try_mutation_async<F, Fut, T, E>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<Fut, Error> + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: IntoResolveOutput + 'static,
        E: Into<Error> + 'static,
    {
        self.root_try_async(OperationType::Mutation, field_name, f)
    }

    fn root_sync<F, T>(self, op: OperationType, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<T, Error> + Send + Sync + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_field(
            Target::Root(op),
            field_name,
            Box::new(move |shared| {
                Arc::new(SyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    fn root_async<F, Fut, T>(self, op: OperationType, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_field(
            Target::Root(op),
            field_name,
            Box::new(move |shared| {
                Arc::new(AsyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    fn root_try_async<F, Fut, T, E>(
        self,
        op: OperationType,
        field_name: impl Into<String>,
        f: F,
    ) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<Fut, Error> + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: IntoResolveOutput + 'static,
        E: Into<Error> + 'static,
    {
        self.push_field(
            Target::Root(op),
            field_name,
            Box::new(move |shared| {
                Arc::new(TryAsyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    // ------------------------------------------------------------------
    // Subscriptions
    // ------------------------------------------------------------------

    fn push_subscriber(
        mut self,
        target: Target,
        field: impl Into<String>,
        make: MakeSubscriber,
    ) -> Self {
        self.subscribers.push(SubscriberRegistration {
            target,
            field: field.into(),
            make: SubscriberMake::Factory(make),
        });
        self
    }

    /// Register the subscribe resolver of root subscription field
    /// `field_name`: it creates the field's source stream for each
    /// subscription (the graphql-java `DataFetcher` returning a
    /// `Publisher`). Every item the stream yields is one event: by default
    /// the event is the field's value, executed with the operation's
    /// selection set like a query result (register
    /// [`subscription_event`](Self::subscription_event) to map it first).
    ///
    /// The stream is any `Stream` whose items are values ([`IntoResolveOutput`],
    /// including any [`crate::IntoValue`] or [`crate::WithLocal`]) or
    /// `Result<T, E>` with `E: Into<Error>`: an `Err` item ends the
    /// subscription with one response carrying the (mapped) error. An `Err`
    /// from the closure is a request error: the subscription does not start.
    /// Errors in both places go through the server's error mapping and
    /// masking.
    ///
    /// The [`Ctx`] is the subscription's: arguments, application and request
    /// data, and a dataloader scope for loads made while subscribing. A
    /// loader taken from it may be moved into the returned stream: its loads
    /// are dispatched while the stream waits for its next event, and cached
    /// for the whole subscription. Each event is then executed with fresh
    /// dataloaders (see [`Server::subscribe`]): load per-event data in the
    /// selection's resolvers or in
    /// [`subscription_event`](Self::subscription_event). Errors reported
    /// through [`Ctx::report_error_at`] while subscribing are discarded when
    /// the closure returns a stream (a subscription either starts or fails
    /// with a request error; return `Err` to refuse it).
    ///
    /// Every root subscription field needs one of these (checked at startup
    /// unless [`ResolverRequirements::root_fields`] is turned off; without
    /// one a subscription to the field is a request error); a field resolver
    /// on a root subscription field is a startup error.
    ///
    /// ```
    /// use artemis_server::{Server, stream};
    ///
    /// let server = Server::builder()
    ///     .sdl("type Query { ok: Boolean } type Subscription { ticks(count: Int!): Int! }")
    ///     .query("ok", |_| Ok(true))
    ///     .subscription("ticks", |ctx| {
    ///         let count: i64 = ctx.arg("count")?;
    ///         Ok(stream::iter(0..count))
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn subscription<F, S>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<S, Error> + Send + Sync + 'static,
        S: Stream + Send + 'static,
        S::Item: IntoEvent,
    {
        self.push_subscriber(
            Target::Root(OperationType::Subscription),
            field_name,
            Box::new(move |shared| {
                Arc::new(SubscribeFn {
                    f,
                    shared: Arc::clone(shared),
                    _stream: PhantomData,
                })
            }),
        )
    }

    /// Register an async subscribe resolver for root subscription field
    /// `field_name` (a setup that awaits, such as connecting to a message
    /// broker). Take what the future needs from the [`Ctx`] before the
    /// `async move` block. See [`subscription`](Self::subscription).
    pub fn subscription_async<F, Fut, S>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<S, Error>> + Send + 'static,
        S: Stream + Send + 'static,
        S::Item: IntoEvent,
    {
        self.push_subscriber(
            Target::Root(OperationType::Subscription),
            field_name,
            Box::new(move |shared| {
                Arc::new(SubscribeAsyncFn {
                    f,
                    shared: Arc::clone(shared),
                    _stream: PhantomData,
                })
            }),
        )
    }

    /// Register an async subscribe resolver whose synchronous setup (reading
    /// arguments, data and loaders from [`Ctx`]) may fail before creating
    /// the future (see [`try_resolver_async`](Self::try_resolver_async)).
    pub fn try_subscription_async<F, Fut, S, E>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<Fut, Error> + Send + Sync + 'static,
        Fut: Future<Output = Result<S, E>> + Send + 'static,
        S: Stream + Send + 'static,
        S::Item: IntoEvent,
        E: Into<Error> + 'static,
    {
        self.push_subscriber(
            Target::Root(OperationType::Subscription),
            field_name,
            Box::new(move |shared| {
                Arc::new(TrySubscribeAsyncFn {
                    f,
                    shared: Arc::clone(shared),
                    _stream: PhantomData,
                })
            }),
        )
    }

    /// Register an [`AsyncStreamResolver`] for root subscription field
    /// `field_name` whose async setup may borrow `&self` and [`Ctx`].
    pub fn async_subscription<R>(self, field_name: impl Into<String>, resolver: R) -> Self
    where
        R: AsyncStreamResolver,
        <R::Stream as Stream>::Item: IntoEvent,
    {
        self.push_subscriber(
            Target::Root(OperationType::Subscription),
            field_name,
            Box::new(move |shared| {
                Arc::new(BorrowingSubscribeAsyncFn {
                    resolver,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register any `artemis-core` [`SubscriptionResolver`] for
    /// `type_name.field_name`, which must be a root subscription field (the
    /// escape hatch, like [`field_resolver`](Self::field_resolver)).
    pub fn subscription_resolver(
        mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: impl SubscriptionResolver + 'static,
    ) -> Self {
        self.subscribers.push(SubscriberRegistration {
            target: Target::Type(type_name.into()),
            field: field_name.into(),
            make: SubscriberMake::Ready(Arc::new(resolver)),
        });
        self
    }

    /// Register the optional per-event step of root subscription field
    /// `field_name`: it maps each source event (its [`Ctx::parent`]) to the
    /// field's value, with the field's arguments and the event's
    /// dataloaders. Errors are field errors of that event's response (the
    /// subscription goes on). Requires a subscribe resolver for the field
    /// ([`subscription`](Self::subscription)).
    ///
    /// ```
    /// use artemis_server::{Server, Value, stream};
    ///
    /// let server = Server::builder()
    ///     .sdl("type Query { ok: Boolean } type Subscription { greetings: String! }")
    ///     .query("ok", |_| Ok(true))
    ///     .subscription("greetings", |_| Ok(stream::iter(["Ada", "Grace"])))
    ///     .subscription_event("greetings", |ctx| {
    ///         let name = ctx.parent().as_str().unwrap_or_default();
    ///         Ok(format!("Hello, {name}!"))
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn subscription_event<F, T>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Result<T, Error> + Send + Sync + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_field_kind(
            Target::Root(OperationType::Subscription),
            field_name,
            FieldKind::SubscriptionEvent,
            Box::new(move |shared| {
                Arc::new(SyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register an async per-event step for root subscription field
    /// `field_name` (see [`subscription_event`](Self::subscription_event)).
    pub fn subscription_event_async<F, Fut, T>(self, field_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Ctx<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_field_kind(
            Target::Root(OperationType::Subscription),
            field_name,
            FieldKind::SubscriptionEvent,
            Box::new(move |shared| {
                Arc::new(AsyncFn {
                    f,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Register an [`AsyncResolver`] as the per-event step for root
    /// subscription field `field_name` whose future may borrow `&self` and
    /// [`Ctx`].
    pub fn async_subscription_event<R>(self, field_name: impl Into<String>, resolver: R) -> Self
    where
        R: AsyncResolver,
    {
        self.push_field_kind(
            Target::Root(OperationType::Subscription),
            field_name,
            FieldKind::SubscriptionEvent,
            Box::new(move |shared| {
                Arc::new(BorrowingAsyncFn {
                    resolver,
                    shared: Arc::clone(shared),
                })
            }),
        )
    }

    /// Declare that `type_name.field_name` is served by the default
    /// property resolver, satisfying [`ResolverRequirements`] for it.
    pub fn default_resolver(
        mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
    ) -> Self {
        self.defaults
            .push((Target::Type(type_name.into()), field_name.into()));
        self
    }

    /// Register a [`TypeResolver`] for an interface or union. Without one,
    /// the concrete type is read from the value's `__typename` field.
    pub fn type_resolver(
        mut self,
        abstract_type: impl Into<String>,
        resolver: impl TypeResolver + 'static,
    ) -> Self {
        let name = abstract_type.into();
        let registered = name.clone();
        self.type_resolvers.push((
            name,
            Box::new(move |registry: &mut ResolverRegistry| {
                registry.register_type_resolver(registered, resolver);
            }),
        ));
        self
    }

    /// Register a closure `(value, abstract_type, request_data) ->
    /// Option<concrete type name>` as a type resolver.
    pub fn type_resolver_fn<F>(self, abstract_type: impl Into<String>, f: F) -> Self
    where
        F: Fn(&Value, &str, &RequestData) -> Option<String> + Send + Sync + 'static,
    {
        self.type_resolver(abstract_type, FnTypeResolver(f))
    }

    // ------------------------------------------------------------------
    // Scalars and directives
    // ------------------------------------------------------------------

    /// Register the implementation of custom scalar `name`.
    pub fn scalar(
        mut self,
        name: impl Into<String>,
        coercer: impl ScalarCoercer + 'static,
    ) -> Self {
        let name = name.into();
        let registered = name.clone();
        self.scalars.push((
            name,
            Box::new(move |_, builder: SchemaBuilder| builder.scalar_coercer(registered, coercer)),
        ));
        self
    }

    /// Register custom scalar `name` from two closures: `serialize` turns
    /// a resolver's value into the wire value; `parse` validates and
    /// converts client input. Return [`Error::new`] for invalid input — the
    /// message reaches the client.
    pub fn scalar_fn<S, P>(mut self, name: impl Into<String>, serialize: S, parse: P) -> Self
    where
        S: Fn(&Value) -> Result<Value, Error> + Send + Sync + 'static,
        P: Fn(&Value) -> Result<Value, Error> + Send + Sync + 'static,
    {
        let name = name.into();
        let registered = name.clone();
        self.scalars.push((
            name,
            Box::new(move |shared, builder: SchemaBuilder| {
                builder.scalar_coercer(
                    registered,
                    FnScalar {
                        serialize,
                        parse,
                        shared: Arc::clone(shared),
                    },
                )
            }),
        ));
        self
    }

    /// Register a [`DirectiveWiring`] for schema directive `@name` (without
    /// the `@`). The directive must be declared in the SDL.
    pub fn directive(mut self, name: impl Into<String>, wiring: impl DirectiveWiring) -> Self {
        self.directives.push((name.into(), Arc::new(wiring)));
        self
    }

    // ------------------------------------------------------------------
    // Federation entities
    // ------------------------------------------------------------------

    fn push_entity(mut self, type_name: impl Into<String>, make: Box<dyn EntityFactory>) -> Self {
        self.entities.push(EntityRegistration {
            type_name: type_name.into(),
            make: EntityMake::Factory(make),
        });
        self
    }

    fn push_plain_entity(
        self,
        type_name: impl Into<String>,
        make: impl FnOnce(&Arc<Shared>) -> Arc<dyn EntityResolver> + 'static,
    ) -> Self {
        self.push_entity(type_name, Box::new(PlainEntity(make)))
    }

    /// Register any `artemis-federation` [`EntityResolver`] for entity
    /// type `type_name`; it receives every representation of the type in a
    /// request as one batch.
    pub fn entity(
        mut self,
        type_name: impl Into<String>,
        resolver: impl EntityResolver + 'static,
    ) -> Self {
        self.entities.push(EntityRegistration {
            type_name: type_name.into(),
            make: EntityMake::Ready(Arc::new(resolver)),
        });
        self
    }

    /// Register a synchronous per-representation entity resolver. Return
    /// `Ok(Value::Null)` (or `Ok(None)`) for an entity that does not exist.
    pub fn entity_fn<F, T>(self, type_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(EntityCtx<'_>, Representation) -> Result<T, Error> + Send + Sync + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_plain_entity(type_name, move |shared| {
            Arc::new(EntityFn {
                f,
                shared: Arc::clone(shared),
            })
        })
    }

    /// Register an async per-representation entity resolver. The futures of
    /// one batch run concurrently, so dataloader loads they make are
    /// dispatched together. Take what the future needs from the
    /// [`EntityCtx`] before the `async move` block.
    ///
    /// ```
    /// # use artemis_server::{Server, Value};
    /// let server = Server::builder()
    ///     .sdl(r#"
    ///         extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
    ///         type Query { ping: Boolean }
    ///         type User @key(fields: "id") { id: ID! name: String! }
    ///     "#)
    ///     .query("ping", |_ctx| Ok(true))
    ///     .entity_fn_async("User", |_ctx, rep| {
    ///         let id = rep.get("id").and_then(Value::as_str).map(str::to_owned);
    ///         async move {
    ///             Ok(id.map(|id| Value::object([("id", Value::from(id.as_str())), ("name", Value::from("Ada"))])))
    ///         }
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn entity_fn_async<F, Fut, T>(self, type_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(EntityCtx<'_>, Representation) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
        T: IntoResolveOutput + Send + 'static,
    {
        self.push_plain_entity(type_name, move |shared| {
            Arc::new(EntityAsyncFn {
                f,
                shared: Arc::clone(shared),
            })
        })
    }

    /// Register an async per-representation entity resolver whose synchronous
    /// setup (reading key fields, data and loaders from [`EntityCtx`] /
    /// [`Representation`]) may fail before creating the future. Setup errors
    /// resolve immediately without boxing a future, while valid
    /// representations still run concurrently in one batch wave.
    pub fn try_entity_fn_async<F, Fut, T, E>(self, type_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(EntityCtx<'_>, Representation) -> Result<Fut, Error> + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: IntoResolveOutput + Send + 'static,
        E: Into<Error> + 'static,
    {
        self.push_plain_entity(type_name, move |shared| {
            Arc::new(EntityTryAsyncFn {
                f,
                shared: Arc::clone(shared),
            })
        })
    }

    /// Register an [`AsyncEntityResolver`] for entity `type_name` whose
    /// per-representation futures may borrow `&self` and [`EntityCtx`].
    pub fn async_entity<R>(self, type_name: impl Into<String>, resolver: R) -> Self
    where
        R: AsyncEntityResolver,
    {
        self.push_plain_entity(type_name, move |shared| {
            Arc::new(BorrowingEntityAsyncFn {
                resolver,
                shared: Arc::clone(shared),
            })
        })
    }

    /// Register an async batch entity resolver: one call per request with
    /// every representation of the type, returning one result per
    /// representation in the same order.
    pub fn entity_batch<F, Fut, T>(self, type_name: impl Into<String>, f: F) -> Self
    where
        F: Fn(EntityCtx<'_>, Vec<Representation>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<Result<T, Error>>, Error>> + Send + 'static,
        T: IntoResolveOutput + 'static,
    {
        self.push_plain_entity(type_name, move |shared| {
            Arc::new(EntityBatchFn {
                f,
                shared: Arc::clone(shared),
            })
        })
    }

    /// Back entity type `type_name` with this request's `DataLoader<K, L>`
    /// (which must be registered with [`ServerBuilder::loader`]): `key`
    /// projects a representation to a loader key, the batch goes through
    /// one `load_many`, and keys the loader does not return resolve to
    /// `null`. A representation `key` returns `None` for fails with
    /// `BAD_USER_INPUT`.
    ///
    /// ```ignore
    /// builder.entity_loader::<String, ProductLoader>("Product", |rep| {
    ///     rep.get("id").and_then(Value::as_str).map(str::to_owned)
    /// })
    /// ```
    pub fn entity_loader<K, L>(
        self,
        type_name: impl Into<String>,
        key: impl Fn(&Representation) -> Option<K> + Send + Sync + 'static,
    ) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
        L::Value: IntoResolveOutput,
        L::Error: Into<Error>,
    {
        self.push_entity(
            type_name,
            Box::new(LoaderEntityFactory::<K, L, _> {
                key,
                name: None,
                _types: PhantomData,
            }),
        )
    }

    /// Like [`ServerBuilder::entity_loader`], with the loader registered
    /// under `loader_name`.
    pub fn entity_loader_named<K, L>(
        self,
        type_name: impl Into<String>,
        loader_name: impl Into<String>,
        key: impl Fn(&Representation) -> Option<K> + Send + Sync + 'static,
    ) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
        L::Value: IntoResolveOutput,
        L::Error: Into<Error>,
    {
        self.push_entity(
            type_name,
            Box::new(LoaderEntityFactory::<K, L, _> {
                key,
                name: Some(loader_name.into()),
                _types: PhantomData,
            }),
        )
    }

    /// Resolve entity type `type_name` to its representation itself: for
    /// entities whose fields all come from the representation or from field
    /// resolvers on the type (which receive the representation as parent).
    pub fn entity_from_representation(mut self, type_name: impl Into<String>) -> Self {
        static REP_RESOLVER: OnceLock<Arc<dyn EntityResolver>> = OnceLock::new();
        let resolver = REP_RESOLVER.get_or_init(|| Arc::new(RepresentationEntityResolver));
        self.entities.push(EntityRegistration {
            type_name: type_name.into(),
            make: EntityMake::Ready(Arc::clone(resolver)),
        });
        self
    }

    // ------------------------------------------------------------------
    // Dataloaders
    // ------------------------------------------------------------------

    /// Register a dataloader: `factory` runs once per request and its
    /// loader is reached with [`Ctx::loader::<K, L>`](Ctx::loader). Batches
    /// are dispatched by the executor whenever the current level of
    /// resolvers has yielded, never by a timer.
    pub fn loader<K, L, F>(self, factory: F) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
        F: Fn() -> DataLoader<K, L> + Send + Sync + 'static,
    {
        self.loader_with_context(move |_| factory())
    }

    /// Register a dataloader whose factory sees the request's data (for
    /// loaders scoped to the caller, e.g. per tenant or per user).
    pub fn loader_with_context<K, L, F>(mut self, factory: F) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
        F: Fn(&RequestData) -> DataLoader<K, L> + Send + Sync + 'static,
    {
        self.loaders.push(LoaderFactory::typed(factory));
        self
    }

    /// Register a dataloader under `name` (for several loaders of the same
    /// type), reached with [`Ctx::loader_named`].
    pub fn loader_named<K, L, F>(mut self, name: impl Into<String>, factory: F) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
        F: Fn() -> DataLoader<K, L> + Send + Sync + 'static,
    {
        self.loaders
            .push(LoaderFactory::named(name.into(), move |_: &RequestData| {
                factory()
            }));
        self
    }

    /// Register a cloneable [`BatchLoader`] with the default
    /// [`LoaderConfig`]: each request gets `DataLoader::new(loader.clone())`.
    pub fn batch_loader<K, L>(self, loader: L) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + Clone + 'static,
    {
        self.loader(move || DataLoader::new(loader.clone()))
    }

    /// Register a cloneable [`BatchLoader`] with `config`.
    pub fn batch_loader_with_config<K, L>(self, loader: L, config: LoaderConfig) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + Clone + 'static,
    {
        self.loader(move || DataLoader::with_config(loader.clone(), config.clone()))
    }

    // ------------------------------------------------------------------
    // Application data and errors
    // ------------------------------------------------------------------

    /// Register an application-level value shared by every request,
    /// reached with [`Ctx::data`] / [`Ctx::data_arc`].
    pub fn app_data<T: Send + Sync + 'static>(self, value: T) -> Self {
        self.app_data_arc(Arc::new(value))
    }

    /// Register an already shared application-level value. It is looked
    /// up as `T` (`ctx.data::<T>()`), not as `Arc<T>`.
    pub fn app_data_arc<T: Send + Sync + 'static>(mut self, value: Arc<T>) -> Self {
        self.app_types.push((TypeId::of::<T>(), type_name::<T>()));
        self.app.insert_arc(value);
        self
    }

    /// Map error type `E` (anywhere in a returned error's source chain)
    /// with its [`ToFieldError`] implementation.
    pub fn map_error<E: ToFieldError>(self) -> Self {
        self.error_mapper(|e: &E| e.to_field_error())
    }

    /// Map error type `E` with `f` (for error types you do not own).
    pub fn error_mapper<E, F>(mut self, f: F) -> Self
    where
        E: StdError + 'static,
        F: Fn(&E) -> artemis_core::FieldError + Send + Sync + 'static,
    {
        self.mappers.push((type_name::<E>(), mapper_for(f)));
        self
    }

    /// Send internal error messages to clients instead of the generic
    /// `"Internal server error"` (default `false`; enable in development).
    pub fn expose_internal_errors(mut self, expose: bool) -> Self {
        self.expose_internal = expose;
        self
    }

    /// Called with every internal error no mapper claimed (e.g. to log it).
    pub fn on_internal_error(
        mut self,
        hook: impl Fn(&(dyn StdError + 'static)) + Send + Sync + 'static,
    ) -> Self {
        self.internal_hook = Some(Arc::new(hook));
        self
    }

    /// Add an `artemis-core` [`Instrumentation`] to every request.
    pub fn instrumentation(mut self, instrumentation: impl Instrumentation + 'static) -> Self {
        self.instrumentations.push(Arc::new(instrumentation));
        self
    }

    /// Set the maximum allowed selection-set nesting depth enforced on every
    /// request (default `Some(DEFAULT_MAX_DEPTH)`), or `None` to disable the
    /// built-in depth guard.
    ///
    /// This limit is enforced before execution without installing any
    /// [`Instrumentation`], so a server with no instrumentations keeps its
    /// zero-overhead execution fast path. If a
    /// [`MaxDepthInstrumentation`](artemis_core::MaxDepthInstrumentation) is
    /// also installed, both limits are enforced (the stricter limit wins); to
    /// allow queries deeper than [`DEFAULT_MAX_DEPTH`], raise or disable
    /// `max_depth` as well.
    pub fn max_depth(mut self, max_depth: Option<usize>) -> Self {
        self.max_depth = MaxDepthSetting(max_depth);
        self
    }

    /// Add a shared `artemis-core` [`Instrumentation`] to every request.
    pub fn instrumentation_arc(mut self, instrumentation: Arc<dyn Instrumentation>) -> Self {
        self.instrumentations.push(instrumentation);
        self
    }

    /// Configure or disable the built-in parse & validation [`DocumentCache`]
    /// (enabled by default with [`DocumentCacheConfig::default()`]).
    ///
    /// Pass `Some(config)` to customize the cache's memory bounds, or `None` to
    /// turn caching off completely (giving an uninstrumented server zero cache
    /// overhead).
    ///
    /// When enabled, the cache is installed as the outermost parse/validation
    /// instrumentation so inner document-only validators (such as
    /// [`artemis_core::MaxDepthInstrumentation`] and
    /// [`artemis_core::MaxComplexityInstrumentation`]) run before a document is
    /// stored and are skipped on a hit, while per-request validation hooks
    /// ([`artemis_core::ValidationCacheability::PerRequest`], the default for
    /// custom instrumentations) and [`ServerBuilder::max_depth`] still run on
    /// every hit.
    pub fn document_cache(mut self, config: Option<DocumentCacheConfig>) -> Self {
        self.document_cache = match config {
            Some(cfg) => DocumentCacheSetting::Config(cfg),
            None => DocumentCacheSetting::Disabled,
        };
        self
    }

    /// Use a pre-created shared [`DocumentCache`] for this server (replaces the
    /// default cache).
    ///
    /// Useful when sharing the cache handle with another extension (such as
    /// persisted operations / APQ pre-populating entries via
    /// [`DocumentCache::insert_by_sha256`]) or inspecting
    /// [`DocumentCache::stats`]. Do not share one `DocumentCache` across
    /// servers with different schemas.
    pub fn document_cache_arc(mut self, cache: Arc<DocumentCache>) -> Self {
        self.document_cache = DocumentCacheSetting::Shared(cache);
        self
    }

    /// Enable or disable Apollo federated inline tracing (`ftv1`, default
    /// `false`).
    ///
    /// When enabled, requests carrying [`artemis_federation::FederatedTraceRequest::Ftv1`]
    /// in their request context return a base64-encoded protobuf `Trace` in
    /// `extensions.ftv1`. `artemis-axum`'s `GraphQL` service automatically
    /// translates the `apollo-federation-include-trace: ftv1` HTTP header into
    /// that context value whenever federated tracing is enabled here. Requests
    /// without it skip tracing with zero allocation and zero per-field work.
    pub fn federated_tracing(mut self, enabled: bool) -> Self {
        self.federated_tracing = enabled.then(FederatedTracingOptions::default);
        self
    }

    /// Enable Apollo federated inline tracing (`ftv1`) with custom
    /// [`FederatedTracingOptions`] (for example error masking or a custom
    /// activation predicate).
    pub fn federated_tracing_options(mut self, options: FederatedTracingOptions) -> Self {
        self.federated_tracing = Some(options);
        self
    }

    /// Enable Automatic Persisted Queries (APQ), off by default.
    ///
    /// Clients speak the Apollo APQ v1 protocol
    /// (`extensions.persistedQuery = { version: 1, sha256Hash }`). Registrations
    /// are admitted only after SHA-256 verification, full validation, and the
    /// built-in `max_depth` guard succeed, and are stored in a bounded
    /// [`DocumentCache`] (dedicated by default, or shared via
    /// [`ApqConfig::with_shared_cache`]).
    ///
    /// Cannot be combined with strict allow-list mode
    /// ([`TrustedOperationsConfig::allow_list`]): doing so is reported by
    /// [`ServerBuilder::build`].
    pub fn automatic_persisted_queries(mut self, config: ApqConfig) -> Self {
        self.apq = Some(config);
        self
    }

    /// Enable a trusted persisted operation store (with allow-list mode on by
    /// default via [`TrustedOperationsConfig::allow_list`], or permissive via
    /// [`TrustedOperationsConfig::permissive`]), off by default.
    ///
    /// Trusted operations are resolved by ID from `extensions.persistedQuery`
    /// or GraphQL-over-HTTP Appendix A `documentId` and are never evicted by
    /// client traffic.
    pub fn trusted_operations(mut self, config: TrustedOperationsConfig) -> Self {
        self.trusted_operations = Some(config);
        self
    }

    /// Install a pre-created shared [`PersistedOperations`] instance (for
    /// example [`PersistedOperations::apq_not_supported`] or a handle shared
    /// to inspect [`PersistedOperations::apq_cache`] statistics).
    ///
    /// Do not combine with [`ServerBuilder::automatic_persisted_queries`] or
    /// [`ServerBuilder::trusted_operations`], and do not share one instance
    /// across servers with different schemas.
    pub fn persisted_operations(mut self, persisted: Arc<PersistedOperations>) -> Self {
        self.persisted_operations = Some(persisted);
        self
    }

    // ------------------------------------------------------------------
    // Build
    // ------------------------------------------------------------------

    /// Build the schema, verify every registration against it, and return
    /// the [`Server`] — or a [`BuildError`] listing every problem found.
    #[allow(clippy::too_many_lines)]
    pub fn build(self) -> Result<Server, BuildError> {
        let every_source_read = self.read_errors.is_empty();
        let mut diags = self.read_errors;
        if self.sources.is_empty() && diags.is_empty() {
            diags.push(Diagnostic::new(
                DiagnosticCode::NoSchema,
                "no SDL was added (use ServerBuilder::sdl or ServerBuilder::sdl_file)",
            ));
        }

        // 1. Parse every SDL source (AST sources pass through directly); report every syntax error.
        let mut docs = Vec::with_capacity(self.sources.len());
        let mut syntax_ok = true;
        for (idx, src) in self.sources.into_iter().enumerate() {
            match src {
                SchemaInput::Ast(doc) => docs.push(doc),
                SchemaInput::Sdl(src) => match ast::parse_type_system(&src.text).into_result() {
                    Ok(doc) => docs.push(doc),
                    Err(errors) => {
                        syntax_ok = false;
                        let name = src.name.unwrap_or_else(|| format!("sdl #{}", idx + 1));
                        for e in errors {
                            diags.push(
                                Diagnostic::new(
                                    DiagnosticCode::SdlSyntax,
                                    format!(
                                        "{} ({}:{})",
                                        e.message, e.location.line, e.location.column
                                    ),
                                )
                                .at(name.clone()),
                            );
                        }
                    }
                },
            }
        }
        // The build's state is one `Stage` (see `lifecycle.rs` and
        // `spec/Build.tla`): it decides which checks can run. A source that
        // did not load or parse leaves the schema `Incomplete`, and checking
        // registrations against the rest would only produce noise.
        let complete = every_source_read && syntax_ok && !docs.is_empty();
        let index = SchemaIndex::new(&docs);
        let detection = match (index.federation_detected, complete) {
            (true, _) => Detection::Detected,
            (false, true) => Detection::NotDetected,
            (false, false) => Detection::Unknown,
        };
        let federation = decide_federation(self.federation, detection);
        let mut stage = advance(
            Stage::Loading,
            if complete {
                BuildEvent::SourcesParsed {
                    federated: federation == Federation::On,
                }
            } else {
                BuildEvent::SourcesIncomplete(federation)
            },
        );

        // 2. Federation transform.
        // The transform consumes the documents: a subgraph that transforms
        // is built from its result, and one that does not builds nothing.
        let transformed: Option<TransformedSubgraph> = if stage == Stage::Subgraph {
            match transform(std::mem::take(&mut docs)) {
                Ok(t) => {
                    stage = advance(stage, BuildEvent::TransformSucceeded);
                    Some(t)
                }
                Err(e) => {
                    stage = advance(stage, BuildEvent::TransformFailed);
                    push_federation_diags(&mut diags, e);
                    None
                }
            }
        } else {
            None
        };
        let federated = stage.federation() == Federation::On;
        let schema_known = stage.index_complete();

        // 3. Verify registrations.
        let mut v = Verifier {
            index: &index,
            known: schema_known,
            federated,
            metadata: transformed
                .as_ref()
                .map(|t| &t.metadata)
                .filter(|_| stage.entities_known()),
            diags: &mut diags,
        };

        // Registrations are checked by reference against borrowed names, so
        // verifying them allocates nothing unless a diagnostic is reported;
        // the ones that pass are moved out below.
        let mut keep = Vec::with_capacity(self.fields.len());
        let mut seen: FastHashMap<(&str, &str), bool> =
            FastHashMap::with_capacity_and_hasher(self.fields.len(), FnvBuildHasher);
        for reg in &self.fields {
            let Some(type_name) = v.resolve_target(&reg.target, &reg.field) else {
                keep.push(false);
                continue;
            };
            let first = match seen.entry((type_name, reg.field.as_str())) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(false);
                    true
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    if !*e.get() {
                        *e.get_mut() = true;
                        v.diags.push(
                            Diagnostic::new(
                                DiagnosticCode::DuplicateResolver,
                                "more than one resolver is registered for this field; register exactly one",
                            )
                            .at(format!("{type_name}.{}", reg.field)),
                        );
                    }
                    false
                }
            };
            keep.push(
                first
                    && v.check_field(type_name, &reg.field)
                    && v.check_field_kind(type_name, &reg.field, reg.kind)
                    && (reg.kind != FieldKind::ListStream || v.check_list(type_name, &reg.field)),
            );
        }

        // Subscribe resolvers: on root subscription fields only, one each.
        let mut keep_subscribers = Vec::with_capacity(self.subscribers.len());
        let mut subscribed: FastHashMap<(&str, &str), bool> =
            FastHashMap::with_capacity_and_hasher(self.subscribers.len(), FnvBuildHasher);
        for reg in &self.subscribers {
            let Some(type_name) = v.resolve_target(&reg.target, &reg.field) else {
                keep_subscribers.push(false);
                continue;
            };
            let first = match subscribed.entry((type_name, reg.field.as_str())) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(false);
                    true
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    if !*e.get() {
                        *e.get_mut() = true;
                        v.diags.push(
                            Diagnostic::new(
                                DiagnosticCode::DuplicateResolver,
                                "more than one subscribe resolver is registered for this field; register \
                                 exactly one",
                            )
                            .at(format!("{type_name}.{}", reg.field)),
                        );
                    }
                    false
                }
            };
            keep_subscribers.push(
                first
                    && v.check_field(type_name, &reg.field)
                    && v.check_subscription_root(type_name, &reg.field),
            );
        }
        // An event resolver needs the field's subscribe resolver.
        if schema_known {
            for (reg, kept) in self.fields.iter().zip(&keep) {
                if !*kept || reg.kind != FieldKind::SubscriptionEvent {
                    continue;
                }
                let Some(type_name) = index.root(OperationType::Subscription) else {
                    continue;
                };
                if !subscribed.contains_key(&(type_name, reg.field.as_str())) {
                    v.diags.push(
                        Diagnostic::new(
                            DiagnosticCode::MissingSubscribeResolver,
                            "an event resolver is registered but no subscribe resolver creates \
                             the field's source stream (register one with \
                             ServerBuilder::subscription)",
                        )
                        .at(format!("{type_name}.{}", reg.field)),
                    );
                }
            }
        }

        let mut defaulted: FastHashSet<(&str, &str)> =
            FastHashSet::with_capacity_and_hasher(self.defaults.len(), FnvBuildHasher);
        for (target, field) in &self.defaults {
            let Some(type_name) = v.resolve_target(target, field) else {
                continue;
            };
            if seen.contains_key(&(type_name, field.as_str())) {
                v.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::DuplicateResolver,
                        "the field has a resolver and is also declared as served by the default \
                         property resolver",
                    )
                    .at(format!("{type_name}.{field}")),
                );
                continue;
            }
            if v.check_field(type_name, field)
                && v.check_field_kind(type_name, field, FieldKind::Resolver)
            {
                defaulted.insert((type_name, field.as_str()));
            }
        }
        if schema_known {
            let has_resolver = |t: &str, f: &str| seen.contains_key(&(t, f));
            let has_subscriber = |t: &str, f: &str| subscribed.contains_key(&(t, f));
            v.check_required(
                self.requirements,
                &has_resolver,
                &has_subscriber,
                &defaulted,
            );
        }
        drop(defaulted);
        drop(seen);
        drop(subscribed);

        let mut keep_type_resolvers = Vec::with_capacity(self.type_resolvers.len());
        if !self.type_resolvers.is_empty() {
            let mut seen_type_resolvers: FastHashSet<&str> =
                FastHashSet::with_capacity_and_hasher(self.type_resolvers.len(), FnvBuildHasher);
            for (name, _) in &self.type_resolvers {
                if !seen_type_resolvers.insert(name.as_str()) {
                    v.diags.push(
                        Diagnostic::new(
                            DiagnosticCode::DuplicateTypeResolver,
                            "more than one type resolver is registered for this type",
                        )
                        .at(name.clone()),
                    );
                    keep_type_resolvers.push(false);
                    continue;
                }
                keep_type_resolvers.push(v.check_abstract(name));
            }
        }

        let mut keep_scalars = Vec::with_capacity(self.scalars.len());
        {
            let mut seen_scalars: FastHashSet<&str> =
                FastHashSet::with_capacity_and_hasher(self.scalars.len(), FnvBuildHasher);
            for (name, _) in &self.scalars {
                if !seen_scalars.insert(name.as_str()) {
                    v.diags.push(
                        Diagnostic::new(
                            DiagnosticCode::DuplicateScalar,
                            "more than one implementation is registered for this scalar",
                        )
                        .at(name.clone()),
                    );
                    keep_scalars.push(false);
                    continue;
                }
                keep_scalars.push(v.check_scalar(name));
            }
            if schema_known && self.requirements.scalar_coercers {
                v.check_scalars_implemented(&seen_scalars);
            }
        }

        if !self.loaders.is_empty() {
            let mut seen_loaders: FastHashSet<&LoaderKey> =
                FastHashSet::with_capacity_and_hasher(self.loaders.len(), FnvBuildHasher);
            for factory in &self.loaders {
                if !seen_loaders.insert(&factory.key) {
                    v.diags.push(Diagnostic::new(
                        DiagnosticCode::DuplicateLoader,
                        format!("dataloader {} is registered more than once", factory.key),
                    ));
                }
            }
        }

        let mut keep_entities = Vec::with_capacity(self.entities.len());
        // Entity registrations without federation fail whatever the schema
        // contains; with `Federation::Unknown` (an incomplete schema in
        // `Auto` mode) only their schema-independent checks run.
        if stage.federation() == Federation::Off && !self.entities.is_empty() {
            let names: Vec<_> = self.entities.iter().map(|e| e.type_name.as_str()).collect();
            v.diags.push(Diagnostic::new(
                DiagnosticCode::FederationDisabled,
                format!(
                    "entity resolvers are registered ({}) but the schema is not a federation \
                     subgraph (link the federation spec with @link, or use FederationMode::Enabled)",
                    names.join(", ")
                ),
            ));
        } else {
            let mut seen_entities: FastHashSet<&str> =
                FastHashSet::with_capacity_and_hasher(self.entities.len(), FnvBuildHasher);
            for reg in &self.entities {
                if !seen_entities.insert(reg.type_name.as_str()) {
                    v.diags.push(
                        Diagnostic::new(
                            DiagnosticCode::DuplicateEntityResolver,
                            "more than one entity resolver is registered for this type",
                        )
                        .at(reg.type_name.clone()),
                    );
                    keep_entities.push(false);
                    continue;
                }
                if let Some((lookup, needed)) = reg.make.loader() {
                    let registered = self.loaders.iter().find(|f| lookup.matches(&f.key));
                    let problem = match registered.map(LoaderFactory::loader_type) {
                        None => Some(format!(
                            "the entity resolver uses dataloader {lookup}, which is not \
                             registered (register it with ServerBuilder::loader)"
                        )),
                        // Only a named loader can have other types: a typed
                        // key is its type.
                        Some(registered) if registered != needed => Some(format!(
                            "the entity resolver uses dataloader {lookup} of type `{}`, but \
                             the loader registered under that name has type `{}`",
                            needed.name, registered.name
                        )),
                        Some(_) => None,
                    };
                    if let Some(message) = problem {
                        v.diags.push(
                            Diagnostic::new(DiagnosticCode::MissingLoader, message)
                                .at(reg.type_name.clone()),
                        );
                    }
                }
                keep_entities.push(v.check_entity(&reg.type_name));
            }
            if self.requirements.entity_resolvers {
                v.check_entities_resolved(&seen_entities);
            }
        }

        let mut keep_wirings = Vec::with_capacity(self.directives.len());
        if !self.directives.is_empty() {
            let mut seen_wirings: FastHashSet<&str> =
                FastHashSet::with_capacity_and_hasher(self.directives.len(), FnvBuildHasher);
            for (name, _) in &self.directives {
                if seen_wirings.insert(name.as_str()) {
                    keep_wirings.push(true);
                } else {
                    keep_wirings.push(false);
                    v.diags.push(
                        Diagnostic::new(
                            DiagnosticCode::DuplicateDirectiveWiring,
                            "more than one wiring is registered for this directive",
                        )
                        .at(format!("@{name}")),
                    );
                }
            }
        }

        if !self.app_types.is_empty() {
            let mut seen_app: FastHashSet<TypeId> =
                FastHashSet::with_capacity_and_hasher(self.app_types.len(), FnvBuildHasher);
            for (id, name) in &self.app_types {
                if !seen_app.insert(*id) {
                    v.diags.push(Diagnostic::new(
                        DiagnosticCode::DuplicateAppData,
                        format!("application data of type `{name}` is registered more than once"),
                    ));
                }
            }
        }
        let mut mappers = Vec::with_capacity(self.mappers.len());
        if !self.mappers.is_empty() {
            let mut seen_mappers: FastHashSet<TypeId> =
                FastHashSet::with_capacity_and_hasher(self.mappers.len(), FnvBuildHasher);
            for (name, mapper) in self.mappers {
                if seen_mappers.insert(mapper.type_id) {
                    mappers.push(mapper);
                } else {
                    v.diags.push(Diagnostic::new(
                        DiagnosticCode::DuplicateErrorMapper,
                        format!("more than one error mapper is registered for `{name}`"),
                    ));
                }
            }
        }

        // 4. Build the executable schema with the valid registrations, so
        // schema errors are reported alongside registration errors.
        let shared = Arc::new(Shared::new(
            self.app,
            ErrorPolicy::new(mappers, self.expose_internal, self.internal_hook),
            self.loaders,
        ));
        let mut registry = ResolverRegistry::new();
        for (reg, kept) in self.fields.into_iter().zip(keep) {
            if !kept {
                continue;
            }
            let type_name = match reg.target {
                Target::Type(t) => t,
                Target::Root(op) => index
                    .root(op)
                    .expect("a kept registration's root type exists")
                    .to_owned(),
            };
            match reg.make {
                Make::Field(make) => {
                    registry.register_field_arc(type_name, reg.field, make(&shared));
                }
                Make::FieldReady(r) => {
                    registry.register_field_arc(type_name, reg.field, r);
                }
                Make::ListStream(make) => {
                    registry.register_list_stream_arc(type_name, reg.field, make(&shared));
                }
                Make::ListStreamReady(r) => {
                    registry.register_list_stream_arc(type_name, reg.field, r);
                }
            }
        }
        for (reg, kept) in self.subscribers.into_iter().zip(keep_subscribers) {
            if !kept {
                continue;
            }
            let type_name = match reg.target {
                Target::Type(t) => t,
                Target::Root(op) => index
                    .root(op)
                    .expect("a kept registration's root type exists")
                    .to_owned(),
            };
            let resolver = match reg.make {
                SubscriberMake::Factory(make) => make(&shared),
                SubscriberMake::Ready(r) => r,
            };
            registry.register_subscription_arc(type_name, reg.field, resolver);
        }
        for ((_, install), kept) in self.type_resolvers.into_iter().zip(keep_type_resolvers) {
            if kept {
                install(&mut registry);
            }
        }

        // Release `SchemaIndex` before Step 4 allocates the executable `Schema`,
        // keeping startup peak live heap lower. Only retain declared directive
        // names when directive wirings actually need to check against them.
        let declared_directives: Vec<String> = if self.directives.is_empty() {
            Vec::new()
        } else {
            index.directive_definitions().map(str::to_owned).collect()
        };
        drop(index);

        let mut built: Option<BuiltSchema> = None;
        if stage.builds_schema() {
            if stage == Stage::Linked {
                let mut sb = SubgraphBuilder::new()
                    .add_transformed(transformed.expect("a linked subgraph has its transform"));
                let scalar_shared = Arc::clone(&shared);
                let incremental = self.incremental_delivery;
                let scalars = self.scalars;
                sb = sb.resolvers(registry).map_schema_builder(move |mut b| {
                    b = b.incremental_delivery(incremental);
                    for ((_, install), kept) in scalars.into_iter().zip(keep_scalars) {
                        if kept {
                            b = install(&scalar_shared, b);
                        }
                    }
                    b
                });
                for (reg, kept) in self.entities.into_iter().zip(keep_entities) {
                    if kept {
                        sb = sb.entity_resolver_arc(reg.type_name, reg.make.make(&shared));
                    }
                }
                match sb.build() {
                    Ok(subgraph) => {
                        built = Some(BuiltSchema::Federated(subgraph));
                    }
                    Err(e) => push_federation_diags(&mut diags, e),
                }
            } else {
                let mut sb = SchemaBuilder::new();
                for doc in docs {
                    sb = sb.add_ast_owned(doc);
                }
                for ((_, install), kept) in self.scalars.into_iter().zip(keep_scalars) {
                    if kept {
                        sb = install(&shared, sb);
                    }
                }
                match sb
                    .resolvers(registry)
                    .incremental_delivery(self.incremental_delivery)
                    .build()
                {
                    Ok(schema) => built = Some(BuiltSchema::Plain(schema)),
                    Err(e) => diags.extend(
                        e.errors
                            .into_iter()
                            .map(|e| Diagnostic::new(DiagnosticCode::InvalidSchema, e.message)),
                    ),
                }
            }
            let event = if built.is_some() {
                BuildEvent::SchemaBuilt
            } else {
                BuildEvent::SchemaRejected
            };
            stage = advance(stage, event);
        }

        // 5. Directive wiring: a name is only reported unknown when the
        // stage knows every directive the schema declares.
        if !self.directives.is_empty() {
            let knowledge = stage.directives();
            let mut known_directives: FastHashSet<&str> = FastHashSet::with_hasher(FnvBuildHasher);
            if knowledge != DirectiveKnowledge::Unknown {
                known_directives.extend(declared_directives.iter().map(String::as_str));
                match (knowledge, &built) {
                    (DirectiveKnowledge::Schema, Some(built_schema)) => {
                        known_directives.extend(
                            built_schema
                                .schema()
                                .directives()
                                .keys()
                                .map(String::as_str),
                        );
                    }
                    (DirectiveKnowledge::Declared, _) => {
                        known_directives.extend(BUILTIN_DIRECTIVES);
                    }
                    _ => {}
                }
            }
            let mut valid_wirings = Vec::new();
            for ((name, wiring), kept) in self.directives.into_iter().zip(keep_wirings) {
                if !kept {
                    continue;
                }
                if knowledge != DirectiveKnowledge::Unknown
                    && !known_directives.contains(name.as_str())
                {
                    diags.push(
                        Diagnostic::new(
                            DiagnosticCode::UnknownDirective,
                            format!(
                                "the schema does not declare this directive.{}",
                                hint(&name, known_directives.iter().copied())
                            ),
                        )
                        .at(format!("@{name}")),
                    );
                } else {
                    valid_wirings.push((name, wiring));
                }
            }
            if !valid_wirings.is_empty()
                && let Some(built_schema) = built.take()
            {
                let mut built_schema = match built_schema {
                    BuiltSchema::Federated(subgraph) => {
                        let info = FederationInfo {
                            sdl: subgraph.sdl().to_owned(),
                            metadata: subgraph.metadata().clone(),
                        };
                        BuiltSchema::FederatedWired {
                            schema: subgraph.into_schema(),
                            info: Box::new(info),
                        }
                    }
                    other => other,
                };
                let schema_mut = match &mut built_schema {
                    BuiltSchema::Plain(s) | BuiltSchema::FederatedWired { schema: s, .. } => s,
                    BuiltSchema::Federated(_) => unreachable!(),
                };
                apply_wirings(schema_mut, federated, &valid_wirings, &mut diags);
                built = Some(built_schema);
            }
        }

        // 6. Persisted operations configuration (`decide_persisted`,
        //    `spec/Pipeline.tla`): independent of the schema, so it is
        //    checked at every stage.
        let trusted_setting = match &self.trusted_operations {
            None => TrustedSetting::None,
            Some(t) if t.is_allow_list() => TrustedSetting::AllowList,
            Some(_) => TrustedSetting::Permissive,
        };
        let decision = decide_persisted(
            self.persisted_operations.is_some(),
            trusted_setting,
            self.apq.is_some(),
        );
        let persisted_operations: Option<Arc<PersistedOperations>> = match (
            decision,
            self.persisted_operations,
            self.trusted_operations,
            self.apq,
        ) {
            (PersistedDecision::Explicit, Some(persisted), _, _) => Some(persisted),
            (PersistedDecision::Trusted, _, Some(trusted), _) => {
                Some(Arc::new(PersistedOperations::trusted(trusted)))
            }
            (PersistedDecision::Apq, _, _, Some(apq)) => {
                Some(Arc::new(PersistedOperations::apq(apq)))
            }
            (PersistedDecision::TrustedAndApq, _, Some(trusted), Some(apq)) => {
                let persisted = PersistedOperations::trusted_and_apq(trusted, apq)
                    .expect("decide_persisted only combines a permissive store with APQ");
                Some(Arc::new(persisted))
            }
            (PersistedDecision::RejectExplicitCombined, ..) => {
                diags.push(Diagnostic::new(
                    DiagnosticCode::InvalidPersistedOperations,
                    "ServerBuilder::persisted_operations cannot be combined with \
                         automatic_persisted_queries or trusted_operations",
                ));
                None
            }
            (PersistedDecision::RejectAllowListWithApq, _, Some(trusted), Some(apq)) => {
                // `artemis-core` words the conflict.
                let message = PersistedOperations::trusted_and_apq(trusted, apq)
                    .err()
                    .unwrap_or("cannot combine allow-list mode with APQ");
                diags.push(Diagnostic::new(
                    DiagnosticCode::InvalidPersistedOperations,
                    message,
                ));
                None
            }
            (PersistedDecision::Off, ..) => None,
            (decision, ..) => unreachable!("{decision:?} without its setting"),
        };

        if !diags.is_empty() {
            return Err(BuildError { diagnostics: diags });
        }
        let built = built.expect("schema built when there are no diagnostics");
        let document_cache = match self.document_cache {
            DocumentCacheSetting::Default => Some(Arc::new(DocumentCache::new())),
            DocumentCacheSetting::Disabled => None,
            DocumentCacheSetting::Config(cfg) => Some(Arc::new(DocumentCache::with_config(cfg))),
            DocumentCacheSetting::Shared(cache) => Some(cache),
        };
        let pipeline = assemble(
            self.federated_tracing.is_some(),
            PersistedHooks::of(persisted_operations.as_deref()),
            document_cache.is_some(),
            UserHooks::of(&self.instrumentations),
        );
        // The list `pipeline` describes, outermost first. Avoid an
        // intermediate `Vec` + copy in the common built-ins-only configurations.
        let instrumentations: Option<Arc<[Arc<dyn Instrumentation>]>> =
            if self.instrumentations.is_empty() {
                match (
                    self.federated_tracing,
                    &persisted_operations,
                    &document_cache,
                ) {
                    (None, None, None) => None,
                    (None, None, Some(cache)) => {
                        Some(Arc::new([Arc::clone(cache) as Arc<dyn Instrumentation>]))
                    }
                    (None, Some(persisted), None) => {
                        Some(Arc::new(
                            [Arc::clone(persisted) as Arc<dyn Instrumentation>],
                        ))
                    }
                    (None, Some(persisted), Some(cache)) => Some(Arc::new([
                        Arc::clone(persisted) as Arc<dyn Instrumentation>,
                        Arc::clone(cache) as Arc<dyn Instrumentation>,
                    ])),
                    (Some(opts), None, None) => {
                        Some(Arc::new([
                            Arc::new(FederatedTracingInstrumentation::with_options(opts))
                                as Arc<dyn Instrumentation>,
                        ]))
                    }
                    (Some(opts), None, Some(cache)) => Some(Arc::new([
                        Arc::new(FederatedTracingInstrumentation::with_options(opts))
                            as Arc<dyn Instrumentation>,
                        Arc::clone(cache) as Arc<dyn Instrumentation>,
                    ])),
                    (Some(opts), Some(persisted), None) => Some(Arc::new([
                        Arc::new(FederatedTracingInstrumentation::with_options(opts))
                            as Arc<dyn Instrumentation>,
                        Arc::clone(persisted) as Arc<dyn Instrumentation>,
                    ])),
                    (Some(opts), Some(persisted), Some(cache)) => Some(Arc::new([
                        Arc::new(FederatedTracingInstrumentation::with_options(opts))
                            as Arc<dyn Instrumentation>,
                        Arc::clone(persisted) as Arc<dyn Instrumentation>,
                        Arc::clone(cache) as Arc<dyn Instrumentation>,
                    ])),
                }
            } else {
                let extra = usize::from(self.federated_tracing.is_some())
                    + usize::from(persisted_operations.is_some())
                    + usize::from(document_cache.is_some());
                let mut insts = Vec::with_capacity(self.instrumentations.len() + extra);
                if let Some(opts) = self.federated_tracing {
                    // Place federated tracing outermost so its duration covers the
                    // full request and its `on_request_end` runs after inner hooks.
                    // It does not observe PARSE or VALIDATE, so persisted operations
                    // and `document_cache` remain the outermost parse/validation
                    // instrumentations.
                    insts.push(
                        Arc::new(FederatedTracingInstrumentation::with_options(opts))
                            as Arc<dyn Instrumentation>,
                    );
                }
                if let Some(persisted) = &persisted_operations {
                    insts.push(Arc::clone(persisted) as Arc<dyn Instrumentation>);
                }
                if let Some(cache) = &document_cache {
                    insts.push(Arc::clone(cache) as Arc<dyn Instrumentation>);
                }
                insts.extend(self.instrumentations);
                Some(Arc::from(insts))
            };
        let cache_only_inst = if pipeline.execute_route() == crate::pipeline::Route::Resolve {
            document_cache
                .as_ref()
                .map(|c| Arc::new([Arc::clone(c) as Arc<dyn Instrumentation>]) as _)
        } else {
            None
        };
        Ok(Server::from_inner(ServerInner {
            built,
            shared,
            instrumentations,
            inst_stripes: [const { std::sync::OnceLock::new() }; INST_STRIPES],
            cache_only_inst,
            document_cache,
            persisted_operations,
            pipeline,
            max_depth: self.max_depth.0,
        }))
    }
}

/// Take one step of the build's lifecycle (`lifecycle::transition`); the
/// build only sends events its stage accepts.
fn advance(stage: Stage, event: BuildEvent) -> Stage {
    transition(stage, event)
        .unwrap_or_else(|| unreachable!("build event {event:?} in stage {stage:?}"))
}

fn push_federation_diags(diags: &mut Vec<Diagnostic>, e: FederationError) {
    for d in e.diagnostics {
        if d.code == artemis_federation::ErrorCode::Schema {
            diags.push(Diagnostic::new(DiagnosticCode::InvalidSchema, d.message));
        } else {
            diags.push(Diagnostic::new(
                DiagnosticCode::Federation,
                format!("[{}] {}", d.code.as_str(), d.message),
            ));
        }
    }
}

fn apply_wirings(
    schema: &mut Schema,
    federated: bool,
    wirings: &[(String, Arc<dyn DirectiveWiring>)],
    diags: &mut Vec<Diagnostic>,
) {
    let wiring_for = |name: &str| wirings.iter().find(|(n, _)| n == name).map(|(_, w)| w);
    let query = schema.query_type_name().to_owned();
    let subscription = schema.subscription_type_name().map(str::to_owned);
    let mut updates = Vec::new();
    for (type_name, def) in schema.types().iter() {
        let TypeDef::Object(object) = def else {
            continue;
        };
        if is_introspection_type(type_name) {
            continue;
        }
        for field in object.fields.values() {
            if federated
                && *type_name == query
                && matches!(field.name.as_str(), "_service" | "_entities")
            {
                continue;
            }
            let sites = field
                .directives
                .iter()
                .map(|d| (d, DirectiveLocation::FieldDefinition))
                .chain(
                    object
                        .directives
                        .iter()
                        .map(|d| (d, DirectiveLocation::Object)),
                )
                .filter_map(|(d, loc)| wiring_for(&d.name).map(|w| (d, loc, w)));
            let mut resolver: Option<Arc<dyn FieldResolver>> = None;
            for (directive, location, wiring) in sites {
                let current = resolver.take().unwrap_or_else(|| {
                    schema
                        .resolvers()
                        .get_field(type_name, &field.name)
                        .cloned()
                        .unwrap_or_else(|| {
                            if subscription.as_deref() == Some(type_name.as_str()) {
                                // Without an event resolver the event is the
                                // root subscription field's value.
                                Arc::new(EventValue)
                            } else {
                                Arc::new(PropertyResolver)
                            }
                        })
                });
                let site = DirectiveSite {
                    schema,
                    type_name,
                    field,
                    directive,
                    location,
                };
                match wiring.wire_field(&site, current) {
                    Ok(r) => resolver = Some(r),
                    Err(message) => {
                        diags.push(
                            Diagnostic::new(DiagnosticCode::DirectiveWiringFailed, message)
                                .at(format!("@{} on {}", directive.name, site.coordinate())),
                        );
                        break;
                    }
                }
            }
            if let Some(r) = resolver {
                updates.push((type_name.clone(), field.name.clone(), r));
            }
        }
    }
    let registry = schema.resolvers_mut();
    for (t, f, r) in updates {
        registry.register_field_arc(t, f, r);
    }
}

/// The per-event step a root subscription field has without an event
/// resolver: the event (the parent value) is the field's value. Directive
/// wirings on root subscription fields wrap it.
struct EventValue;

impl FieldResolver for EventValue {
    #[inline]
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        ResolveFuture::ready_value(Ok(ctx.parent.clone()))
    }

    #[inline]
    fn resolve_detached(&self, ctx: ResolveContext<'_>) -> Option<ResolveFuture<'static>> {
        Some(ResolveFuture::ready_value(Ok(ctx.parent.clone())))
    }
}

/// Registration checks against the SDL index and federation metadata.
struct Verifier<'a> {
    index: &'a SchemaIndex,
    known: bool,
    federated: bool,
    metadata: Option<&'a SubgraphMetadata>,
    diags: &'a mut Vec<Diagnostic>,
}

impl<'a> Verifier<'a> {
    fn resolve_target<'t>(&mut self, target: &'t Target, field: &str) -> Option<&'t str>
    where
        'a: 't,
    {
        match target {
            Target::Type(t) => Some(t),
            Target::Root(op) => {
                if let Some(t) = self.index.root(*op) {
                    Some(t)
                } else {
                    if self.known {
                        self.diags.push(
                            Diagnostic::new(
                                DiagnosticCode::UnknownType,
                                format!("the schema has no {} root type", op.as_str()),
                            )
                            .at(format!("{}.{field}", target.describe())),
                        );
                    }
                    None
                }
            }
        }
    }

    /// `true` if `type_name.field` is an object field resolvers may target.
    fn check_field(&mut self, type_name: &str, field: &str) -> bool {
        if !self.known {
            return true;
        }
        let coordinate = || format!("{type_name}.{field}");
        let is_query = self.index.root(OperationType::Query) == Some(type_name);
        if self.federated && is_query && matches!(field, "_service" | "_entities") {
            self.diags.push(
                Diagnostic::new(
                    DiagnosticCode::ReservedField,
                    "this field is provided by the federation support; register entity \
                     resolvers with ServerBuilder::entity* instead",
                )
                .at(coordinate()),
            );
            return false;
        }
        let Some(t) = self.index.get(type_name) else {
            self.diags.push(
                Diagnostic::new(
                    DiagnosticCode::UnknownType,
                    format!(
                        "the schema has no type \"{type_name}\".{}",
                        hint(type_name, self.index.type_names())
                    ),
                )
                .at(coordinate()),
            );
            return false;
        };
        if t.kind != Kind::Object {
            let mut message = format!(
                "\"{type_name}\" is {}; field resolvers are registered on object types",
                t.kind.describe()
            );
            if t.kind == Kind::Interface {
                let implementers: Vec<_> = self.index.implementers(type_name).collect();
                if !implementers.is_empty() {
                    let _ = write!(
                        message,
                        " (register it on the implementing types: {})",
                        implementers.join(", ")
                    );
                }
            }
            self.diags
                .push(Diagnostic::new(DiagnosticCode::NotAnObjectType, message).at(coordinate()));
            return false;
        }
        if self.index.field(t, field).is_none() {
            self.diags.push(
                Diagnostic::new(
                    DiagnosticCode::UnknownField,
                    format!(
                        "type \"{type_name}\" has no field \"{field}\".{}",
                        hint(
                            field,
                            self.index.type_fields(t).map(|f| self.index.field_name(f))
                        )
                    ),
                )
                .at(coordinate()),
            );
            return false;
        }
        true
    }

    /// `true` unless a field registration of `kind` contradicts whether
    /// `type_name` is the subscription root.
    fn check_field_kind(&mut self, type_name: &str, field: &str, kind: FieldKind) -> bool {
        if !self.known {
            return true;
        }
        let on_subscription_root = self.index.root(OperationType::Subscription) == Some(type_name);
        let (code, message) = match (kind, on_subscription_root) {
            (FieldKind::Resolver | FieldKind::ListStream, true) => (
                DiagnosticCode::SubscriptionFieldResolver,
                "this is a root subscription field, whose values come from a source stream: \
                 register a subscribe resolver with ServerBuilder::subscription (and, to map each \
                 event, ServerBuilder::subscription_event) instead of a field resolver",
            ),
            (FieldKind::SubscriptionEvent, false) => (
                DiagnosticCode::NotASubscriptionField,
                "event resolvers are registered on root subscription fields; this field is not \
                 one (register a field resolver instead)",
            ),
            _ => return true,
        };
        self.diags
            .push(Diagnostic::new(code, message).at(format!("{type_name}.{field}")));
        false
    }

    /// `true` if `type_name.field` (a known object field) is a list field.
    fn check_list(&mut self, type_name: &str, field: &str) -> bool {
        if !self.known {
            return true;
        }
        let is_list = self
            .index
            .get(type_name)
            .and_then(|t| self.index.field(t, field))
            .is_some_and(|f| f.is_list);
        if !is_list {
            self.diags.push(
                Diagnostic::new(
                    DiagnosticCode::NotAListField,
                    "async-list resolvers produce the items of a list field; this field's type \
                     is not a list (register a field resolver instead)",
                )
                .at(format!("{type_name}.{field}")),
            );
        }
        is_list
    }

    /// `true` if `type_name` is the subscription root (where subscribe
    /// resolvers belong).
    fn check_subscription_root(&mut self, type_name: &str, field: &str) -> bool {
        if !self.known || self.index.root(OperationType::Subscription) == Some(type_name) {
            return true;
        }
        let message = match self.index.root(OperationType::Subscription) {
            Some(root) => format!(
                "subscribe resolvers are registered on root subscription fields (type \
                 \"{root}\"); this field is not one (register a field resolver instead)"
            ),
            None => "subscribe resolvers are registered on root subscription fields, and the \
                     schema has no subscription root type (register a field resolver instead)"
                .to_owned(),
        };
        self.diags.push(
            Diagnostic::new(DiagnosticCode::NotASubscriptionField, message)
                .at(format!("{type_name}.{field}")),
        );
        false
    }

    fn is_external(&self, f: &crate::sdl::IndexedField) -> bool {
        if !self.federated {
            return false;
        }
        self.index.field_directives(f).any(|d| match self.metadata {
            Some(m) => m.spec.directive_for_local_name(d) == Some(FederationDirective::External),
            None => d == "external",
        })
    }

    fn check_required(
        &mut self,
        req: ResolverRequirements,
        has_resolver: &dyn Fn(&str, &str) -> bool,
        has_subscriber: &dyn Fn(&str, &str) -> bool,
        defaulted: &FastHashSet<(&str, &str)>,
    ) {
        let subscription_root = self.index.root(OperationType::Subscription);
        for (type_name, t) in self.index.types() {
            if t.kind != Kind::Object {
                continue;
            }
            if subscription_root == Some(type_name) {
                // Root subscription fields need a subscribe resolver, not a
                // field resolver (a field resolver there is reported by
                // `check_field_kind`).
                if !req.root_fields {
                    continue;
                }
                for f in self.index.type_fields(t) {
                    let fname = self.index.field_name(f);
                    if !has_subscriber(type_name, fname) {
                        self.diags.push(
                            Diagnostic::new(
                                DiagnosticCode::MissingSubscribeResolver,
                                "no subscribe resolver is registered: a subscription field's \
                                 events come from a source stream (register one with \
                                 ServerBuilder::subscription)",
                            )
                            .at(format!("{type_name}.{fname}")),
                        );
                    }
                }
                continue;
            }
            let is_root = self.index.is_root(type_name);
            for f in self.index.type_fields(t) {
                // Most fields can never be required: decide that before
                // looking the field up.
                let reason = if is_root && req.root_fields {
                    "root fields have no parent object for the default property resolver to read"
                } else if f.has_arguments && req.fields_with_arguments {
                    "the field declares arguments, which the default property resolver ignores"
                } else {
                    continue;
                };
                let fname = self.index.field_name(f);
                if has_resolver(type_name, fname)
                    || defaulted.contains(&(type_name, fname))
                    || self.is_external(f)
                {
                    continue;
                }
                self.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::MissingResolver,
                        format!(
                            "no resolver is registered: {reason} (register one, or declare the \
                             field with ServerBuilder::default_resolver)"
                        ),
                    )
                    .at(format!("{type_name}.{fname}")),
                );
            }
        }
    }

    fn check_abstract(&mut self, name: &str) -> bool {
        if !self.known {
            return true;
        }
        match self.index.get(name) {
            Some(t) if matches!(t.kind, Kind::Interface | Kind::Union) => true,
            Some(t) => {
                self.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::NotAnAbstractType,
                        format!(
                            "\"{name}\" is {}; type resolvers are registered on interfaces and unions",
                            t.kind.describe()
                        ),
                    )
                    .at(name),
                );
                false
            }
            None => {
                self.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::UnknownType,
                        format!(
                            "the schema has no type \"{name}\".{}",
                            hint(name, self.index.type_names())
                        ),
                    )
                    .at(name),
                );
                false
            }
        }
    }

    fn check_scalar(&mut self, name: &str) -> bool {
        if !self.known {
            return true;
        }
        let problem = if is_builtin_scalar(name) {
            Some(format!(
                "\"{name}\" is a built-in scalar and cannot be replaced"
            ))
        } else {
            match self.index.get(name) {
                Some(t) if t.kind == Kind::Scalar => None,
                Some(t) => Some(format!("\"{name}\" is {}, not a scalar", t.kind.describe())),
                None => Some(format!(
                    "the schema declares no scalar \"{name}\".{}",
                    hint(
                        name,
                        self.index
                            .types()
                            .filter(|(_, t)| t.kind == Kind::Scalar)
                            .map(|(n, _)| n)
                    )
                )),
            }
        };
        if let Some(message) = problem {
            self.diags
                .push(Diagnostic::new(DiagnosticCode::NotACustomScalar, message).at(name));
            false
        } else {
            true
        }
    }

    fn check_scalars_implemented(&mut self, implemented: &FastHashSet<&str>) {
        for (name, t) in self.index.types() {
            let federation_scalar = self.federated
                && (name.starts_with('_')
                    || name.starts_with("link__")
                    || name.starts_with("federation__")
                    || name == "FieldSet");
            if t.kind == Kind::Scalar
                && !is_builtin_scalar(name)
                && !federation_scalar
                && !implemented.contains(name)
            {
                self.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::MissingScalar,
                        "no implementation is registered for this custom scalar (register one \
                         with ServerBuilder::scalar)",
                    )
                    .at(name),
                );
            }
        }
    }

    fn check_entity(&mut self, name: &str) -> bool {
        let Some(metadata) = self.metadata else {
            return true;
        };
        match metadata.entity(name) {
            Some(e) if e.is_resolvable() => true,
            Some(_) => {
                self.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::NotAnEntityType,
                        "all of this entity's keys are resolvable: false, so the router never \
                         sends its representations to this subgraph",
                    )
                    .at(name),
                );
                false
            }
            None => {
                let what = match self.index.get(name) {
                    Some(_) => format!("\"{name}\" is not an entity type (it has no @key)"),
                    None => format!("the schema has no type \"{name}\""),
                };
                self.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::NotAnEntityType,
                        format!(
                            "{what}.{}",
                            hint(name, metadata.entities.keys().map(String::as_str))
                        ),
                    )
                    .at(name),
                );
                false
            }
        }
    }

    fn check_entities_resolved(&mut self, registered: &FastHashSet<&str>) {
        let Some(metadata) = self.metadata else {
            return;
        };
        for e in metadata.entities.values() {
            if e.is_resolvable() && !registered.contains(e.name.as_str()) {
                self.diags.push(
                    Diagnostic::new(
                        DiagnosticCode::MissingEntityResolver,
                        "this entity type has a resolvable @key but no entity resolver (register \
                         one with ServerBuilder::entity_fn / entity_batch / entity_loader, or \
                         entity_from_representation if its fields come from the representation)",
                    )
                    .at(e.name.clone()),
                );
            }
        }
    }
}
