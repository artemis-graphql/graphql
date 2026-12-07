//! Request context and dependency injection.
//!
//! Two kinds of injected values exist:
//!
//! - **application data**, registered once with
//!   [`crate::ServerBuilder::app_data`] and shared by every request
//!   (database pools, clients, configuration);
//! - **request data**, attached to each [`crate::Request`] with
//!   [`crate::Request::data`] by whoever receives the request (the HTTP
//!   transport, a test) — the authenticated user, request headers, a
//!   tenant id.
//!
//! Both are looked up by Rust type from a resolver's [`Ctx`] (or an entity
//! resolver's [`EntityCtx`]); request data shadows application data of the
//! same type. Dataloaders registered on the builder are created fresh for
//! every request and reached with [`Ctx::loader`].
//!
//! Nothing here knows about HTTP: a transport turns its request into a
//! [`crate::Request`] and puts whatever it extracted into request data.

use std::any::type_name;
use std::hash::Hash;
use std::sync::{Arc, OnceLock};

use artemis_core::{
    BatchDispatcher, BoxFuture, FieldDef, LocalContext, ObjectType, OrderedMap, PathSegment,
    RequestData, ResolveContext, Schema, Value,
};
use artemis_dataloader::{BatchLoader, DataLoader, LoaderRegistry};
use artemis_federation::EntityContext;

use crate::error::{Error, ErrorPolicy};
use crate::loaders::LoaderFactory;
use crate::value::{FromValue, FromValueRef};

/// State shared by all requests of a server.
pub(crate) struct Shared {
    pub(crate) app: RequestData,
    pub(crate) policy: ErrorPolicy,
    pub(crate) loaders: Vec<LoaderFactory>,
}

impl Shared {
    /// A fresh loader registry for one request.
    pub(crate) fn new_loader_registry(&self, data: &RequestData) -> LoaderRegistry {
        let mut registry = LoaderRegistry::new();
        for factory in &self.loaders {
            factory.install(data, &mut registry);
        }
        registry
    }
}

/// Lightweight per-request extensions storage inserted into [`RequestData`]
/// when the server has no dataloaders (avoids allocating `OnceLock<LoaderRegistry>`
/// inside [`RequestScope`]).
pub(crate) struct RequestExtensions(pub(crate) OrderedMap<String, Value>);

/// Per-request state the server injects into [`RequestData`] when the server
/// has dataloaders.
///
/// The [`LoaderRegistry`] is instantiated lazily on the first [`Ctx::loader`]
/// or [`EntityCtx::loader`] call so requests and subscription events that touch
/// no dataloader pay zero registry or loader allocations, and idle
/// subscriptions whose subscribe resolver uses no loader retain none.
///
/// It is also the request's [`BatchDispatcher`]: `artemis-core`'s executor
/// calls it whenever the frontier of resolvers has yielded with loads
/// queued, so each level of the query becomes one batch per loader.
pub(crate) struct RequestScope {
    loaders: OnceLock<LoaderRegistry>,
    pub(crate) extensions: OrderedMap<String, Value>,
}

impl RequestScope {
    #[inline]
    pub(crate) const fn new(extensions: OrderedMap<String, Value>) -> Self {
        Self {
            loaders: OnceLock::new(),
            extensions,
        }
    }

    #[inline]
    fn loaders(&self, shared: &Shared, data: &RequestData) -> &LoaderRegistry {
        self.loaders
            .get_or_init(|| shared.new_loader_registry(data))
    }
}

static EMPTY_EXTENSIONS: OrderedMap<String, Value> = OrderedMap::new();

impl BatchDispatcher for RequestScope {
    #[inline]
    fn has_pending(&self) -> bool {
        self.loaders.get().is_some_and(LoaderRegistry::has_pending)
    }

    fn dispatch(&self) -> BoxFuture<'_, usize> {
        match self.loaders.get() {
            Some(loaders) => Box::pin(loaders.dispatch_all()),
            None => Box::pin(std::future::ready(0)),
        }
    }

    #[inline]
    fn is_active(&self) -> bool {
        self.loaders.get().is_some()
    }
}

#[inline]
fn scope(data: &RequestData) -> Option<&RequestScope> {
    data.get::<RequestScope>()
}

#[inline]
fn lookup<'a, T: Send + Sync + 'static>(
    data: &'a RequestData,
    app: &'a RequestData,
) -> Option<&'a T> {
    data.get::<T>().or_else(|| app.get::<T>())
}

#[inline]
fn lookup_arc<T: Send + Sync + 'static>(data: &RequestData, app: &RequestData) -> Option<Arc<T>> {
    data.get_arc::<T>().or_else(|| app.get_arc::<T>())
}

#[cold]
#[inline(never)]
fn missing_data<T>() -> Error {
    Error::internal_message(format!(
        "no context value of type `{}` was provided (register it with \
         ServerBuilder::app_data or attach it with Request::data)",
        type_name::<T>()
    ))
}

#[cold]
#[inline(never)]
fn missing_local<T>() -> Error {
    Error::internal_message(format!(
        "no local context value of type `{}` was provided by an ancestor field or request \
         (attach it with WithLocal::new or Request::local)",
        type_name::<T>()
    ))
}

#[cold]
#[inline(never)]
fn missing_loader<L>() -> Error {
    Error::internal_message(format!(
        "no dataloader `{}` is registered (register it with ServerBuilder::loader)",
        type_name::<L>()
    ))
}

#[cold]
#[inline(never)]
fn missing_named_loader<L>(name: &str) -> Error {
    Error::internal_message(format!(
        "no dataloader named \"{name}\" of type `{}` is registered",
        type_name::<L>()
    ))
}

#[cold]
#[inline(never)]
fn missing_parent_field(parent_type: &str, field: &str, name: &str) -> Error {
    Error::internal_message(format!(
        "parent of {parent_type}.{field} has no field \"{name}\""
    ))
}

#[cold]
#[inline(never)]
fn bad_arg_value(name: &str, e: &Error) -> Error {
    Error::new(format!("argument \"{name}\": {e}")).with_code(crate::error::codes::BAD_USER_INPUT)
}

#[cold]
#[inline(never)]
fn missing_arg(name: &str) -> Error {
    Error::new(format!("missing argument \"{name}\""))
        .with_code(crate::error::codes::BAD_USER_INPUT)
}

#[inline]
fn loader_of<K, L>(data: &RequestData, shared: &Shared) -> Result<DataLoader<K, L>, Error>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
{
    scope(data)
        .and_then(|s| s.loaders(shared, data).get::<K, L>())
        .cloned()
        .ok_or_else(missing_loader::<L>)
}

#[inline]
fn named_loader_of<K, L>(
    data: &RequestData,
    shared: &Shared,
    name: &str,
) -> Result<DataLoader<K, L>, Error>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
{
    scope(data)
        .and_then(|s| s.loaders(shared, data).get_named::<K, L>(name))
        .cloned()
        .ok_or_else(|| missing_named_loader::<L>(name))
}

/// The context a resolver registered on [`crate::ServerBuilder`] receives.
///
/// It wraps `artemis-core`'s [`ResolveContext`] (reachable with
/// [`Ctx::resolve_context`]) and adds typed argument extraction, dependency
/// injection, and per-request dataloaders.
pub struct Ctx<'a> {
    inner: ResolveContext<'a>,
    shared: &'a Shared,
}

impl<'a> Ctx<'a> {
    pub(crate) const fn new(inner: ResolveContext<'a>, shared: &'a Shared) -> Self {
        Self { inner, shared }
    }

    /// The parent object's value (`Value::Null` for root fields).
    #[inline]
    pub fn parent(&self) -> &'a Value {
        self.inner.parent
    }

    /// A field of the parent object value.
    #[inline]
    pub fn parent_field(&self, name: &str) -> Option<&'a Value> {
        self.inner.parent.as_object().and_then(|o| o.get(name))
    }

    /// A field of the parent object value converted to `T`.
    #[inline]
    pub fn parent_as<T: FromValue>(&self, name: &str) -> Result<T, Error> {
        match self.parent_field(name) {
            Some(v) => T::from_value(v),
            None => T::absent().ok_or_else(|| {
                missing_parent_field(
                    &self.inner.parent_type.name,
                    &self.inner.field_def.name,
                    name,
                )
            }),
        }
    }

    /// A field of the parent object value borrowed as `T` without allocating.
    #[inline]
    pub fn parent_ref<T: FromValueRef<'a>>(&self, name: &str) -> Result<T, Error> {
        match self.parent_field(name) {
            Some(v) => T::from_value_ref(v),
            None => T::absent().ok_or_else(|| {
                missing_parent_field(
                    &self.inner.parent_type.name,
                    &self.inner.field_def.name,
                    name,
                )
            }),
        }
    }

    /// A coerced argument (defaults applied) as a raw [`Value`].
    #[inline]
    pub fn arg_value(&self, name: &str) -> Option<&'a Value> {
        self.inner.arg(name)
    }

    /// A coerced argument converted to `T`. An absent nullable argument
    /// converts to `None` for `Option<T>`.
    #[inline]
    pub fn arg<T: FromValue>(&self, name: &str) -> Result<T, Error> {
        match self.inner.arg(name) {
            Some(v) => T::from_value(v).map_err(|e| bad_arg_value(name, &e)),
            None => T::absent().ok_or_else(|| missing_arg(name)),
        }
    }

    /// A coerced argument borrowed as `T` without allocating.
    #[inline]
    pub fn arg_ref<T: FromValueRef<'a>>(&self, name: &str) -> Result<T, Error> {
        match self.inner.arg(name) {
            Some(v) => T::from_value_ref(v).map_err(|e| bad_arg_value(name, &e)),
            None => T::absent().ok_or_else(|| missing_arg(name)),
        }
    }

    /// All coerced arguments.
    #[inline]
    pub fn args(&self) -> &'a OrderedMap<String, Value> {
        self.inner.arguments
    }

    /// An injected value of type `T`: request data first, then application
    /// data.
    #[inline]
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        lookup::<T>(self.inner.data, &self.shared.app)
    }

    /// Like [`Ctx::data`], failing with an internal error when absent.
    #[inline]
    pub fn try_data<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.data::<T>().ok_or_else(missing_data::<T>)
    }

    /// An injected value as a shared `Arc<T>` (for moving into an async
    /// block).
    #[inline]
    pub fn data_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        lookup_arc::<T>(self.inner.data, &self.shared.app).ok_or_else(missing_data::<T>)
    }

    /// A subtree-scoped local context value of type `T`, inherited from an
    /// ancestor field returning [`crate::WithLocal`] (or from
    /// [`crate::Request::local`]).
    #[inline]
    pub fn local<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.inner.local::<T>()
    }

    /// Like [`Ctx::local`], failing with an internal error when absent.
    #[inline]
    pub fn try_local<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.local::<T>().ok_or_else(missing_local::<T>)
    }

    /// A subtree-scoped local context value as a shared `Arc<T>` (for moving
    /// into an async block).
    #[inline]
    pub fn local_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.inner.local_arc::<T>().ok_or_else(missing_local::<T>)
    }

    /// The full subtree-scoped [`LocalContext`] inherited by this field.
    #[inline]
    pub const fn local_context(&self) -> &'a LocalContext {
        self.inner.local_context
    }

    /// This request's dataloader for `L` (a cheap handle that can move into
    /// an async block). Loads it queues are dispatched by the executor once
    /// the current level of resolvers has yielded.
    ///
    /// Only the loaders of the request's own registry are dispatched: a
    /// `DataLoader` reached any other way (injected as application or
    /// request data, kept from another request, or used by a spawned task
    /// after this request finished) is not, and its loads wait until
    /// something calls its `dispatch()` (see `spec/RequestScope.tla`).
    #[inline]
    pub fn loader<K, L>(&self) -> Result<DataLoader<K, L>, Error>
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        loader_of(self.inner.data, self.shared)
    }

    /// This request's dataloader registered under `name`.
    #[inline]
    pub fn loader_named<K, L>(&self, name: &str) -> Result<DataLoader<K, L>, Error>
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        named_loader_of(self.inner.data, self.shared, name)
    }

    /// The request's `extensions` map (from the GraphQL-over-HTTP body).
    #[inline]
    pub fn request_extensions(&self) -> Option<&'a OrderedMap<String, Value>> {
        if let Some(ext) = self.inner.data.get::<RequestExtensions>() {
            return Some(&ext.0);
        }
        Some(scope(self.inner.data).map_or(&EMPTY_EXTENSIONS, |s| &s.extensions))
    }

    /// The field being resolved.
    #[inline]
    pub fn field(&self) -> &'a FieldDef {
        self.inner.field_def
    }

    /// The object type the field belongs to.
    #[inline]
    pub fn parent_type(&self) -> &'a ObjectType {
        self.inner.parent_type
    }

    /// The executable schema.
    #[inline]
    pub fn schema(&self) -> &'a Schema {
        self.inner.schema
    }

    /// The response path of this field.
    #[inline]
    pub fn path(&self) -> &'a [PathSegment] {
        self.inner.path
    }

    /// Report an additional error below this field (e.g. for one item of a
    /// list, `&[PathSegment::Index(i)]`), mapped like a returned error.
    pub fn report_error_at(&self, relative_path: &[PathSegment], error: Error) {
        self.inner
            .add_error_at(relative_path, self.shared.policy.map(error));
    }

    /// The underlying `artemis-core` context.
    #[inline]
    pub const fn resolve_context(&self) -> &ResolveContext<'a> {
        &self.inner
    }
}

/// The context an entity resolver registered on [`crate::ServerBuilder`]
/// receives: `artemis-federation`'s [`EntityContext`] plus dependency
/// injection and dataloaders, as for [`Ctx`].
#[derive(Clone, Copy)]
pub struct EntityCtx<'a> {
    inner: EntityContext<'a>,
    shared: &'a Shared,
}

impl<'a> EntityCtx<'a> {
    pub(crate) const fn new(inner: EntityContext<'a>, shared: &'a Shared) -> Self {
        Self { inner, shared }
    }

    /// The entity type being resolved.
    #[inline]
    pub fn type_name(&self) -> &'a str {
        self.inner.type_name
    }

    /// An injected value of type `T` (request data, then application data).
    #[inline]
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        lookup::<T>(self.inner.data, &self.shared.app)
    }

    /// Like [`EntityCtx::data`], failing with an internal error when absent.
    #[inline]
    pub fn try_data<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.data::<T>().ok_or_else(missing_data::<T>)
    }

    /// An injected value as a shared `Arc<T>`.
    #[inline]
    pub fn data_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        lookup_arc::<T>(self.inner.data, &self.shared.app).ok_or_else(missing_data::<T>)
    }

    /// A subtree-scoped local context value of type `T`.
    #[inline]
    pub fn local<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.inner.local::<T>()
    }

    /// Like [`EntityCtx::local`], failing with an internal error when absent.
    #[inline]
    pub fn try_local<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.local::<T>().ok_or_else(missing_local::<T>)
    }

    /// A subtree-scoped local context value as a shared `Arc<T>`.
    #[inline]
    pub fn local_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.inner.local_arc::<T>().ok_or_else(missing_local::<T>)
    }

    /// The full subtree-scoped [`LocalContext`] inherited by `_entities`.
    #[inline]
    pub const fn local_context(&self) -> &'a LocalContext {
        self.inner.local_context
    }

    /// This request's dataloader for `L`.
    #[inline]
    pub fn loader<K, L>(&self) -> Result<DataLoader<K, L>, Error>
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        loader_of(self.inner.data, self.shared)
    }

    /// This request's dataloader registered under `name`.
    #[inline]
    pub fn loader_named<K, L>(&self, name: &str) -> Result<DataLoader<K, L>, Error>
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        named_loader_of(self.inner.data, self.shared, name)
    }

    /// Coerced operation variables.
    #[inline]
    pub fn variables(&self) -> &'a OrderedMap<String, Value> {
        self.inner.variables
    }

    /// The underlying `artemis-federation` context.
    #[inline]
    pub const fn entity_context(&self) -> &EntityContext<'a> {
        &self.inner
    }
}
