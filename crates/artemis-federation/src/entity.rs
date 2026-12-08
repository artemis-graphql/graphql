//! Entity resolution: the `_Any` scalar, the [`EntityResolver`] batch
//! interface, the per-type registry, and the `Query._entities` resolver that
//! routes representations by `__typename`, batches them per type, and
//! returns results in the original representation order.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use artemis_core::{
    BoxFuture, FieldError, FieldResolver, LocalContext, OrderedMap, PathSegment, RequestData,
    ResolveContext, ResolveFuture, ResolvedListBuilder, ResolvedValue, ScalarCoercer, Schema,
    Value,
};

use crate::transform::{EntityKind, SubgraphMetadata};

/// Fast lookup for `"__typename"`, which is almost always the first key in
/// federation representations and resolved entity objects.
#[inline]
fn get_typename(map: &OrderedMap<String, Value>) -> Option<&Value> {
    if let Some((k, v)) = map.as_slice().first()
        && k == "__typename"
    {
        return Some(v);
    }
    map.get("__typename")
}

/// One entity representation from `_entities(representations:)`: an object
/// with a `__typename` and the fields of a key (plus any `@requires` fields).
#[derive(Debug, Clone, PartialEq)]
pub struct Representation {
    fields: OrderedMap<String, Value>,
}

impl Representation {
    /// Wrap a representation object. Returns `None` unless `value` is an
    /// object with a string `__typename`.
    pub fn new(value: Value) -> Option<Self> {
        match value {
            Value::Object(fields) if get_typename(&fields).and_then(Value::as_str).is_some() => {
                Some(Self { fields })
            }
            _ => None,
        }
    }

    /// The representation's `__typename`.
    pub fn typename(&self) -> &str {
        get_typename(&self.fields)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// A field of the representation.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    /// Project the representation onto `key` (see [`crate::FieldSet::select`]),
    /// e.g. to build a dataloader key from the `@key` fields.
    pub fn key(&self, key: &crate::FieldSet) -> Option<Value> {
        key.select_fields(&self.fields)
    }

    /// All fields, including `__typename`.
    pub fn fields(&self) -> &OrderedMap<String, Value> {
        &self.fields
    }

    /// Consume into the field map.
    pub fn into_fields(self) -> OrderedMap<String, Value> {
        self.fields
    }

    /// Consume into a [`Value::Object`] (handy for resolvers that return
    /// the representation itself, decorated with extra fields).
    pub fn into_value(self) -> Value {
        Value::Object(self.fields)
    }
}

/// Context passed to an [`EntityResolver`] batch.
#[derive(Clone, Copy)]
pub struct EntityContext<'a> {
    /// The executable schema.
    pub schema: &'a Schema,
    /// The `__typename` shared by every representation in the batch.
    pub type_name: &'a str,
    /// Request-scoped data (auth, a dataloader registry, ...).
    pub data: &'a RequestData,
    /// Subtree-scoped local context inherited by `_entities`.
    pub local_context: &'a LocalContext,
    /// Coerced operation variables.
    pub variables: &'a OrderedMap<String, Value>,
}

impl<'a> EntityContext<'a> {
    /// Look up request-scoped data by type.
    pub fn data<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.data.get::<T>()
    }

    /// Look up a cloned `Arc<T>` from request-scoped data.
    pub fn data_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.data.get_arc::<T>()
    }

    /// Look up a subtree-scoped local context value by type.
    pub fn local<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.local_context.get::<T>()
    }

    /// Look up a cloned `Arc<T>` from subtree-scoped local context.
    pub fn local_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.local_context.get_arc::<T>()
    }
}

/// Result of one entity batch: one [`ResolvedValue`] (value plus optional
/// per-entity local context) per representation, in order, or an error that
/// fails the whole batch.
///
/// `Ok(ResolvedValue::new(Value::Null))` means "not found": the entity is
/// `null` without an error.
pub type EntityBatchResult = Result<Vec<Result<ResolvedValue, FieldError>>, FieldError>;

/// Resolves batches of representations of one entity type (the federation
/// "reference resolver", batched).
///
/// The `_entities` resolver calls `resolve_entities` once per distinct
/// `__typename` in a request, with every representation of that type in
/// request order; batches of different types run concurrently. The returned
/// vector must have one entry per representation, in the same order.
///
/// This is shaped to be backed directly by an `artemis-dataloader` batch
/// loader (`load_many` over keys projected with
/// [`crate::FieldSet::select`]); `artemis-server` wires that up.
///
/// Returned objects should carry `__typename` for interface entities; for
/// object entities it is filled in when missing.
pub trait EntityResolver: Send + Sync {
    /// Resolve a batch of representations of `ctx.type_name`.
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult>;

    /// Whether [`Self::resolve_entity_sync`] handles each representation
    /// synchronously without needing a batch buffer or future.
    #[inline]
    fn is_sync_per_item(&self) -> bool {
        false
    }

    /// Optional zero-allocation synchronous fast path for per-representation
    /// resolvers (such as [`FnEntityResolver`], [`ScopedFnEntityResolver`],
    /// and [`RepresentationEntityResolver`]).
    ///
    /// Returning `Ok(item)` resolves the representation directly without
    /// allocating an intermediate batch result vector or boxing a future;
    /// returning `Err(representation)` hands it back.
    #[inline]
    fn resolve_entity_sync(
        &self,
        _ctx: EntityContext<'_>,
        representation: Representation,
    ) -> Result<Result<ResolvedValue, FieldError>, Representation> {
        Err(representation)
    }

    /// Optional synchronous fast path for batch resolvers that complete
    /// without awaiting.
    ///
    /// Returning `Ok(result)` avoids boxing a ready future; returning
    /// `Err(representations)` falls back to [`Self::resolve_entities`].
    #[inline]
    fn resolve_entities_sync(
        &self,
        _ctx: EntityContext<'_>,
        representations: Vec<Representation>,
    ) -> Result<EntityBatchResult, Vec<Representation>> {
        Err(representations)
    }

    /// Convert into a shared trait object without double-wrapping an existing
    /// [`Arc`].
    #[doc(hidden)]
    #[inline]
    fn into_shared(self) -> Arc<dyn EntityResolver>
    where
        Self: Sized + 'static,
    {
        Arc::new(self)
    }
}

macro_rules! forward_entity_resolver_arc {
    () => {
        #[inline]
        fn resolve_entities<'a>(
            &'a self,
            ctx: EntityContext<'a>,
            representations: Vec<Representation>,
        ) -> BoxFuture<'a, EntityBatchResult> {
            (**self).resolve_entities(ctx, representations)
        }

        #[inline]
        fn is_sync_per_item(&self) -> bool {
            (**self).is_sync_per_item()
        }

        #[inline]
        fn resolve_entity_sync(
            &self,
            ctx: EntityContext<'_>,
            representation: Representation,
        ) -> Result<Result<ResolvedValue, FieldError>, Representation> {
            (**self).resolve_entity_sync(ctx, representation)
        }

        #[inline]
        fn resolve_entities_sync(
            &self,
            ctx: EntityContext<'_>,
            representations: Vec<Representation>,
        ) -> Result<EntityBatchResult, Vec<Representation>> {
            (**self).resolve_entities_sync(ctx, representations)
        }

        #[inline]
        fn into_shared(self) -> Arc<dyn EntityResolver>
        where
            Self: Sized + 'static,
        {
            self
        }
    };
}

impl<T: EntityResolver> EntityResolver for Arc<T> {
    forward_entity_resolver_arc!();
}

impl EntityResolver for Arc<dyn EntityResolver> {
    forward_entity_resolver_arc!();
}

/// Adapter: a synchronous per-representation closure as an [`EntityResolver`].
pub struct FnEntityResolver<F>(pub F);

impl<F> EntityResolver for FnEntityResolver<F>
where
    F: Fn(EntityContext<'_>, Representation) -> Result<Value, FieldError> + Send + Sync,
{
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult> {
        let out = representations
            .into_iter()
            .map(|r| (self.0)(ctx, r).map(ResolvedValue::new))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }

    #[inline]
    fn is_sync_per_item(&self) -> bool {
        true
    }

    #[inline]
    fn resolve_entity_sync(
        &self,
        ctx: EntityContext<'_>,
        representation: Representation,
    ) -> Result<Result<ResolvedValue, FieldError>, Representation> {
        Ok((self.0)(ctx, representation).map(ResolvedValue::new))
    }

    #[inline]
    fn resolve_entities_sync(
        &self,
        ctx: EntityContext<'_>,
        representations: Vec<Representation>,
    ) -> Result<EntityBatchResult, Vec<Representation>> {
        let out = representations
            .into_iter()
            .map(|r| (self.0)(ctx, r).map(ResolvedValue::new))
            .collect();
        Ok(Ok(out))
    }
}

/// Adapter: a synchronous per-representation closure returning
/// [`ResolvedValue`] (with optional per-entity local context) as an
/// [`EntityResolver`].
pub struct ScopedFnEntityResolver<F>(pub F);

impl<F> EntityResolver for ScopedFnEntityResolver<F>
where
    F: Fn(EntityContext<'_>, Representation) -> Result<ResolvedValue, FieldError> + Send + Sync,
{
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult> {
        let out = representations
            .into_iter()
            .map(|r| (self.0)(ctx, r))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }

    #[inline]
    fn is_sync_per_item(&self) -> bool {
        true
    }

    #[inline]
    fn resolve_entity_sync(
        &self,
        ctx: EntityContext<'_>,
        representation: Representation,
    ) -> Result<Result<ResolvedValue, FieldError>, Representation> {
        Ok((self.0)(ctx, representation))
    }

    #[inline]
    fn resolve_entities_sync(
        &self,
        ctx: EntityContext<'_>,
        representations: Vec<Representation>,
    ) -> Result<EntityBatchResult, Vec<Representation>> {
        let out = representations
            .into_iter()
            .map(|r| (self.0)(ctx, r))
            .collect();
        Ok(Ok(out))
    }
}

/// Adapter: an async batch closure as an [`EntityResolver`].
pub struct BatchFnEntityResolver<F>(pub F);

impl<F, Fut> EntityResolver for BatchFnEntityResolver<F>
where
    F: Fn(EntityContext<'_>, Vec<Representation>) -> Fut + Send + Sync,
    Fut: Future<Output = EntityBatchResult> + Send + 'static,
{
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult> {
        Box::pin((self.0)(ctx, representations))
    }
}

/// Resolves every representation to itself. Useful for entities whose
/// fields all come from the representation or from field resolvers on the
/// entity type (which receive the representation as their parent).
#[derive(Debug, Clone, Copy, Default)]
pub struct RepresentationEntityResolver;

impl EntityResolver for RepresentationEntityResolver {
    fn resolve_entities<'a>(
        &'a self,
        _ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult> {
        let out = representations
            .into_iter()
            .map(|r| Ok(ResolvedValue::new(r.into_value())))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }

    #[inline]
    fn is_sync_per_item(&self) -> bool {
        true
    }

    #[inline]
    fn resolve_entity_sync(
        &self,
        _ctx: EntityContext<'_>,
        representation: Representation,
    ) -> Result<Result<ResolvedValue, FieldError>, Representation> {
        Ok(Ok(ResolvedValue::new(representation.into_value())))
    }

    #[inline]
    fn resolve_entities_sync(
        &self,
        _ctx: EntityContext<'_>,
        representations: Vec<Representation>,
    ) -> Result<EntityBatchResult, Vec<Representation>> {
        let out = representations
            .into_iter()
            .map(|r| Ok(ResolvedValue::new(r.into_value())))
            .collect();
        Ok(Ok(out))
    }
}

/// Map from entity type name to its [`EntityResolver`].
#[derive(Default, Clone)]
pub struct EntityResolverRegistry {
    resolvers: OrderedMap<String, Arc<dyn EntityResolver>>,
}

impl std::fmt::Debug for EntityResolverRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntityResolverRegistry")
            .field("types", &self.resolvers.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl EntityResolverRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `resolver` (owned, `Arc<R>`, or `Arc<dyn EntityResolver>`) for
    /// entity type `type_name` (replacing any previous one).
    pub fn register(
        &mut self,
        type_name: impl Into<String>,
        resolver: impl EntityResolver + 'static,
    ) -> &mut Self {
        self.resolvers
            .insert(type_name.into(), resolver.into_shared());
        self
    }

    /// Register a synchronous per-representation closure.
    pub fn register_fn<F>(&mut self, type_name: impl Into<String>, f: F) -> &mut Self
    where
        F: Fn(EntityContext<'_>, Representation) -> Result<Value, FieldError>
            + Send
            + Sync
            + 'static,
    {
        self.register(type_name, FnEntityResolver(f))
    }

    /// Register an async batch closure.
    pub fn register_batch_fn<F, Fut>(&mut self, type_name: impl Into<String>, f: F) -> &mut Self
    where
        F: Fn(EntityContext<'_>, Vec<Representation>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = EntityBatchResult> + Send + 'static,
    {
        self.register(type_name, BatchFnEntityResolver(f))
    }

    /// The resolver for `type_name`.
    pub fn get(&self, type_name: &str) -> Option<&Arc<dyn EntityResolver>> {
        self.resolvers.get(type_name)
    }

    /// Registered type names.
    pub fn type_names(&self) -> impl Iterator<Item = &str> {
        self.resolvers.keys().map(String::as_str)
    }

    /// Number of registered resolvers.
    pub fn len(&self) -> usize {
        self.resolvers.len()
    }

    /// `true` if nothing is registered.
    pub fn is_empty(&self) -> bool {
        self.resolvers.is_empty()
    }
}

/// [`ScalarCoercer`] for `_Any`: accepts objects with a string `__typename`
/// and passes them through unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct AnyCoercer;

impl ScalarCoercer for AnyCoercer {
    fn serialize(&self, value: &Value) -> Result<Value, FieldError> {
        Ok(value.clone())
    }

    fn parse_value(&self, value: &Value) -> Result<Value, FieldError> {
        coerce_any(value).map(|()| value.clone())
    }

    fn parse_literal(&self, literal: &artemis_parser::Value) -> Result<Value, FieldError> {
        let Some(val) = Value::from_const_ast(literal) else {
            return Err(FieldError::new("expected constant scalar literal"));
        };
        coerce_any(&val)?;
        Ok(val)
    }
}

/// Check that `value` is a valid `_Any` representation.
pub fn coerce_any(value: &Value) -> Result<(), FieldError> {
    let Value::Object(map) = value else {
        return Err(FieldError::new(
            "_Any must be an object with a string \"__typename\"",
        ));
    };
    match get_typename(map) {
        Some(Value::String(_)) => Ok(()),
        Some(_) => Err(FieldError::new("_Any \"__typename\" must be a string")),
        None => Err(FieldError::new(
            "_Any representation is missing \"__typename\"",
        )),
    }
}

/// The `Query._entities` field resolver.
pub(crate) struct EntitiesResolver {
    pub(crate) registry: Arc<EntityResolverRegistry>,
    pub(crate) metadata: Arc<SubgraphMetadata>,
}

/// The entity type a batch resolves: what its slots must be filled with.
#[derive(Clone, Copy)]
struct BatchEntity<'r> {
    type_name: &'r str,
    kind: EntityKind,
}

/// Slot indices belonging to one entity batch.
///
/// When every representation up to `len` routed into this single batch without
/// gaps, `Contiguous(len)` represents `0..len` without allocating a `Vec<usize>`.
enum BatchIndices {
    Contiguous(usize),
    Sparse(Vec<usize>),
}

impl BatchIndices {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Contiguous(len) => *len,
            Self::Sparse(v) => v.len(),
        }
    }

    #[inline]
    fn push(&mut self, index: usize, total_reps: usize) {
        match self {
            Self::Contiguous(len) if index == *len => {
                *len += 1;
            }
            Self::Contiguous(len) => {
                let est = (*len + (total_reps - index).div_ceil(2)).max(*len + 1);
                let mut v = Vec::with_capacity(est);
                v.extend(0..*len);
                v.push(index);
                *self = Self::Sparse(v);
            }
            Self::Sparse(v) => v.push(index),
        }
    }
}

struct Batch<'r> {
    entity: BatchEntity<'r>,
    resolver: &'r Arc<dyn EntityResolver>,
    indices: BatchIndices,
}

/// Inline storage for 0, 1, or many entity batches so single-type requests
/// avoid allocating `Vec<Batch>` and sync per-item requests avoid allocating
/// `Vec<Representation>`.
enum Batches<'r> {
    Empty,
    One(Batch<'r>),
    Many(Vec<Batch<'r>>),
}

impl<'r> Batches<'r> {
    fn push_new(
        &mut self,
        entity: BatchEntity<'r>,
        resolver: &'r Arc<dyn EntityResolver>,
        index: usize,
        total_reps: usize,
        last_pos: &mut usize,
    ) {
        let indices = if index == 0 {
            BatchIndices::Contiguous(1)
        } else {
            let est = (total_reps - index).div_ceil(4).max(1);
            let mut v = Vec::with_capacity(est);
            v.push(index);
            BatchIndices::Sparse(v)
        };
        let batch = Batch {
            entity,
            resolver,
            indices,
        };
        match std::mem::replace(self, Self::Empty) {
            Self::Empty => {
                *last_pos = 0;
                *self = Self::One(batch);
            }
            Self::One(first) => {
                *last_pos = 1;
                let mut v = Vec::with_capacity(4);
                v.push(first);
                v.push(batch);
                *self = Self::Many(v);
            }
            Self::Many(mut v) => {
                *last_pos = v.len();
                v.push(batch);
                *self = Self::Many(v);
            }
        }
    }
}

/// Extract a batch's [`Representation`]s from `reps`, replacing each taken
/// slot with [`Value::Null`].
fn take_representations(reps: &mut [Value], indices: &BatchIndices) -> Vec<Representation> {
    match indices {
        BatchIndices::Contiguous(len) => {
            let mut out = Vec::with_capacity(*len);
            for slot in &mut reps[..*len] {
                let Value::Object(fields) = std::mem::replace(slot, Value::Null) else {
                    unreachable!("routed slot must hold Value::Object");
                };
                out.push(Representation { fields });
            }
            out
        }
        BatchIndices::Sparse(idxs) => {
            let mut out = Vec::with_capacity(idxs.len());
            for &idx in idxs {
                let Value::Object(fields) = std::mem::replace(&mut reps[idx], Value::Null) else {
                    unreachable!("routed slot must hold Value::Object");
                };
                out.push(Representation { fields });
            }
            out
        }
    }
}

/// What a batch's result means for one of its representation slots: the
/// events of the slot machine (`SlotEvent` in `spec/Entities.tla`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotEvent {
    /// The resolver failed the whole batch.
    BatchFailed,
    /// The resolver returned a different number of results than it was given
    /// representations.
    WrongCount,
    /// `Ok(Value::Null)`: not found.
    Null,
    /// `Err(..)` for this representation.
    ItemError,
    /// `Ok` with something other than an object or null.
    NotAnObject,
    /// An object without `__typename`.
    NoTypename,
    /// An object whose `__typename` is a possible type of the representation's
    /// type (the type itself for an object entity, an implementation for an
    /// entity interface).
    PossibleType,
    /// An object whose `__typename` is anything else.
    ImpossibleType,
}

/// Where a representation slot ends up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotOutcome {
    /// The returned object, as is.
    Entity,
    /// The returned object, with `__typename` set to the entity type.
    EntityFillTypename,
    /// `null` without an error.
    NotFound,
    /// `null`, with exactly one error at the slot's index.
    Failed,
}

/// The slot transition table: every `(EntityKind, SlotEvent)` pair is decided
/// here (`SlotTable` in `spec/Entities.tla`, pinned by
/// `settle_agrees_with_the_model`). A slot is settled exactly once, after
/// its batch completes; slots that fail routing are `Failed` before any batch
/// starts.
pub(crate) const fn settle(kind: EntityKind, event: SlotEvent) -> SlotOutcome {
    match (kind, event) {
        (_, SlotEvent::PossibleType) => SlotOutcome::Entity,
        (EntityKind::Object, SlotEvent::NoTypename) => SlotOutcome::EntityFillTypename,
        (_, SlotEvent::Null) => SlotOutcome::NotFound,
        (EntityKind::Interface, SlotEvent::NoTypename)
        | (
            _,
            SlotEvent::BatchFailed
            | SlotEvent::WrongCount
            | SlotEvent::ItemError
            | SlotEvent::NotAnObject
            | SlotEvent::ImpossibleType,
        ) => SlotOutcome::Failed,
    }
}

impl BatchEntity<'_> {
    /// Classify one item of a batch result that has the right length.
    fn classify(self, schema: &Schema, item: &Result<Value, FieldError>) -> SlotEvent {
        match item {
            Err(_) => SlotEvent::ItemError,
            Ok(Value::Null) => SlotEvent::Null,
            Ok(Value::Object(map)) => match get_typename(map) {
                None => SlotEvent::NoTypename,
                Some(Value::String(t)) if self.admits(schema, t) => SlotEvent::PossibleType,
                Some(_) => SlotEvent::ImpossibleType,
            },
            Ok(Value::Typed(obj)) => {
                if self.admits(schema, obj.type_name()) {
                    SlotEvent::PossibleType
                } else {
                    SlotEvent::ImpossibleType
                }
            }
            Ok(_) => SlotEvent::NotAnObject,
        }
    }

    fn admits(self, schema: &Schema, type_name: &str) -> bool {
        match self.kind {
            EntityKind::Object => type_name == self.type_name,
            EntityKind::Interface => schema.is_possible_type(self.type_name, type_name),
        }
    }

    /// The error of a slot that settles as [`SlotOutcome::Failed`] on an item.
    #[cold]
    fn item_error(self, event: SlotEvent, item: Result<Value, FieldError>) -> FieldError {
        let type_name = self.type_name;
        match (event, item) {
            (_, Err(e)) => e,
            (SlotEvent::NoTypename, _) => FieldError::new(format!(
                "Entity resolver for interface \"{type_name}\" must return objects with a \"__typename\""
            )),
            (SlotEvent::ImpossibleType, Ok(Value::Object(map))) => {
                let returned = map
                    .get("__typename")
                    .map(Value::to_json_string)
                    .unwrap_or_default();
                let expected = match self.kind {
                    EntityKind::Object => format!("\"{type_name}\""),
                    EntityKind::Interface => format!("an implementation of \"{type_name}\""),
                };
                FieldError::new(format!(
                    "Entity resolver for \"{type_name}\" returned an object with __typename \
                     {returned}, but a representation of \"{type_name}\" must resolve to {expected}"
                ))
            }
            (SlotEvent::ImpossibleType, Ok(Value::Typed(obj))) => {
                let returned = Value::String(obj.type_name().to_owned()).to_json_string();
                let expected = match self.kind {
                    EntityKind::Object => format!("\"{type_name}\""),
                    EntityKind::Interface => format!("an implementation of \"{type_name}\""),
                };
                FieldError::new(format!(
                    "Entity resolver for \"{type_name}\" returned an object with __typename \
                     {returned}, but a representation of \"{type_name}\" must resolve to {expected}"
                ))
            }
            _ => FieldError::new(format!(
                "Entity resolver for \"{type_name}\" must return an object or null"
            )),
        }
    }
}

/// The response list of one `_entities` call and the only writer of it.
///
/// Every slot starts `null`; [`Slots::settle_item`] and [`Slots::fail`] apply
/// the [`settle`] table, so a slot is either filled with an entity, left
/// `null` (not found), or left `null` with exactly one error.
struct Slots<'c, 'a> {
    list: ResolvedListBuilder,
    ctx: &'c ResolveContext<'a>,
}

impl<'c, 'a> Slots<'c, 'a> {
    fn new(len: usize, ctx: &'c ResolveContext<'a>) -> Self {
        Self {
            list: ResolvedListBuilder::with_len(len),
            ctx,
        }
    }

    fn with_capacity(cap: usize, ctx: &'c ResolveContext<'a>) -> Self {
        Self {
            list: ResolvedListBuilder::with_capacity(cap),
            ctx,
        }
    }

    fn push_item(
        &mut self,
        idx: usize,
        entity: BatchEntity<'_>,
        item: Result<ResolvedValue, FieldError>,
    ) {
        let (item_val, local_tree) = match item {
            Ok(ResolvedValue {
                value,
                local_context,
            }) => (Ok(value), local_context),
            Err(err) => (Err(err), None),
        };
        let event = entity.classify(self.ctx.schema, &item_val);
        match (settle(entity.kind, event), item_val) {
            (SlotOutcome::Entity, Ok(value)) => {
                self.list.push_parts(value, local_tree);
            }
            (SlotOutcome::EntityFillTypename, Ok(Value::Object(mut map))) => {
                map.insert(
                    "__typename".to_owned(),
                    Value::String(entity.type_name.to_owned()),
                );
                self.list.push_parts(Value::Object(map), local_tree);
            }
            (SlotOutcome::NotFound, _) => {
                self.list.push_parts(Value::Null, None);
            }
            (SlotOutcome::Failed, item) => {
                self.list.push_parts(Value::Null, None);
                self.fail(idx, entity.item_error(event, item));
            }
            (outcome, _) => unreachable!("{event:?} cannot settle as {outcome:?}"),
        }
    }

    fn settle_item(
        &mut self,
        idx: usize,
        entity: BatchEntity<'_>,
        item: Result<ResolvedValue, FieldError>,
    ) {
        let (item_val, local_tree) = match item {
            Ok(ResolvedValue {
                value,
                local_context,
            }) => (Ok(value), local_context),
            Err(err) => (Err(err), None),
        };
        let event = entity.classify(self.ctx.schema, &item_val);
        match (settle(entity.kind, event), item_val) {
            (SlotOutcome::Entity, Ok(value)) => {
                self.list.set(idx, value, local_tree);
            }
            (SlotOutcome::EntityFillTypename, Ok(Value::Object(mut map))) => {
                map.insert(
                    "__typename".to_owned(),
                    Value::String(entity.type_name.to_owned()),
                );
                self.list.set(idx, Value::Object(map), local_tree);
            }
            (SlotOutcome::NotFound, _) => {
                self.list.set(idx, Value::Null, None);
            }
            (SlotOutcome::Failed, item) => {
                self.list.set(idx, Value::Null, None);
                self.fail(idx, entity.item_error(event, item));
            }
            (outcome, _) => unreachable!("{event:?} cannot settle as {outcome:?}"),
        }
    }

    fn into_resolved(self) -> ResolvedValue {
        self.list.into_resolved()
    }

    fn fail(&self, idx: usize, error: FieldError) {
        self.ctx.add_error_at(&[PathSegment::Index(idx)], error);
    }

    fn settle_batch(
        &mut self,
        entity: BatchEntity<'_>,
        indices: BatchIndices,
        result: EntityBatchResult,
    ) {
        match result {
            Ok(values) if values.len() == indices.len() => match indices {
                BatchIndices::Contiguous(_) => {
                    for (idx, item) in values.into_iter().enumerate() {
                        self.settle_item(idx, entity, item);
                    }
                }
                BatchIndices::Sparse(idxs) => {
                    for (idx, item) in idxs.into_iter().zip(values) {
                        self.settle_item(idx, entity, item);
                    }
                }
            },
            Ok(values) => {
                let err = FieldError::new(format!(
                    "Entity resolver for \"{}\" returned {} results for {} representations",
                    entity.type_name,
                    values.len(),
                    indices.len()
                ));
                debug_assert_eq!(
                    settle(entity.kind, SlotEvent::WrongCount),
                    SlotOutcome::Failed
                );
                match indices {
                    BatchIndices::Contiguous(len) => {
                        for idx in 0..len {
                            self.fail(idx, err.clone());
                        }
                    }
                    BatchIndices::Sparse(idxs) => {
                        for idx in idxs {
                            self.fail(idx, err.clone());
                        }
                    }
                }
            }
            Err(err) => {
                debug_assert_eq!(
                    settle(entity.kind, SlotEvent::BatchFailed),
                    SlotOutcome::Failed
                );
                match indices {
                    BatchIndices::Contiguous(len) => {
                        for idx in 0..len {
                            self.fail(idx, err.clone());
                        }
                    }
                    BatchIndices::Sparse(idxs) => {
                        for idx in idxs {
                            self.fail(idx, err.clone());
                        }
                    }
                }
            }
        }
    }
}

impl FieldResolver for EntitiesResolver {
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        let Some(Value::List(reps)) = ctx.arg("representations") else {
            return ResolveFuture::Ready(Err(FieldError::new(
                "_entities requires a list of representations",
            )));
        };
        self.resolve_reps(ctx, reps.clone())
    }

    fn resolve_taking_args<'a>(
        &'a self,
        ctx: ResolveContext<'a>,
        mut arguments: OrderedMap<String, Value>,
    ) -> Result<ResolveFuture<'a>, OrderedMap<String, Value>> {
        let Some(Value::List(reps)) = arguments.shift_remove("representations") else {
            return Ok(ResolveFuture::Ready(Err(FieldError::new(
                "_entities requires a list of representations",
            ))));
        };
        Ok(self.resolve_reps(ctx, reps))
    }
}

impl EntitiesResolver {
    fn group_batches<'a>(&'a self, ctx: &ResolveContext<'a>, reps: &[Value]) -> Batches<'a> {
        let n = reps.len();
        let mut batches = Batches::Empty;
        let mut last_pos = 0usize;
        for (i, rep) in reps.iter().enumerate() {
            let Value::Object(fields) = rep else {
                ctx.add_error_at(
                    &[PathSegment::Index(i)],
                    FieldError::new("_Any must be an object with a string \"__typename\""),
                );
                continue;
            };
            let typename = match get_typename(fields) {
                Some(Value::String(s)) => s.as_str(),
                Some(_) => {
                    ctx.add_error_at(
                        &[PathSegment::Index(i)],
                        FieldError::new("_Any \"__typename\" must be a string"),
                    );
                    continue;
                }
                None => {
                    ctx.add_error_at(
                        &[PathSegment::Index(i)],
                        FieldError::new("_Any representation is missing \"__typename\""),
                    );
                    continue;
                }
            };
            // Fast path: if this typename already has a validated batch, append directly.
            let existing_pos = match &batches {
                Batches::One(b) if b.entity.type_name == typename => Some(0),
                Batches::Empty | Batches::One(_) => None,
                Batches::Many(v) => {
                    if v.get(last_pos)
                        .is_some_and(|b| b.entity.type_name == typename)
                    {
                        Some(last_pos)
                    } else {
                        v.iter().position(|b| b.entity.type_name == typename)
                    }
                }
            };
            if let Some(pos) = existing_pos {
                last_pos = pos;
                match &mut batches {
                    Batches::One(b) => b.indices.push(i, n),
                    Batches::Many(v) => v[pos].indices.push(i, n),
                    Batches::Empty => unreachable!(),
                }
                continue;
            }

            match self.route_typename(typename) {
                Ok((entity, resolver)) => {
                    batches.push_new(entity, resolver, i, n, &mut last_pos);
                }
                // Routing failure: the slot is Failed before any batch starts.
                Err(err) => ctx.add_error_at(&[PathSegment::Index(i)], err),
            }
        }
        batches
    }

    fn resolve_reps<'a>(
        &'a self,
        ctx: ResolveContext<'a>,
        mut reps: Vec<Value>,
    ) -> ResolveFuture<'a> {
        let batches = self.group_batches(&ctx, &reps);
        match batches {
            Batches::Empty => {
                reps.fill(Value::Null);
                ResolveFuture::ready_value(Ok(Value::List(reps)))
            }
            Batches::One(batch) => Self::resolve_one_batch(ctx, reps, batch),
            Batches::Many(batches) => Self::resolve_many_batches(ctx, reps, batches),
        }
    }

    fn resolve_one_batch<'a>(
        ctx: ResolveContext<'a>,
        mut reps: Vec<Value>,
        batch: Batch<'a>,
    ) -> ResolveFuture<'a> {
        let n = reps.len();
        let ectx = EntityContext {
            schema: ctx.schema,
            type_name: batch.entity.type_name,
            data: ctx.data,
            local_context: ctx.local_context,
            variables: ctx.variables,
        };
        if batch.resolver.is_sync_per_item() {
            let entity = batch.entity;
            let resolved = match batch.indices {
                BatchIndices::Contiguous(len) if len == n => {
                    let mut slots = Slots::with_capacity(n, &ctx);
                    for (idx, rep_val) in reps.into_iter().enumerate() {
                        let Value::Object(fields) = rep_val else {
                            unreachable!("routed slot must hold Value::Object");
                        };
                        let item = batch
                            .resolver
                            .resolve_entity_sync(ectx, Representation { fields })
                            .expect("is_sync_per_item resolver must return Ok");
                        slots.push_item(idx, entity, item);
                    }
                    slots.into_resolved()
                }
                BatchIndices::Contiguous(len) => {
                    let mut slots = Slots::new(n, &ctx);
                    for (idx, rep_val) in reps.into_iter().take(len).enumerate() {
                        let Value::Object(fields) = rep_val else {
                            unreachable!("routed slot must hold Value::Object");
                        };
                        let item = batch
                            .resolver
                            .resolve_entity_sync(ectx, Representation { fields })
                            .expect("is_sync_per_item resolver must return Ok");
                        slots.settle_item(idx, entity, item);
                    }
                    slots.into_resolved()
                }
                BatchIndices::Sparse(idxs) => {
                    let mut slots = Slots::new(n, &ctx);
                    for idx in idxs {
                        let Value::Object(fields) = std::mem::replace(&mut reps[idx], Value::Null)
                        else {
                            unreachable!("routed slot must hold Value::Object");
                        };
                        let item = batch
                            .resolver
                            .resolve_entity_sync(ectx, Representation { fields })
                            .expect("is_sync_per_item resolver must return Ok");
                        slots.settle_item(idx, entity, item);
                    }
                    slots.into_resolved()
                }
            };
            return ResolveFuture::Ready(Ok(resolved));
        }
        let representations = take_representations(&mut reps, &batch.indices);
        drop(reps);
        match batch.resolver.resolve_entities_sync(ectx, representations) {
            Ok(result) => {
                let mut slots = Slots::new(n, &ctx);
                slots.settle_batch(batch.entity, batch.indices, result);
                ResolveFuture::Ready(Ok(slots.into_resolved()))
            }
            Err(representations) => {
                let join = JoinOne::new(batch.resolver.resolve_entities(ectx, representations));
                let entity = batch.entity;
                let indices = batch.indices;
                ResolveFuture::pending(async move {
                    let result = join.await;
                    let mut slots = Slots::new(n, &ctx);
                    slots.settle_batch(entity, indices, result);
                    Ok(slots.into_resolved())
                })
            }
        }
    }

    fn resolve_many_batches<'a>(
        ctx: ResolveContext<'a>,
        mut reps: Vec<Value>,
        batches: Vec<Batch<'a>>,
    ) -> ResolveFuture<'a> {
        let n = reps.len();
        let schema = ctx.schema;
        let data = ctx.data;
        let local_context = ctx.local_context;
        let variables = ctx.variables;

        if batches.iter().all(|b| b.resolver.is_sync_per_item()) {
            let mut slots = Slots::new(n, &ctx);
            for batch in batches {
                let ectx = EntityContext {
                    schema,
                    type_name: batch.entity.type_name,
                    data,
                    local_context,
                    variables,
                };
                let entity = batch.entity;
                match batch.indices {
                    BatchIndices::Contiguous(len) => {
                        for (idx, slot) in reps[..len].iter_mut().enumerate() {
                            let Value::Object(fields) = std::mem::replace(slot, Value::Null) else {
                                unreachable!("routed slot must hold Value::Object");
                            };
                            let item = batch
                                .resolver
                                .resolve_entity_sync(ectx, Representation { fields })
                                .expect("is_sync_per_item resolver must return Ok");
                            slots.settle_item(idx, entity, item);
                        }
                    }
                    BatchIndices::Sparse(idxs) => {
                        for idx in idxs {
                            let Value::Object(fields) =
                                std::mem::replace(&mut reps[idx], Value::Null)
                            else {
                                unreachable!("routed slot must hold Value::Object");
                            };
                            let item = batch
                                .resolver
                                .resolve_entity_sync(ectx, Representation { fields })
                                .expect("is_sync_per_item resolver must return Ok");
                            slots.settle_item(idx, entity, item);
                        }
                    }
                }
            }
            return ResolveFuture::Ready(Ok(slots.into_resolved()));
        }

        let mut pending = Vec::with_capacity(batches.len());
        let mut remaining = 0usize;
        for batch in batches {
            let ectx = EntityContext {
                schema,
                type_name: batch.entity.type_name,
                data,
                local_context,
                variables,
            };
            let representations = take_representations(&mut reps, &batch.indices);
            let slot = match batch.resolver.resolve_entities_sync(ectx, representations) {
                Ok(result) => JoinSlot::Ready(result),
                Err(representations) => {
                    remaining += 1;
                    JoinSlot::Pending(batch.resolver.resolve_entities(ectx, representations))
                }
            };
            pending.push(PendingBatch {
                entity: batch.entity,
                indices: batch.indices,
                slot,
            });
        }
        drop(reps);

        if remaining == 0 {
            let mut slots = Slots::new(n, &ctx);
            for batch in pending {
                let JoinSlot::Ready(result) = batch.slot else {
                    unreachable!("remaining == 0 means every slot is Ready");
                };
                slots.settle_batch(batch.entity, batch.indices, result);
            }
            return ResolveFuture::Ready(Ok(slots.into_resolved()));
        }

        let join = JoinBatches::new(pending, remaining);
        ResolveFuture::pending(async move {
            let finished = join.await;
            let mut slots = Slots::new(n, &ctx);
            for batch in finished {
                let JoinSlot::Ready(result) = batch.slot else {
                    unreachable!("JoinBatches completes only when every slot is Ready");
                };
                slots.settle_batch(batch.entity, batch.indices, result);
            }
            Ok(slots.into_resolved())
        })
    }

    fn route_typename(
        &self,
        typename: &str,
    ) -> Result<(BatchEntity<'_>, &Arc<dyn EntityResolver>), FieldError> {
        let Some(entity) = self.metadata.entities.get(typename) else {
            return Err(FieldError::new(format!(
                "Type \"{typename}\" is not an entity type in this subgraph"
            ))
            .with_extension("code", Value::from("UNKNOWN_ENTITY_TYPE")));
        };
        if !entity.is_resolvable() {
            return Err(FieldError::new(format!(
                "Entity \"{typename}\" is not resolvable by this subgraph (all its keys are resolvable: false)"
            ))
            .with_extension("code", Value::from("ENTITY_NOT_RESOLVABLE")));
        }
        let Some(resolver) = self.registry.get(typename) else {
            return Err(FieldError::new(format!(
                "No entity resolver is registered for type \"{typename}\""
            ))
            .with_extension("code", Value::from("MISSING_ENTITY_RESOLVER")));
        };
        Ok((
            BatchEntity {
                type_name: entity.name.as_str(),
                kind: entity.kind,
            },
            resolver,
        ))
    }
}

/// Explicit single-batch join (`Polling` -> `Done`), avoiding `Vec<JoinSlot>`
/// and `Vec<T>` allocations when a request routes to one entity type.
struct JoinOne<'a, T> {
    state: JoinOneState<'a, T>,
}

enum JoinOneState<'a, T> {
    Polling(BoxFuture<'a, T>),
    Done,
}

impl<'a, T> JoinOne<'a, T> {
    fn new(fut: BoxFuture<'a, T>) -> Self {
        Self {
            state: JoinOneState::Polling(fut),
        }
    }
}

impl<T> Unpin for JoinOne<'_, T> {}

impl<T> Future for JoinOne<'_, T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let JoinOneState::Polling(fut) = &mut self.state else {
            panic!("JoinOne polled after completion");
        };
        match fut.as_mut().poll(cx) {
            Poll::Ready(v) => {
                self.state = JoinOneState::Done;
                Poll::Ready(v)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

struct PendingBatch<'a> {
    entity: BatchEntity<'a>,
    indices: BatchIndices,
    slot: JoinSlot<'a, EntityBatchResult>,
}

/// Runtime-agnostic join over batched entity futures, preserving input order
/// and keeping metadata inline so async multi-type requests allocate one
/// vector instead of four.
///
/// Each child is one [`JoinSlot`]; the join itself is `Polling` until every
/// slot is `Ready`, then `Done` (polling it again is a contract violation).
struct JoinBatches<'a> {
    state: JoinState<'a>,
}

enum JoinState<'a> {
    Polling {
        slots: Vec<PendingBatch<'a>>,
        /// Number of `Pending` slots.
        remaining: usize,
    },
    Done,
}

enum JoinSlot<'a, T> {
    Pending(BoxFuture<'a, T>),
    Ready(T),
}

impl<'a> JoinBatches<'a> {
    fn new(slots: Vec<PendingBatch<'a>>, remaining: usize) -> Self {
        Self {
            state: JoinState::Polling { slots, remaining },
        }
    }
}

impl Unpin for JoinBatches<'_> {}

impl<'a> Future for JoinBatches<'a> {
    type Output = Vec<PendingBatch<'a>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let JoinState::Polling { slots, remaining } = &mut self.state else {
            panic!("JoinBatches polled after completion");
        };
        for batch in slots.iter_mut() {
            if let JoinSlot::Pending(fut) = &mut batch.slot
                && let Poll::Ready(v) = fut.as_mut().poll(cx)
            {
                batch.slot = JoinSlot::Ready(v);
                *remaining -= 1;
            }
        }
        if *remaining > 0 {
            return Poll::Pending;
        }
        let JoinState::Polling { slots, .. } = std::mem::replace(&mut self.state, JoinState::Done)
        else {
            unreachable!("checked above");
        };
        Poll::Ready(slots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artemis_core::{
        ExecutionRequest, LocalContextTree, LocalContextUpdate, SchemaBuilder, execute,
    };

    fn noop_tree() -> LocalContextTree {
        LocalContextTree::Scoped {
            update: LocalContextUpdate::ExtendMany(OrderedMap::new()),
            items: None,
        }
    }

    fn with_test_ctx(f: impl Fn(&ResolveContext<'_>) + Send + Sync + 'static) {
        let schema = SchemaBuilder::new()
            .add_sdl("type Query { ok: Boolean } type A { id: ID! }")
            .sync_resolver("Query", "ok", move |ctx| {
                f(&ctx);
                Ok(Value::Boolean(true))
            })
            .build()
            .expect("schema");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let resp = rt.block_on(execute(&schema, ExecutionRequest::new("{ ok }")));
        assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    }

    #[test]
    fn slots_settle_item_noop_tree_does_not_allocate_locals() {
        with_test_ctx(|ctx| {
            let entity = BatchEntity {
                type_name: "A",
                kind: EntityKind::Object,
            };
            let mut slots = Slots::new(2, ctx);
            slots.settle_item(
                1,
                entity,
                Ok(ResolvedValue::with_tree(
                    Value::object([("id", Value::from("1"))]),
                    Some(Box::new(noop_tree())),
                )),
            );
            assert!(
                !slots.list.has_locals(),
                "no-op tree must not allocate locals"
            );
        });
    }

    #[test]
    fn slots_settle_item_overwrite_clears_stale_local_context() {
        with_test_ctx(|ctx| {
            let entity = BatchEntity {
                type_name: "A",
                kind: EntityKind::Object,
            };
            // Overwrite with plain entity clears local context.
            let mut slots = Slots::new(2, ctx);
            slots.settle_item(
                0,
                entity,
                Ok(ResolvedValue::new(Value::object([("id", Value::from("0"))])).with_local(42u32)),
            );
            slots.settle_item(
                0,
                entity,
                Ok(ResolvedValue::new(Value::object([(
                    "id",
                    Value::from("0-plain"),
                )]))),
            );
            assert!(!slots.list.has_locals());
            let resolved = slots.into_resolved();
            assert!(
                resolved.local_context.is_none(),
                "overwriting the only scoped slot with a plain value must clear its local context"
            );

            // Overwrite with NotFound (Null) clears both value and local context.
            let mut slots = Slots::new(2, ctx);
            slots.settle_item(
                1,
                entity,
                Ok(ResolvedValue::new(Value::object([("id", Value::from("1"))])).with_local(99u32)),
            );
            slots.settle_item(1, entity, Ok(ResolvedValue::new(Value::Null)));
            assert!(!slots.list.has_locals());
            let resolved = slots.into_resolved();
            assert_eq!(resolved.value, Value::List(vec![Value::Null, Value::Null]));
            assert!(resolved.local_context.is_none());
        });
    }

    #[test]
    fn slots_settle_item_out_of_order_preserves_alignment() {
        with_test_ctx(|ctx| {
            let entity = BatchEntity {
                type_name: "A",
                kind: EntityKind::Object,
            };
            let mut slots = Slots::new(3, ctx);
            // Settle slot 2 first (scoped), slot 0 second (plain), slot 1 third (NotFound).
            slots.settle_item(
                2,
                entity,
                Ok(ResolvedValue::new(Value::object([("id", Value::from("2"))])).with_local(22u32)),
            );
            slots.settle_item(
                0,
                entity,
                Ok(ResolvedValue::new(Value::object([(
                    "id",
                    Value::from("0"),
                )]))),
            );
            slots.settle_item(
                1,
                entity,
                Ok(ResolvedValue::new(Value::Null).with_local(11u32)),
            );
            let resolved = slots.into_resolved();
            let tree = resolved.local_context.expect("slot 2 has local context");
            let (_, items) = tree.split_for_value(&LocalContext::new());
            let items = items.expect("list items");
            assert_eq!(items.len(), 3);
            assert!(items[0].is_none());
            assert!(items[1].is_none(), "NotFound must not attach local context");
            assert_eq!(
                items[2]
                    .as_ref()
                    .unwrap()
                    .split_for_value_ref(&LocalContext::new())
                    .0
                    .get::<u32>(),
                Some(&22)
            );
        });
    }

    #[test]
    fn register_unwraps_arc_without_double_wrapping() {
        let mut reg = EntityResolverRegistry::new();
        let concrete = Arc::new(RepresentationEntityResolver);
        let dyn_arc: Arc<dyn EntityResolver> = Arc::new(RepresentationEntityResolver);
        let concrete_ptr = Arc::as_ptr(&concrete).cast::<()>();
        let dyn_ptr = Arc::as_ptr(&dyn_arc).cast::<()>();

        reg.register("Owned", RepresentationEntityResolver)
            .register("Concrete", Arc::clone(&concrete))
            .register("Dyn", Arc::clone(&dyn_arc));

        assert_eq!(
            Arc::as_ptr(reg.get("Concrete").unwrap()).cast::<()>(),
            concrete_ptr
        );
        assert_eq!(Arc::as_ptr(reg.get("Dyn").unwrap()).cast::<()>(), dyn_ptr);
        assert_eq!(Arc::strong_count(&concrete), 2);
        assert_eq!(Arc::strong_count(&dyn_arc), 2);
    }
}
