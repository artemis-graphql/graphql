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

use std::any::{TypeId, type_name};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use artemis_core::{
    BatchDispatcher, BoxFuture, Cancellation, FieldDef, LocalContext, ObjectField, ObjectType,
    OrderedMap, OwnedResolveContext, PathSegment, RequestData, ResolveContext, Schema, Value,
};
use artemis_dataloader::{BatchLoader, DataLoader};
use artemis_federation::EntityContext;

use crate::error::{Error, ErrorPolicy};
use crate::loaders::{LoaderFactory, LoaderKey, ScopedLoader};
use crate::sdl::FnvBuildHasher;
use crate::value::{FromValue, FromValueRef};

/// Small-table linear scan threshold for loader index lookup on [`Shared`].
const LOADER_HASH_THRESHOLD: usize = 8;

/// State shared by all requests of a server.
pub(crate) struct Shared {
    pub(crate) app: RequestData,
    pub(crate) policy: ErrorPolicy,
    pub(crate) loaders: Box<[LoaderFactory]>,
    /// Precomputed `(TypeId, slot_idx)` entries for typed loaders (built once
    /// at startup so requests never allocate a `TypeId` map or hash per lookup
    /// when a server has <= 8 typed loaders).
    typed_loaders: Box<[(TypeId, usize)]>,
    typed_loader_map: Option<HashMap<TypeId, usize, FnvBuildHasher>>,
    /// Precomputed `(name, slot_idx)` entries for named loaders (built once at
    /// startup so requests never clone loader names or allocate a `by_name` map).
    named_loaders: Box<[(String, usize)]>,
    named_loader_map: Option<HashMap<String, usize, FnvBuildHasher>>,
}

impl Shared {
    pub(crate) fn new(app: RequestData, policy: ErrorPolicy, loaders: Vec<LoaderFactory>) -> Self {
        let mut typed = Vec::new();
        let mut named = Vec::new();
        for (idx, factory) in loaders.iter().enumerate() {
            match &factory.key {
                LoaderKey::Type(id, _) => typed.push((*id, idx)),
                LoaderKey::Named(name) => named.push((name.clone(), idx)),
            }
        }
        let typed_loader_map = (typed.len() > LOADER_HASH_THRESHOLD).then(|| {
            let mut m = HashMap::with_capacity_and_hasher(typed.len(), FnvBuildHasher);
            for &(id, idx) in &typed {
                m.insert(id, idx);
            }
            m
        });
        let named_loader_map = (named.len() > LOADER_HASH_THRESHOLD).then(|| {
            let mut m = HashMap::with_capacity_and_hasher(named.len(), FnvBuildHasher);
            for (name, idx) in &named {
                m.insert(name.clone(), *idx);
            }
            m
        });
        Self {
            app,
            policy,
            loaders: loaders.into_boxed_slice(),
            typed_loaders: typed.into_boxed_slice(),
            typed_loader_map,
            named_loaders: named.into_boxed_slice(),
            named_loader_map,
        }
    }

    #[inline]
    fn typed_loader_idx<L>(&self) -> Option<usize>
    where
        L: BatchLoader + 'static,
    {
        let id = TypeId::of::<DataLoader<L>>();
        if let Some(map) = &self.typed_loader_map {
            return map.get(&id).copied();
        }
        for &(entry_id, idx) in &self.typed_loaders {
            if entry_id == id {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    fn named_loader_idx(&self, name: &str) -> Option<usize> {
        if let Some(map) = &self.named_loader_map {
            return map.get(name).copied();
        }
        for (entry_name, idx) in &self.named_loaders {
            if entry_name == name {
                return Some(*idx);
            }
        }
        None
    }

    /// Fresh per-request loader instances in registration order.
    pub(crate) fn new_scoped_loaders(&self, data: &RequestData) -> Box<[Box<dyn ScopedLoader>]> {
        let mut out = Vec::with_capacity(self.loaders.len());
        for factory in &self.loaders {
            out.push(factory.create(data));
        }
        out.into_boxed_slice()
    }
}

/// Lightweight per-request extensions storage inserted into [`RequestData`]
/// when the server has no dataloaders (avoids allocating `OnceLock<...>`
/// inside [`RequestScope`]).
pub(crate) struct RequestExtensions(pub(crate) OrderedMap<String, Value>);

/// Per-request state the server injects into [`RequestData`] when the server
/// has dataloaders.
///
/// The loader instances are instantiated lazily on the first [`Ctx::loader`]
/// or [`EntityCtx::loader`] call so requests and subscription events that touch
/// no dataloader pay zero loader allocations, and idle subscriptions whose
/// subscribe resolver uses no loader retain none.
///
/// It is also the request's [`BatchDispatcher`]: `artemis-core`'s executor
/// calls it whenever the frontier of resolvers has yielded with loads
/// queued, so each level of the query becomes one batch per loader.
pub(crate) struct RequestScope {
    loaders: OnceLock<Box<[Box<dyn ScopedLoader>]>>,
    pub(crate) extensions: Option<Arc<OrderedMap<String, Value>>>,
}

impl RequestScope {
    #[inline]
    pub(crate) fn new(extensions: OrderedMap<String, Value>) -> Self {
        Self {
            loaders: OnceLock::new(),
            extensions: (!extensions.is_empty()).then(|| Arc::new(extensions)),
        }
    }

    #[inline]
    pub(crate) const fn with_shared_extensions(
        extensions: Option<Arc<OrderedMap<String, Value>>>,
    ) -> Self {
        Self {
            loaders: OnceLock::new(),
            extensions,
        }
    }

    #[inline]
    fn loaders(&self, shared: &Shared, data: &RequestData) -> &[Box<dyn ScopedLoader>] {
        self.loaders.get_or_init(|| shared.new_scoped_loaders(data))
    }
}

static EMPTY_EXTENSIONS: OrderedMap<String, Value> = OrderedMap::new();

/// Polls multiple concurrent loader dispatch futures to completion and sums
/// their dispatched key counts.
struct JoinAllSum<'a> {
    futs: Vec<Option<BoxFuture<'a, usize>>>,
    total: usize,
}

impl Future for JoinAllSum<'_> {
    type Output = usize;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut pending = false;
        for slot in &mut this.futs {
            if let Some(fut) = slot {
                match fut.as_mut().poll(cx) {
                    Poll::Ready(n) => {
                        this.total += n;
                        *slot = None;
                    }
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(this.total)
        }
    }
}

impl BatchDispatcher for RequestScope {
    #[inline]
    fn has_pending(&self) -> bool {
        self.loaders
            .get()
            .is_some_and(|loaders| loaders.iter().any(|l| l.has_pending()))
    }

    fn dispatch(&self) -> BoxFuture<'_, usize> {
        let Some(loaders) = self.loaders.get() else {
            return Box::pin(std::future::ready(0));
        };
        let mut first: Option<&dyn ScopedLoader> = None;
        let mut futs: Option<Vec<Option<BoxFuture<'_, usize>>>> = None;
        for loader in loaders {
            if loader.has_pending() {
                if let Some(vec) = &mut futs {
                    vec.push(Some(loader.dispatch_boxed()));
                } else if let Some(prev) = first.take() {
                    let mut vec = Vec::with_capacity(loaders.len());
                    vec.push(Some(prev.dispatch_boxed()));
                    vec.push(Some(loader.dispatch_boxed()));
                    futs = Some(vec);
                } else {
                    first = Some(loader.as_ref());
                }
            }
        }
        if let Some(futs) = futs {
            Box::pin(JoinAllSum { futs, total: 0 })
        } else if let Some(loader) = first {
            // Single pending loader (the common case per GraphQL level): return
            // its dispatch future directly without an extra outer `Box::pin`.
            loader.dispatch_boxed()
        } else {
            Box::pin(std::future::ready(0))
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
fn wrong_parent_type<T>(parent_type: &str, field: &str, actual: &Value) -> Error {
    let got = match actual {
        Value::Typed(obj) => format!("typed object `{}`", obj.type_name()),
        Value::Object(_) => "raw GraphQL object `Value::Object`".to_owned(),
        Value::Null => "null".to_owned(),
        _ => "non-object value".to_owned(),
    };
    Error::internal_message(format!(
        "parent of {parent_type}.{field} is not `{}` (got {got})",
        type_name::<T>()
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
fn loader_of<L>(data: &RequestData, shared: &Shared) -> Result<DataLoader<L>, Error>
where
    L: BatchLoader + 'static,
{
    let idx = shared
        .typed_loader_idx::<L>()
        .ok_or_else(missing_loader::<L>)?;
    let s = scope(data).ok_or_else(missing_loader::<L>)?;
    s.loaders(shared, data)[idx]
        .as_any()
        .downcast_ref::<DataLoader<L>>()
        .cloned()
        .ok_or_else(missing_loader::<L>)
}

#[inline]
fn named_loader_of<L>(
    data: &RequestData,
    shared: &Shared,
    name: &str,
) -> Result<DataLoader<L>, Error>
where
    L: BatchLoader + 'static,
{
    let idx = shared
        .named_loader_idx(name)
        .ok_or_else(|| missing_named_loader::<L>(name))?;
    let s = scope(data).ok_or_else(|| missing_named_loader::<L>(name))?;
    s.loaders(shared, data)[idx]
        .as_any()
        .downcast_ref::<DataLoader<L>>()
        .cloned()
        .ok_or_else(|| missing_named_loader::<L>(name))
}

enum CtxInner<'a> {
    Borrowed(&'a ResolveContext<'a>),
    Owned(&'a OwnedResolveContext<'a>),
}

impl<'a> CtxInner<'a> {
    #[inline]
    const fn parent(&self) -> &'a Value {
        match self {
            Self::Borrowed(c) => c.parent,
            Self::Owned(c) => c.parent(),
        }
    }

    #[inline]
    const fn parent_type(&self) -> &'a ObjectType {
        match self {
            Self::Borrowed(c) => c.parent_type,
            Self::Owned(c) => c.parent_type(),
        }
    }

    #[inline]
    const fn field_def(&self) -> &'a FieldDef {
        match self {
            Self::Borrowed(c) => c.field_def,
            Self::Owned(c) => c.field_def(),
        }
    }

    #[inline]
    const fn schema(&self) -> &'a Schema {
        match self {
            Self::Borrowed(c) => c.schema,
            Self::Owned(c) => c.schema(),
        }
    }

    #[inline]
    const fn arguments(&self) -> &'a OrderedMap<String, Value> {
        match self {
            Self::Borrowed(c) => c.arguments,
            Self::Owned(c) => c.arguments(),
        }
    }

    #[inline]
    fn arg(&self, name: &str) -> Option<&'a Value> {
        match self {
            Self::Borrowed(c) => c.arg(name),
            Self::Owned(c) => c.arg(name),
        }
    }

    #[inline]
    const fn data(&self) -> &'a RequestData {
        match self {
            Self::Borrowed(c) => c.data,
            Self::Owned(c) => c.data(),
        }
    }

    #[inline]
    const fn local_context(&self) -> &'a LocalContext {
        match self {
            Self::Borrowed(c) => c.local_context,
            Self::Owned(c) => c.local_context(),
        }
    }

    #[inline]
    fn path(&self) -> &'a [PathSegment] {
        match self {
            Self::Borrowed(c) => c.path,
            Self::Owned(c) => c.path(),
        }
    }

    #[inline]
    fn add_error_at(&self, relative_path: &[PathSegment], error: artemis_core::FieldError) {
        match self {
            Self::Borrowed(c) => c.add_error_at(relative_path, error),
            Self::Owned(c) => c.add_error_at(relative_path, error),
        }
    }
}

/// The context a resolver registered on [`crate::ServerBuilder`] receives.
///
/// It wraps `artemis-core`'s [`ResolveContext`] (reachable with
/// [`Ctx::resolve_context`]) and adds typed argument extraction, dependency
/// injection, and per-request dataloaders.
///
/// # Accessor naming
///
/// Every lookup on `Ctx` and [`EntityCtx`] follows one rule:
///
/// - **Bare name** (`arg`, `parent`, `parent_field`, `data`, `local`, `loader`):
///   typed lookup returning `Result<_, Error>`, ready for `?`.
/// - **`_ref`** (`arg_ref`, `parent_field_ref`): borrows via [`FromValueRef`]
///   without allocating, returning `Result<_, Error>`.
/// - **`_value`** (`arg_value`, `parent_field_value`, `parent_value`): raw
///   [`Value`] without typed conversion (`Option<&Value>` for a named lookup,
///   `&Value` for the whole parent).
/// - **`_arc`** (`data_arc`, `local_arc`, `parent_arc`): cloned `Arc<T>` (for
///   moving into an `async move` block), returning `Result<Arc<T>, Error>`.
/// - **`_opt`** (`data_opt`, `local_opt`): returns `Option` instead of failing
///   when absent.
/// - **`_named`** (`loader_named`): looks up a loader registered under a string
///   name.
pub struct Ctx<'a> {
    inner: CtxInner<'a>,
    shared: &'a Shared,
}

impl<'a> Ctx<'a> {
    pub(crate) const fn new(inner: &'a ResolveContext<'a>, shared: &'a Shared) -> Self {
        Self {
            inner: CtxInner::Borrowed(inner),
            shared,
        }
    }

    pub(crate) const fn from_owned(inner: &'a OwnedResolveContext<'a>, shared: &'a Shared) -> Self {
        Self {
            inner: CtxInner::Owned(inner),
            shared,
        }
    }

    /// The parent object's raw [`Value`] (`Value::Null` for root fields).
    #[inline]
    pub const fn parent_value(&self) -> &'a Value {
        self.inner.parent()
    }

    /// A field of the parent object value as a raw [`Value`].
    #[inline]
    pub fn parent_field_value(&self, name: &str) -> Option<&'a Value> {
        self.inner.parent().as_object().and_then(|o| o.get(name))
    }

    /// A field of the parent object value converted to `T`. Works on both raw
    /// `Value::Object` parents and typed [`artemis_core::TypedObject`] parents.
    #[inline]
    pub fn parent_field<T: FromValue>(&self, name: &str) -> Result<T, Error> {
        match self.inner.parent() {
            Value::Object(o) => match o.get(name) {
                Some(v) => T::from_value(v),
                None => T::absent().ok_or_else(|| {
                    missing_parent_field(
                        &self.inner.parent_type().name,
                        &self.inner.field_def().name,
                        name,
                    )
                }),
            },
            Value::Typed(obj) => match obj.field(name) {
                Some(ObjectField::Value(v)) => T::from_value(v),
                Some(other) => T::from_value(&other.into_value()),
                None => T::absent().ok_or_else(|| {
                    missing_parent_field(
                        &self.inner.parent_type().name,
                        &self.inner.field_def().name,
                        name,
                    )
                }),
            },
            _ => T::absent().ok_or_else(|| {
                missing_parent_field(
                    &self.inner.parent_type().name,
                    &self.inner.field_def().name,
                    name,
                )
            }),
        }
    }

    /// A field of the parent object value borrowed as `T` without allocating.
    /// Works on both raw `Value::Object` parents and typed
    /// [`artemis_core::TypedObject`] parents.
    #[inline]
    pub fn parent_field_ref<T: FromValueRef<'a>>(&self, name: &str) -> Result<T, Error> {
        match self.inner.parent() {
            Value::Object(o) => match o.get(name) {
                Some(v) => T::from_value_ref(v),
                None => T::absent().ok_or_else(|| {
                    missing_parent_field(
                        &self.inner.parent_type().name,
                        &self.inner.field_def().name,
                        name,
                    )
                }),
            },
            Value::Typed(obj) => match obj.field(name) {
                Some(field) => T::from_object_field(field),
                None => T::absent().ok_or_else(|| {
                    missing_parent_field(
                        &self.inner.parent_type().name,
                        &self.inner.field_def().name,
                        name,
                    )
                }),
            },
            _ => T::absent().ok_or_else(|| {
                missing_parent_field(
                    &self.inner.parent_type().name,
                    &self.inner.field_def().name,
                    name,
                )
            }),
        }
    }

    /// Borrow the typed parent object of concrete Rust type `T` in O(1)
    /// without allocating or deserializing.
    ///
    /// Succeeds when the parent resolver returned `T` (or `Arc<T>`) for a type
    /// implementing [`artemis_core::TypedObject`] (such as
    /// `#[derive(SimpleObject)]`), and returns an internal error otherwise.
    #[inline]
    pub fn parent<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.inner.parent().downcast_ref::<T>().ok_or_else(|| {
            wrong_parent_type::<T>(
                &self.inner.parent_type().name,
                &self.inner.field_def().name,
                self.inner.parent(),
            )
        })
    }

    /// Clone the shared `Arc<T>` handle to the typed parent object in O(1)
    /// without cloning `T` (for moving into an `async move` block).
    #[inline]
    pub fn parent_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.inner.parent().downcast_arc::<T>().ok_or_else(|| {
            wrong_parent_type::<T>(
                &self.inner.parent_type().name,
                &self.inner.field_def().name,
                self.inner.parent(),
            )
        })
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
    pub const fn args(&self) -> &'a OrderedMap<String, Value> {
        self.inner.arguments()
    }

    /// An injected value of type `T`: request data first, then application
    /// data, failing with an internal error when absent.
    #[inline]
    pub fn data<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.data_opt::<T>().ok_or_else(missing_data::<T>)
    }

    /// Like [`Ctx::data`], returning `None` when absent.
    #[inline]
    pub fn data_opt<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        lookup::<T>(self.inner.data(), &self.shared.app)
    }

    /// An injected value as a shared `Arc<T>` (for moving into an async
    /// block).
    #[inline]
    pub fn data_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        lookup_arc::<T>(self.inner.data(), &self.shared.app).ok_or_else(missing_data::<T>)
    }

    /// A subtree-scoped local context value of type `T`, inherited from an
    /// ancestor field returning [`crate::WithLocal`] (or from
    /// [`crate::Request::local`]), failing with an internal error when absent.
    #[inline]
    pub fn local<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.local_opt::<T>().ok_or_else(missing_local::<T>)
    }

    /// Like [`Ctx::local`], returning `None` when absent.
    #[inline]
    pub fn local_opt<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.inner.local_context().get::<T>()
    }

    /// A subtree-scoped local context value as a shared `Arc<T>` (for moving
    /// into an async block).
    #[inline]
    pub fn local_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.inner
            .local_context()
            .get_arc::<T>()
            .ok_or_else(missing_local::<T>)
    }

    /// The full subtree-scoped [`LocalContext`] inherited by this field.
    #[inline]
    pub const fn local_context(&self) -> &'a LocalContext {
        self.inner.local_context()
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
    pub fn loader<L>(&self) -> Result<DataLoader<L>, Error>
    where
        L: BatchLoader + 'static,
    {
        loader_of(self.inner.data(), self.shared)
    }

    /// This request's dataloader registered under `name`.
    #[inline]
    pub fn loader_named<L>(&self, name: &str) -> Result<DataLoader<L>, Error>
    where
        L: BatchLoader + 'static,
    {
        named_loader_of(self.inner.data(), self.shared, name)
    }

    /// The request's `extensions` map (from the GraphQL-over-HTTP body).
    #[inline]
    pub fn request_extensions(&self) -> Option<&'a OrderedMap<String, Value>> {
        let data = self.inner.data();
        if let Some(ext) = data.get::<RequestExtensions>() {
            return Some(&ext.0);
        }
        Some(
            scope(data)
                .and_then(|s| s.extensions.as_deref())
                .unwrap_or(&EMPTY_EXTENSIONS),
        )
    }

    /// The field being resolved.
    #[inline]
    pub const fn field(&self) -> &'a FieldDef {
        self.inner.field_def()
    }

    /// The object type the field belongs to.
    #[inline]
    pub const fn parent_type(&self) -> &'a ObjectType {
        self.inner.parent_type()
    }

    /// The executable schema.
    #[inline]
    pub const fn schema(&self) -> &'a Schema {
        self.inner.schema()
    }

    /// The response path of this field.
    #[inline]
    pub fn path(&self) -> &'a [PathSegment] {
        self.inner.path()
    }

    /// Report an additional error below this field (e.g. for one item of a
    /// list, `&[PathSegment::Index(i)]`), mapped like a returned error.
    pub fn report_error_at(&self, relative_path: &[PathSegment], error: Error) {
        self.inner
            .add_error_at(relative_path, self.shared.policy.map(error));
    }

    /// The underlying `artemis-core` context.
    #[inline]
    pub fn resolve_context(&self) -> ResolveContext<'_> {
        match &self.inner {
            CtxInner::Borrowed(c) => ResolveContext {
                schema: c.schema,
                parent: c.parent,
                parent_type: c.parent_type,
                field_def: c.field_def,
                field_node: c.field_node,
                field_nodes: c.field_nodes,
                arguments: c.arguments,
                variables: c.variables,
                path: c.path,
                data: c.data,
                local_context: c.local_context,
                operation: c.operation,
                fragments: c.fragments,
                errors: c.errors,
            },
            CtxInner::Owned(c) => c.as_resolve_context(),
        }
    }

    /// Cooperative cancellation and deadline handle for this request, if a
    /// timeout or deadline is active.
    #[inline]
    pub fn cancellation(&self) -> Option<&'a Cancellation> {
        self.inner.data().get::<Cancellation>()
    }

    /// Absolute deadline for this request, if a timeout is configured.
    #[inline]
    pub fn deadline(&self) -> Option<Instant> {
        self.cancellation().and_then(Cancellation::deadline)
    }

    /// Remaining time until this request's deadline (`Some(Duration::ZERO)`
    /// once cancelled or expired, `None` if no timeout is configured).
    ///
    /// Pass this to downstream SQL queries, HTTP clients, or gRPC calls so
    /// downstream services abort work on the same budget.
    #[inline]
    pub fn remaining_timeout(&self) -> Option<Duration> {
        self.cancellation().and_then(Cancellation::remaining)
    }

    /// Return `true` if this request has been cancelled or its deadline has
    /// elapsed.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancellation().is_some_and(Cancellation::is_cancelled)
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

    /// An injected value of type `T` (request data, then application data),
    /// failing with an internal error when absent.
    #[inline]
    pub fn data<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.data_opt::<T>().ok_or_else(missing_data::<T>)
    }

    /// Like [`EntityCtx::data`], returning `None` when absent.
    #[inline]
    pub fn data_opt<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        lookup::<T>(self.inner.data, &self.shared.app)
    }

    /// An injected value as a shared `Arc<T>`.
    #[inline]
    pub fn data_arc<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        lookup_arc::<T>(self.inner.data, &self.shared.app).ok_or_else(missing_data::<T>)
    }

    /// A subtree-scoped local context value of type `T`, failing with an
    /// internal error when absent.
    #[inline]
    pub fn local<T: Send + Sync + 'static>(&self) -> Result<&'a T, Error> {
        self.local_opt::<T>().ok_or_else(missing_local::<T>)
    }

    /// Like [`EntityCtx::local`], returning `None` when absent.
    #[inline]
    pub fn local_opt<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.inner.local::<T>()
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
    pub fn loader<L>(&self) -> Result<DataLoader<L>, Error>
    where
        L: BatchLoader + 'static,
    {
        loader_of(self.inner.data, self.shared)
    }

    /// This request's dataloader registered under `name`.
    #[inline]
    pub fn loader_named<L>(&self, name: &str) -> Result<DataLoader<L>, Error>
    where
        L: BatchLoader + 'static,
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

    /// Cooperative cancellation and deadline handle for this request, if a
    /// timeout or deadline is active.
    #[inline]
    pub fn cancellation(&self) -> Option<&'a Cancellation> {
        self.inner.data.get::<Cancellation>()
    }

    /// Absolute deadline for this request, if a timeout is configured.
    #[inline]
    pub fn deadline(&self) -> Option<Instant> {
        self.cancellation().and_then(Cancellation::deadline)
    }

    /// Remaining time until this request's deadline (`Some(Duration::ZERO)`
    /// once cancelled or expired, `None` if no timeout is configured).
    #[inline]
    pub fn remaining_timeout(&self) -> Option<Duration> {
        self.cancellation().and_then(Cancellation::remaining)
    }

    /// Return `true` if this request has been cancelled or its deadline has
    /// elapsed.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancellation().is_some_and(Cancellation::is_cancelled)
    }
}
