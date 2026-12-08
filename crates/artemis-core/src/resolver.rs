//! Dynamic resolver interfaces (`FieldResolver`, `TypeResolver`) and request-scoped
//! context data, mirroring `graphql-java`'s `DataFetcher` architecture.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use artemis_parser as ast;

use crate::error::{ErrorSink, FieldError, PathSegment};
use crate::incremental::list_stream::{
    AsyncListStreamer, CollectListStream, ItemStream, ListStreamResolver, SyncListStreamer,
};
use crate::local_context::{LocalContext, ResolvedValue};
use crate::map::OrderedMap;
use crate::subscription::{AsyncSubscriber, EventStream, SubscriptionResolver, SyncSubscriber};
use crate::types::{FieldDef, ObjectType, Schema};
use crate::value::{ObjectField, Value};

/// Heap-allocated, `Send` boxed future used for async resolvers and batch dispatch.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Return value of [`FieldResolver::resolve`].
///
/// Synchronous resolvers return [`ResolveFuture::Ready`] with zero heap allocation,
/// while async resolvers return [`ResolveFuture::Pending`].
pub enum ResolveFuture<'a> {
    /// Immediately resolved value or error (no boxing or polling overhead).
    Ready(Result<ResolvedValue, FieldError>),
    /// Asynchronous future producing a value or error.
    Pending(BoxFuture<'a, Result<ResolvedValue, FieldError>>),
}

impl<'a> ResolveFuture<'a> {
    /// Wrap a synchronous result without heap allocation. Accepts either a
    /// plain [`Value`] or a [`ResolvedValue`] carrying local context.
    #[inline]
    pub fn ready<V: Into<ResolvedValue>>(result: Result<V, FieldError>) -> Self {
        Self::Ready(result.map(Into::into))
    }

    /// Wrap a synchronous [`Value`] result without heap allocation.
    #[inline]
    pub fn ready_value(result: Result<Value, FieldError>) -> Self {
        match result {
            Ok(v) => Self::Ready(Ok(ResolvedValue::new(v))),
            Err(e) => Self::Ready(Err(e)),
        }
    }

    /// Wrap an async future producing a [`ResolvedValue`].
    #[inline]
    pub fn pending<F>(fut: F) -> Self
    where
        F: Future<Output = Result<ResolvedValue, FieldError>> + Send + 'a,
    {
        Self::Pending(Box::pin(fut))
    }

    /// Wrap an async future producing a plain [`Value`].
    #[inline]
    pub fn pending_value<F>(fut: F) -> Self
    where
        F: Future<Output = Result<Value, FieldError>> + Send + 'a,
    {
        Self::Pending(Box::pin(async move { fut.await.map(ResolvedValue::new) }))
    }

    /// Transform the resolved output synchronously when already ready, or after
    /// the inner future completes when pending.
    #[inline]
    pub fn map<F>(self, f: F) -> Self
    where
        F: FnOnce(Result<ResolvedValue, FieldError>) -> Result<ResolvedValue, FieldError>
            + Send
            + 'a,
    {
        match self {
            Self::Ready(res) => Self::Ready(f(res)),
            Self::Pending(fut) => Self::Pending(Box::pin(async move { f(fut.await) })),
        }
    }

    /// Transform only the [`Value`] of the resolved output while preserving any
    /// attached [`crate::LocalContextTree`].
    #[inline]
    pub fn map_value<F>(self, f: F) -> Self
    where
        F: FnOnce(Result<Value, FieldError>) -> Result<Value, FieldError> + Send + 'a,
    {
        self.map(move |res| match res {
            Ok(ResolvedValue {
                value,
                local_context,
            }) => f(Ok(value)).map(|v| ResolvedValue::with_tree(v, local_context)),
            Err(e) => f(Err(e)).map(ResolvedValue::new),
        })
    }
}

impl Future for ResolveFuture<'_> {
    type Output = Result<ResolvedValue, FieldError>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this {
            Self::Ready(_) => {
                let Self::Ready(res) =
                    std::mem::replace(this, Self::Ready(Ok(ResolvedValue::new(Value::Null))))
                else {
                    unreachable!()
                };
                Poll::Ready(res)
            }
            Self::Pending(fut) => fut.as_mut().poll(cx),
        }
    }
}

/// Request-scoped heterogeneous context container (e.g. auth claims, DB pool,
/// `LoaderRegistry`), indexed by concrete Rust [`TypeId`].
#[derive(Default, Clone)]
pub struct RequestData {
    entries: OrderedMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for RequestData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestData")
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

impl RequestData {
    /// Create an empty `RequestData` map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a value of type `T`, replacing any existing value of the same type.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) -> &mut Self {
        self.entries.insert(TypeId::of::<T>(), Arc::new(value));
        self
    }

    /// Insert an already `Arc`-wrapped value of type `T`.
    pub fn insert_arc<T: Send + Sync + 'static>(&mut self, value: Arc<T>) -> &mut Self {
        self.entries.insert(TypeId::of::<T>(), value);
        self
    }

    /// Builder-style variant of [`RequestData::insert`].
    pub fn with<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.insert(value);
        self
    }

    /// Builder-style variant of [`RequestData::insert_arc`].
    pub fn with_arc<T: Send + Sync + 'static>(mut self, value: Arc<T>) -> Self {
        self.insert_arc(value);
        self
    }

    /// Retrieve a reference to a stored value of type `T`.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.entries
            .get(&TypeId::of::<T>())
            .and_then(|arc| arc.downcast_ref::<T>())
    }

    /// Retrieve a cloned `Arc<T>` for a stored value of type `T`.
    pub fn get_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.entries
            .get(&TypeId::of::<T>())
            .and_then(|arc| Arc::clone(arc).downcast::<T>().ok())
    }
}

/// Execution context passed to every [`FieldResolver::resolve`] invocation.
pub struct ResolveContext<'a> {
    /// The GraphQL schema being executed against.
    pub schema: &'a Schema,
    /// The resolved parent value (`Value::Null` or root value at operation root).
    pub parent: &'a Value,
    /// The concrete parent object type definition.
    pub parent_type: &'a ObjectType,
    /// The schema field definition being resolved.
    pub field_def: &'a FieldDef,
    /// The primary AST field node (first in source order).
    pub field_node: &'a ast::Field,
    /// All merged AST field nodes contributing to this response field.
    pub field_nodes: &'a [&'a ast::Field],
    /// Coerced field arguments (including defaults).
    pub arguments: &'a OrderedMap<String, Value>,
    /// Coerced operation variables.
    pub variables: &'a OrderedMap<String, Value>,
    /// Current response path to this field.
    pub path: &'a [PathSegment],
    /// Request-scoped dependency-injection / context data.
    pub data: &'a RequestData,
    /// Subtree-scoped local context inherited from ancestor fields (and any
    /// initial local context on [`crate::ExecutionRequest`]).
    pub local_context: &'a LocalContext,
    /// The operation definition being executed.
    pub operation: &'a ast::OperationDefinition,
    /// Named fragment definitions in the document.
    pub fragments: &'a HashMap<String, &'a ast::FragmentDefinition>,
    /// Execution-scoped error collector for errors beyond the resolver's own
    /// result (see [`ResolveContext::add_error_at`]).
    pub errors: &'a ErrorSink<'a>,
}

impl<'a> ResolveContext<'a> {
    /// Look up a coerced field argument by name.
    #[inline]
    pub fn arg(&self, name: &str) -> Option<&'a Value> {
        self.arguments.get(name)
    }

    /// Look up a request-scoped context value by type.
    #[inline]
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.data.get::<T>()
    }

    /// Look up a cloned `Arc<T>` from request-scoped context data.
    #[inline]
    pub fn data_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.data.get_arc::<T>()
    }

    /// Look up a subtree-scoped local context value by type.
    #[inline]
    pub fn local<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.local_context.get::<T>()
    }

    /// Look up a cloned `Arc<T>` from subtree-scoped local context.
    #[inline]
    pub fn local_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.local_context.get_arc::<T>()
    }

    /// Report an additional error located at this field, at the response path
    /// of this field extended by `relative_path`.
    ///
    /// This lets a list-returning resolver fail individual items: return
    /// `Value::Null` for the failed (nullable) item and report its error at
    /// `[PathSegment::Index(i)]`, e.g. `["_entities", 3]`.
    pub fn add_error_at(&self, relative_path: &[PathSegment], error: FieldError) {
        let mut path = Vec::with_capacity(self.path.len() + relative_path.len());
        path.extend_from_slice(self.path);
        path.extend_from_slice(relative_path);
        self.errors
            .push_field_error(error, self.field_node.span, path);
    }
}

/// Owned AST field-node list for [`OwnedResolveContext`], staying
/// allocation-free for the common single-node case.
#[derive(Clone)]
pub(crate) enum OwnedFieldNodes<'a> {
    One(&'a ast::Field),
    // Boxed to keep `OwnedFieldNodes` 16 bytes on the common `One` path inside `OwnedResolveContext`.
    #[allow(clippy::box_collection)]
    Many(Box<Vec<&'a ast::Field>>),
}

impl<'a> OwnedFieldNodes<'a> {
    #[inline]
    pub(crate) fn first(&self) -> &'a ast::Field {
        match self {
            Self::One(f) => f,
            Self::Many(v) => v[0],
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[&'a ast::Field] {
        match self {
            Self::One(f) => std::slice::from_ref(f),
            Self::Many(v) => v.as_slice(),
        }
    }
}

/// Single borrowed response-path segment referencing an AST response name or list index.
#[derive(Clone, Copy)]
pub(crate) enum BorrowedPathSeg<'a> {
    Field(&'a str),
    Index(usize),
}

/// Default inline capacity of [`SavedPath`] for detached async continuations.
pub(crate) const SAVED_PATH_INLINE_CAP: usize = 3;

/// Inline capacity of [`OwnedResolveContext`]'s path snapshot: covers two-level
/// list traversals such as `["posts", i, "author", "org"]` with zero heap
/// allocation without growing detached-closure continuations.
pub(crate) const OWNED_CTX_PATH_INLINE_CAP: usize = 4;

/// Zero-allocation snapshot of a response path for depths `<= N`, spilling to
/// the heap only for deeper async continuations.
pub(crate) enum SavedPath<'a, const N: usize = SAVED_PATH_INLINE_CAP> {
    Inline {
        len: u8,
        segs: [BorrowedPathSeg<'a>; N],
    },
    Heap(Vec<BorrowedPathSeg<'a>>),
}

impl<'a, const N: usize> SavedPath<'a, N> {
    #[inline]
    pub(crate) fn from_borrowed_slice(slice: &[BorrowedPathSeg<'a>]) -> Self {
        if slice.len() <= N {
            let mut segs = [BorrowedPathSeg::Index(0); N];
            segs[..slice.len()].copy_from_slice(slice);
            #[allow(clippy::cast_possible_truncation)]
            Self::Inline {
                len: slice.len() as u8,
                segs,
            }
        } else {
            Self::Heap(slice.to_vec())
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[BorrowedPathSeg<'a>] {
        match self {
            Self::Inline { len, segs } => &segs[..usize::from(*len)],
            Self::Heap(v) => v.as_slice(),
        }
    }

    pub(crate) fn to_vec(&self) -> Vec<PathSegment> {
        let slice = self.as_slice();
        let mut out = Vec::with_capacity(slice.len());
        for seg in slice {
            match *seg {
                BorrowedPathSeg::Field(name) => out.push(PathSegment::Field(name.to_owned())),
                BorrowedPathSeg::Index(idx) => out.push(PathSegment::Index(idx)),
            }
        }
        out
    }

    #[inline]
    pub(crate) fn into_default_cap(self) -> SavedPath<'a, SAVED_PATH_INLINE_CAP> {
        match self {
            Self::Inline { len, segs } => SavedPath::from_borrowed_slice(&segs[..usize::from(len)]),
            Self::Heap(v) => SavedPath::Heap(v),
        }
    }
}

/// Execution context that owns the per-field values (`parent`, `arguments`,
/// `local_context`) and an inline response-path snapshot so an async
/// [`FieldResolver`] whose future borrows [`ResolveContext`] can move it into
/// one `async move` future via [`FieldResolver::resolve_owned`], staying on
/// the executor's single-box detached list-join path without allocating a
/// `Vec<PathSegment>` unless [`OwnedResolveContext::path`] is read.
pub struct OwnedResolveContext<'a> {
    pub(crate) exec: &'a crate::executor::ExecCtx<'a>,
    pub(crate) parent: Value,
    pub(crate) parent_type: &'a ObjectType,
    pub(crate) field_def: &'a FieldDef,
    pub(crate) field_nodes: OwnedFieldNodes<'a>,
    pub(crate) arguments: OrderedMap<String, Value>,
    pub(crate) saved_path: SavedPath<'a, OWNED_CTX_PATH_INLINE_CAP>,
    // Double-boxed to keep `path_cache` 16 bytes (instead of 24–32) while unpopulated.
    #[allow(clippy::box_collection)]
    pub(crate) path_cache: OnceLock<Box<Vec<PathSegment>>>,
    pub(crate) local_context: LocalContext,
}

impl<'a> OwnedResolveContext<'a> {
    /// The GraphQL schema being executed against.
    #[inline]
    pub const fn schema(&self) -> &'a Schema {
        self.exec.schema
    }

    /// The resolved parent value.
    #[inline]
    pub const fn parent(&self) -> &Value {
        &self.parent
    }

    /// The concrete parent object type definition.
    #[inline]
    pub const fn parent_type(&self) -> &'a ObjectType {
        self.parent_type
    }

    /// The schema field definition being resolved.
    #[inline]
    pub const fn field_def(&self) -> &'a FieldDef {
        self.field_def
    }

    /// All coerced field arguments.
    #[inline]
    pub const fn arguments(&self) -> &OrderedMap<String, Value> {
        &self.arguments
    }

    /// Look up a coerced field argument by name.
    #[inline]
    pub fn arg(&self, name: &str) -> Option<&Value> {
        self.arguments.get(name)
    }

    /// Request-scoped dependency-injection / context data.
    #[inline]
    pub const fn data(&self) -> &'a RequestData {
        self.exec.data
    }

    /// Subtree-scoped local context inherited from ancestor fields.
    #[inline]
    pub const fn local_context(&self) -> &LocalContext {
        &self.local_context
    }

    /// Current response path to this field (materialized lazily on first call).
    #[inline]
    pub fn path(&self) -> &[PathSegment] {
        self.path_cache
            .get_or_init(|| Box::new(self.saved_path.to_vec()))
            .as_slice()
    }

    /// Report an additional error located at this field extended by
    /// `relative_path` (see [`ResolveContext::add_error_at`]).
    pub fn add_error_at(&self, relative_path: &[PathSegment], error: FieldError) {
        let base = self.path();
        let mut path = Vec::with_capacity(base.len() + relative_path.len());
        path.extend_from_slice(base);
        path.extend_from_slice(relative_path);
        self.exec
            .errors
            .push_field_error(error, self.field_nodes.first().span, path);
    }

    /// Borrow a [`ResolveContext`] referencing the fields owned by `self`.
    #[inline]
    pub fn as_resolve_context(&self) -> ResolveContext<'_> {
        ResolveContext {
            schema: self.exec.schema,
            parent: &self.parent,
            parent_type: self.parent_type,
            field_def: self.field_def,
            field_node: self.field_nodes.first(),
            field_nodes: self.field_nodes.as_slice(),
            arguments: &self.arguments,
            variables: self.exec.variables,
            path: self.path(),
            data: self.exec.data,
            local_context: &self.local_context,
            operation: self.exec.operation,
            fragments: self.exec.fragments,
            errors: &self.exec.errors,
        }
    }
}

/// Dynamic field resolver interface (the `graphql-java` `DataFetcher` analog).
///
/// Both `artemis-server` and `artemis-schema-first` target this trait.
pub trait FieldResolver: Send + Sync {
    /// Resolve a field value given the current [`ResolveContext`].
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a>;

    /// Optional fast-path hook for resolvers whose result does not borrow from
    /// [`ResolveContext`] (such as [`SyncResolver`] and [`AsyncResolver`]).
    ///
    /// Returning `Some(fut)` lets the executor avoid cloning the parent value
    /// and boxing an extra wrapper future. Returning `None` falls back to
    /// [`FieldResolver::resolve`].
    #[inline]
    fn resolve_detached(&self, _ctx: ResolveContext<'_>) -> Option<ResolveFuture<'static>> {
        None
    }

    /// Like [`FieldResolver::resolve_detached`], but allows the returned
    /// future to borrow from `&self` (which lives for the duration of
    /// execution) instead of requiring `'static` (avoiding per-call `Arc`
    /// clones for wrapper resolvers).
    ///
    /// Defaults to calling [`FieldResolver::resolve_detached`].
    #[inline]
    fn resolve_detached_borrowed<'a>(
        &'a self,
        ctx: ResolveContext<'_>,
    ) -> Option<ResolveFuture<'a>> {
        self.resolve_detached(ctx)
    }

    /// Optional fast-path hook for async resolvers whose future borrows from
    /// [`ResolveContext`] (for example `artemis-server`'s `AsyncResolver`):
    /// takes ownership of the per-field values from `ctx` so the resolver can
    /// move them into a single boxed future and stay on the executor's
    /// detached list-join path without an extra wrapper box.
    ///
    /// Returning `None` leaves `ctx` intact to fall through to
    /// [`FieldResolver::resolve_taking_args`] / [`FieldResolver::resolve`].
    #[inline]
    fn resolve_owned<'a>(
        &'a self,
        _ctx: &mut Option<OwnedResolveContext<'a>>,
    ) -> Option<ResolveFuture<'a>> {
        None
    }

    /// Optional fast-path hook for resolvers that consume coerced field
    /// `arguments` by value (avoiding deep clones of large input lists/objects
    /// such as federation `_entities(representations:)`).
    ///
    /// When invoked, `ctx.arguments` is empty and the coerced arguments are
    /// passed owned in `arguments`. Returning `Ok(fut)` consumes them;
    /// returning `Err(arguments)` hands them back to fall through to
    /// [`FieldResolver::resolve`].
    #[inline]
    fn resolve_taking_args<'a>(
        &'a self,
        _ctx: ResolveContext<'a>,
        arguments: OrderedMap<String, Value>,
    ) -> Result<ResolveFuture<'a>, OrderedMap<String, Value>> {
        Err(arguments)
    }

    /// Convert into a shared trait object without double-wrapping an existing
    /// [`Arc`].
    #[doc(hidden)]
    #[inline]
    fn into_shared(self) -> Arc<dyn FieldResolver>
    where
        Self: Sized + 'static,
    {
        Arc::new(self)
    }
}

macro_rules! forward_field_resolver_arc {
    () => {
        #[inline]
        fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
            (**self).resolve(ctx)
        }

        #[inline]
        fn resolve_detached(&self, ctx: ResolveContext<'_>) -> Option<ResolveFuture<'static>> {
            (**self).resolve_detached(ctx)
        }

        #[inline]
        fn resolve_detached_borrowed<'a>(
            &'a self,
            ctx: ResolveContext<'_>,
        ) -> Option<ResolveFuture<'a>> {
            (**self).resolve_detached_borrowed(ctx)
        }

        #[inline]
        fn resolve_owned<'a>(
            &'a self,
            ctx: &mut Option<OwnedResolveContext<'a>>,
        ) -> Option<ResolveFuture<'a>> {
            (**self).resolve_owned(ctx)
        }

        #[inline]
        fn resolve_taking_args<'a>(
            &'a self,
            ctx: ResolveContext<'a>,
            arguments: OrderedMap<String, Value>,
        ) -> Result<ResolveFuture<'a>, OrderedMap<String, Value>> {
            (**self).resolve_taking_args(ctx, arguments)
        }

        #[inline]
        fn into_shared(self) -> Arc<dyn FieldResolver>
        where
            Self: Sized + 'static,
        {
            self
        }
    };
}

impl<T: FieldResolver> FieldResolver for Arc<T> {
    forward_field_resolver_arc!();
}

impl FieldResolver for Arc<dyn FieldResolver> {
    forward_field_resolver_arc!();
}

/// Adapter wrapping a synchronous closure returning [`Value`] as a
/// [`FieldResolver`] with zero per-call heap allocation.
pub struct SyncResolver<F>(pub F);

impl<F> FieldResolver for SyncResolver<F>
where
    F: Fn(ResolveContext<'_>) -> Result<Value, FieldError> + Send + Sync,
{
    #[inline]
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        ResolveFuture::ready_value((self.0)(ctx))
    }

    #[inline]
    fn resolve_detached(&self, ctx: ResolveContext<'_>) -> Option<ResolveFuture<'static>> {
        Some(ResolveFuture::ready_value((self.0)(ctx)))
    }
}

/// Adapter wrapping a synchronous closure returning [`ResolvedValue`] (with
/// optional [`crate::LocalContextTree`]) as a [`FieldResolver`].
pub struct SyncScopedResolver<F>(pub F);

impl<F> FieldResolver for SyncScopedResolver<F>
where
    F: Fn(ResolveContext<'_>) -> Result<ResolvedValue, FieldError> + Send + Sync,
{
    #[inline]
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        ResolveFuture::Ready((self.0)(ctx))
    }

    #[inline]
    fn resolve_detached(&self, ctx: ResolveContext<'_>) -> Option<ResolveFuture<'static>> {
        Some(ResolveFuture::Ready((self.0)(ctx)))
    }
}

/// Adapter wrapping an async closure returning [`Value`] as a [`FieldResolver`].
pub struct AsyncResolver<F>(pub F);

impl<F, Fut> FieldResolver for AsyncResolver<F>
where
    F: Fn(ResolveContext<'_>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Value, FieldError>> + Send + 'static,
{
    #[inline]
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        let fut = (self.0)(ctx);
        ResolveFuture::Pending(Box::pin(async move { fut.await.map(ResolvedValue::new) }))
    }

    #[inline]
    fn resolve_detached(&self, ctx: ResolveContext<'_>) -> Option<ResolveFuture<'static>> {
        let fut = (self.0)(ctx);
        Some(ResolveFuture::Pending(Box::pin(async move {
            fut.await.map(ResolvedValue::new)
        })))
    }
}

/// Adapter wrapping an async closure returning [`ResolvedValue`] (with
/// optional [`crate::LocalContextTree`]) as a [`FieldResolver`].
pub struct AsyncScopedResolver<F>(pub F);

impl<F, Fut> FieldResolver for AsyncScopedResolver<F>
where
    F: Fn(ResolveContext<'_>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<ResolvedValue, FieldError>> + Send + 'static,
{
    #[inline]
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        ResolveFuture::Pending(Box::pin((self.0)(ctx)))
    }

    #[inline]
    fn resolve_detached(&self, ctx: ResolveContext<'_>) -> Option<ResolveFuture<'static>> {
        Some(ResolveFuture::Pending(Box::pin((self.0)(ctx))))
    }
}

/// Default GraphQL property resolver: if `parent` is a [`Value::Object`],
/// returns the entry matching `field_def.name`, or [`Value::Null`] if absent.
#[inline]
pub fn default_field_resolver(parent: &Value, field_name: &str) -> Result<Value, FieldError> {
    match parent {
        Value::Object(map) => Ok(map.get(field_name).cloned().unwrap_or(Value::Null)),
        Value::Typed(obj) => Ok(obj
            .field(field_name)
            .map_or(Value::Null, ObjectField::into_value)),
        _ => Ok(Value::Null),
    }
}

/// Resolves the concrete object type name for an abstract (interface or union) value.
pub trait TypeResolver: Send + Sync {
    /// Return the concrete GraphQL object type name for `value`, or `None` if
    /// it cannot be determined.
    fn resolve_type(
        &self,
        value: &Value,
        abstract_type: &str,
        data: &RequestData,
    ) -> Option<String>;
}

/// Adapter wrapping a closure as a [`TypeResolver`].
pub struct FnTypeResolver<F>(pub F);

impl<F> TypeResolver for FnTypeResolver<F>
where
    F: Fn(&Value, &str, &RequestData) -> Option<String> + Send + Sync,
{
    fn resolve_type(
        &self,
        value: &Value,
        abstract_type: &str,
        data: &RequestData,
    ) -> Option<String> {
        (self.0)(value, abstract_type, data)
    }
}

/// Default abstract type resolver: inspects the `__typename` string field on a
/// [`Value::Object`].
#[inline]
pub fn default_type_resolver(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => map.get("__typename").and_then(Value::as_str),
        Value::Typed(obj) => Some(obj.type_name()),
        _ => None,
    }
}

/// Registry mapping `(TypeName, FieldName)` to [`FieldResolver`]s, root
/// subscription fields to [`SubscriptionResolver`]s, and abstract type names to
/// [`TypeResolver`]s.
#[derive(Default, Clone)]
pub struct ResolverRegistry {
    fields: OrderedMap<String, OrderedMap<String, Arc<dyn FieldResolver>>>,
    subscriptions: OrderedMap<String, OrderedMap<String, Arc<dyn SubscriptionResolver>>>,
    types: OrderedMap<String, Arc<dyn TypeResolver>>,
    list_streams: OrderedMap<String, OrderedMap<String, Arc<dyn ListStreamResolver>>>,
}

impl std::fmt::Debug for ResolverRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let field_count: usize = self.fields.values().map(OrderedMap::len).sum();
        f.debug_struct("ResolverRegistry")
            .field("field_resolvers", &field_count)
            .field(
                "subscription_resolvers",
                &self
                    .subscriptions
                    .values()
                    .map(OrderedMap::len)
                    .sum::<usize>(),
            )
            .field("type_resolvers", &self.types.len())
            .field(
                "list_stream_resolvers",
                &self
                    .list_streams
                    .values()
                    .map(OrderedMap::len)
                    .sum::<usize>(),
            )
            .finish()
    }
}

impl ResolverRegistry {
    /// Create an empty `ResolverRegistry`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a [`FieldResolver`] (owned, `Arc<R>`, or `Arc<dyn FieldResolver>`)
    /// for `type_name.field_name`.
    pub fn register_field(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: impl FieldResolver + 'static,
    ) -> &mut Self {
        let type_name = type_name.into();
        let field_name = field_name.into();
        let resolver = resolver.into_shared();
        if let Some(by_field) = self.fields.get_mut(&type_name) {
            by_field.insert(field_name, resolver);
        } else {
            let mut by_field = OrderedMap::with_capacity(1);
            by_field.push_unique(field_name, resolver);
            self.fields.push_unique(type_name, by_field);
        }
        self
    }

    /// Convenience helper to register a synchronous resolver closure.
    pub fn register_sync<F>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Result<Value, FieldError> + Send + Sync + 'static,
    {
        self.register_field(type_name, field_name, SyncResolver(f))
    }

    /// Convenience helper to register a synchronous resolver closure returning
    /// a [`ResolvedValue`] (with optional [`crate::LocalContextTree`]).
    pub fn register_sync_scoped<F>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Result<ResolvedValue, FieldError> + Send + Sync + 'static,
    {
        self.register_field(type_name, field_name, SyncScopedResolver(f))
    }

    /// Convenience helper to register an async resolver closure.
    pub fn register_async<F, Fut>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, FieldError>> + Send + 'static,
    {
        self.register_field(type_name, field_name, AsyncResolver(f))
    }

    /// Convenience helper to register an async resolver closure returning a
    /// [`ResolvedValue`] (with optional [`crate::LocalContextTree`]).
    pub fn register_async_scoped<F, Fut>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ResolvedValue, FieldError>> + Send + 'static,
    {
        self.register_field(type_name, field_name, AsyncScopedResolver(f))
    }

    /// Register a [`SubscriptionResolver`] (owned, `Arc<R>`, or
    /// `Arc<dyn SubscriptionResolver>`) for the root subscription field
    /// `type_name.field_name`: it creates the field's source event stream
    /// (spec `ResolveFieldEventStream`). A [`FieldResolver`] registered for
    /// the same field, if any, maps each event to the field's value;
    /// without one the event is the value.
    pub fn register_subscription(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: impl SubscriptionResolver + 'static,
    ) -> &mut Self {
        let type_name = type_name.into();
        let field_name = field_name.into();
        let resolver = resolver.into_shared();
        if let Some(by_field) = self.subscriptions.get_mut(&type_name) {
            by_field.insert(field_name, resolver);
        } else {
            let mut by_field = OrderedMap::with_capacity(1);
            by_field.push_unique(field_name, resolver);
            self.subscriptions.push_unique(type_name, by_field);
        }
        self
    }

    /// Convenience helper to register a synchronous subscribe closure.
    pub fn register_subscription_sync<F>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Result<EventStream, FieldError> + Send + Sync + 'static,
    {
        self.register_subscription(type_name, field_name, SyncSubscriber(f))
    }

    /// Convenience helper to register an async subscribe closure (for a
    /// setup that awaits, such as connecting to a message broker).
    pub fn register_subscription_async<F, Fut>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<EventStream, FieldError>> + Send + 'static,
    {
        self.register_subscription(type_name, field_name, AsyncSubscriber(f))
    }

    /// Look up a registered [`SubscriptionResolver`] by `(type_name, field_name)`.
    #[inline]
    pub fn get_subscription(
        &self,
        type_name: &str,
        field_name: &str,
    ) -> Option<&Arc<dyn SubscriptionResolver>> {
        if self.subscriptions.is_empty() {
            return None;
        }
        self.subscriptions.get(type_name)?.get(field_name)
    }

    /// Register a [`ListStreamResolver`] (owned, `Arc<R>`, or
    /// `Arc<dyn ListStreamResolver>`) for the list field
    /// `type_name.field_name` (an async list; see
    /// [`crate::incremental::list_stream`]).
    ///
    /// The field also gets a [`FieldResolver`] that collects the stream into
    /// a list, used wherever the field is executed without an active
    /// `@stream` (replacing any field resolver registered for it before).
    pub fn register_list_stream(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        resolver: impl ListStreamResolver + 'static,
    ) -> &mut Self {
        let type_name = type_name.into();
        let field_name = field_name.into();
        let resolver = resolver.into_shared();
        self.register_field(
            type_name.clone(),
            field_name.clone(),
            CollectListStream(Arc::clone(&resolver)),
        );
        if let Some(by_field) = self.list_streams.get_mut(&type_name) {
            by_field.insert(field_name, resolver);
        } else {
            let mut by_field = OrderedMap::with_capacity(1);
            by_field.push_unique(field_name, resolver);
            self.list_streams.push_unique(type_name, by_field);
        }
        self
    }

    /// Convenience helper to register a synchronous async-list closure.
    pub fn register_list_stream_sync<F>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Result<ItemStream, FieldError> + Send + Sync + 'static,
    {
        self.register_list_stream(type_name, field_name, SyncListStreamer(f))
    }

    /// Convenience helper to register an async async-list closure (for an
    /// item stream that needs async setup).
    pub fn register_list_stream_async<F, Fut>(
        &mut self,
        type_name: impl Into<String>,
        field_name: impl Into<String>,
        f: F,
    ) -> &mut Self
    where
        F: Fn(ResolveContext<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ItemStream, FieldError>> + Send + 'static,
    {
        self.register_list_stream(type_name, field_name, AsyncListStreamer(f))
    }

    /// Look up a registered [`ListStreamResolver`] by `(type_name, field_name)`.
    #[inline]
    pub fn get_list_stream(
        &self,
        type_name: &str,
        field_name: &str,
    ) -> Option<&Arc<dyn ListStreamResolver>> {
        if self.list_streams.is_empty() {
            return None;
        }
        self.list_streams.get(type_name)?.get(field_name)
    }

    /// Iterate over every registered async-list field as
    /// `(type_name, field_name)`.
    pub fn list_stream_fields(&self) -> impl Iterator<Item = (&str, &str)> {
        self.list_streams.iter().flat_map(|(type_name, by_field)| {
            by_field
                .keys()
                .map(move |field_name| (type_name.as_str(), field_name.as_str()))
        })
    }

    /// Register a [`TypeResolver`] for an abstract type (interface or union).
    pub fn register_type_resolver(
        &mut self,
        abstract_type: impl Into<String>,
        resolver: impl TypeResolver + 'static,
    ) -> &mut Self {
        self.types.insert(abstract_type.into(), Arc::new(resolver));
        self
    }

    /// Look up all registered field resolvers for `type_name` without allocating.
    #[inline]
    pub(crate) fn get_type_fields(
        &self,
        type_name: &str,
    ) -> Option<&OrderedMap<String, Arc<dyn FieldResolver>>> {
        if self.fields.is_empty() {
            return None;
        }
        self.fields.get(type_name)
    }

    /// Look up a registered [`FieldResolver`] by `(type_name, field_name)` without allocating.
    #[inline]
    pub fn get_field(&self, type_name: &str, field_name: &str) -> Option<&Arc<dyn FieldResolver>> {
        self.get_type_fields(type_name)?.get(field_name)
    }

    /// Look up a registered [`TypeResolver`] for an abstract type.
    #[inline]
    pub fn get_type_resolver(&self, abstract_type: &str) -> Option<&Arc<dyn TypeResolver>> {
        if self.types.is_empty() {
            return None;
        }
        self.types.get(abstract_type)
    }

    /// Return `true` if no field, subscription or type resolvers are registered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
            && self.subscriptions.is_empty()
            && self.types.is_empty()
            && self.list_streams.is_empty()
    }
}

#[cfg(test)]
mod arc_unwrap_tests {
    use super::*;
    use crate::incremental::list_stream::ListStreamFuture;
    use crate::subscription::SubscribeFuture;

    struct DummyResolver;
    impl FieldResolver for DummyResolver {
        fn resolve<'a>(&'a self, _ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
            ResolveFuture::ready_value(Ok(Value::Null))
        }
    }
    impl SubscriptionResolver for DummyResolver {
        fn subscribe<'a>(&'a self, _ctx: ResolveContext<'a>) -> SubscribeFuture<'a> {
            SubscribeFuture::Ready(Err(FieldError::new("unused")))
        }
    }
    impl ListStreamResolver for DummyResolver {
        fn resolve_stream<'a>(&'a self, _ctx: ResolveContext<'a>) -> ListStreamFuture<'a> {
            ListStreamFuture::Ready(Err(FieldError::new("unused")))
        }
    }

    #[test]
    fn register_field_unwraps_arc_without_double_wrapping() {
        let mut reg = ResolverRegistry::new();
        let concrete = Arc::new(DummyResolver);
        let dyn_arc: Arc<dyn FieldResolver> = Arc::new(DummyResolver);
        let concrete_ptr = Arc::as_ptr(&concrete).cast::<()>();
        let dyn_ptr = Arc::as_ptr(&dyn_arc).cast::<()>();

        reg.register_field("Query", "owned", DummyResolver)
            .register_field("Query", "concrete", Arc::clone(&concrete))
            .register_field("Query", "dyn", Arc::clone(&dyn_arc));

        assert_eq!(
            Arc::as_ptr(reg.get_field("Query", "concrete").unwrap()).cast::<()>(),
            concrete_ptr
        );
        assert_eq!(
            Arc::as_ptr(reg.get_field("Query", "dyn").unwrap()).cast::<()>(),
            dyn_ptr
        );
        assert_eq!(Arc::strong_count(&concrete), 2);
        assert_eq!(Arc::strong_count(&dyn_arc), 2);
    }

    #[test]
    fn register_subscription_unwraps_arc_without_double_wrapping() {
        let mut reg = ResolverRegistry::new();
        let concrete = Arc::new(DummyResolver);
        let dyn_arc: Arc<dyn SubscriptionResolver> = Arc::new(DummyResolver);
        let concrete_ptr = Arc::as_ptr(&concrete).cast::<()>();
        let dyn_ptr = Arc::as_ptr(&dyn_arc).cast::<()>();

        reg.register_subscription("Subscription", "owned", DummyResolver)
            .register_subscription("Subscription", "concrete", Arc::clone(&concrete))
            .register_subscription("Subscription", "dyn", Arc::clone(&dyn_arc));

        assert_eq!(
            Arc::as_ptr(reg.get_subscription("Subscription", "concrete").unwrap()).cast::<()>(),
            concrete_ptr
        );
        assert_eq!(
            Arc::as_ptr(reg.get_subscription("Subscription", "dyn").unwrap()).cast::<()>(),
            dyn_ptr
        );
        assert_eq!(Arc::strong_count(&concrete), 2);
        assert_eq!(Arc::strong_count(&dyn_arc), 2);
    }

    #[test]
    fn register_list_stream_unwraps_arc_without_double_wrapping() {
        let mut reg = ResolverRegistry::new();
        let concrete = Arc::new(DummyResolver);
        let dyn_arc: Arc<dyn ListStreamResolver> = Arc::new(DummyResolver);
        let concrete_ptr = Arc::as_ptr(&concrete).cast::<()>();
        let dyn_ptr = Arc::as_ptr(&dyn_arc).cast::<()>();

        reg.register_list_stream("Query", "owned", DummyResolver)
            .register_list_stream("Query", "concrete", Arc::clone(&concrete))
            .register_list_stream("Query", "dyn", Arc::clone(&dyn_arc));

        assert_eq!(
            Arc::as_ptr(reg.get_list_stream("Query", "concrete").unwrap()).cast::<()>(),
            concrete_ptr
        );
        assert_eq!(
            Arc::as_ptr(reg.get_list_stream("Query", "dyn").unwrap()).cast::<()>(),
            dyn_ptr
        );
        // One in local var, one in list_streams, one in CollectListStream fallback.
        assert_eq!(Arc::strong_count(&concrete), 3);
        assert_eq!(Arc::strong_count(&dyn_arc), 3);
    }

    #[test]
    fn arc_field_resolver_forwards_resolve_owned() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingOwnedResolver {
            owned_calls: Arc<AtomicUsize>,
            borrowed_calls: Arc<AtomicUsize>,
        }

        impl FieldResolver for CountingOwnedResolver {
            fn resolve<'a>(&'a self, _ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
                self.borrowed_calls.fetch_add(1, Ordering::SeqCst);
                ResolveFuture::ready_value(Ok(Value::Int(1)))
            }

            fn resolve_owned<'a>(
                &'a self,
                ctx: &mut Option<OwnedResolveContext<'a>>,
            ) -> Option<ResolveFuture<'a>> {
                let _owned = ctx.take()?;
                self.owned_calls.fetch_add(1, Ordering::SeqCst);
                Some(ResolveFuture::pending_value(async { Ok(Value::Int(42)) }))
            }
        }

        let owned_calls = Arc::new(AtomicUsize::new(0));
        let borrowed_calls = Arc::new(AtomicUsize::new(0));
        let resolver = CountingOwnedResolver {
            owned_calls: Arc::clone(&owned_calls),
            borrowed_calls: Arc::clone(&borrowed_calls),
        };
        let schema = crate::SchemaBuilder::new()
            .add_sdl("type Query { answer: Int! }")
            .field_resolver("Query", "answer", resolver)
            .build()
            .unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let resp = rt.block_on(crate::execute(
            &schema,
            crate::ExecutionRequest::new("{ answer }"),
        ));
        assert_eq!(resp.to_json_string(), r#"{"data":{"answer":42}}"#);
        assert_eq!(owned_calls.load(Ordering::SeqCst), 1);
        assert_eq!(borrowed_calls.load(Ordering::SeqCst), 0);
    }
}
