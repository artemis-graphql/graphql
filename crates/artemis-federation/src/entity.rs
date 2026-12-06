//! Entity resolution: the `_Any` scalar, the [`EntityResolver`] batch
//! interface, the per-type registry, and the `Query._entities` resolver that
//! routes representations by `__typename`, batches them per type, and
//! returns results in the original representation order.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use artemis_core::{
    BoxFuture, FieldError, FieldResolver, OrderedMap, PathSegment, RequestData, ResolveContext,
    ResolveFuture, ScalarCoercer, Schema, Value,
};

use crate::transform::{EntityKind, SubgraphMetadata};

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
            Value::Object(fields) if fields.get("__typename").and_then(Value::as_str).is_some() => {
                Some(Self { fields })
            }
            _ => None,
        }
    }

    /// The representation's `__typename`.
    pub fn typename(&self) -> &str {
        self.fields
            .get("__typename")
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
}

/// Result of one entity batch: one result per representation, in order, or
/// an error that fails the whole batch.
///
/// `Ok(Value::Null)` means "not found": the entity is `null` without an error.
pub type EntityBatchResult = Result<Vec<Result<Value, FieldError>>, FieldError>;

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
            .map(|r| (self.0)(ctx, r))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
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
            .map(|r| Ok(r.into_value()))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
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

    /// Register `resolver` for entity type `type_name` (replacing any previous one).
    pub fn register(
        &mut self,
        type_name: impl Into<String>,
        resolver: impl EntityResolver + 'static,
    ) -> &mut Self {
        self.register_arc(type_name, Arc::new(resolver))
    }

    /// Register a shared resolver.
    pub fn register_arc(
        &mut self,
        type_name: impl Into<String>,
        resolver: Arc<dyn EntityResolver>,
    ) -> &mut Self {
        self.resolvers.insert(type_name.into(), resolver);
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
}

/// Check that `value` is a valid `_Any` representation.
pub fn coerce_any(value: &Value) -> Result<(), FieldError> {
    let Value::Object(map) = value else {
        return Err(FieldError::new(
            "_Any must be an object with a string \"__typename\"",
        ));
    };
    match map.get("__typename") {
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

struct Batch<'r> {
    type_name: &'r str,
    is_interface: bool,
    resolver: &'r Arc<dyn EntityResolver>,
    indices: Vec<usize>,
    representations: Vec<Representation>,
}

impl FieldResolver for EntitiesResolver {
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        let Some(Value::List(reps)) = ctx.arg("representations") else {
            return ResolveFuture::ready(Err(FieldError::new(
                "_entities requires a list of representations",
            )));
        };
        let mut out = vec![Value::Null; reps.len()];
        let mut batches: Vec<Batch<'a>> = Vec::new();
        for (i, rep) in reps.iter().enumerate() {
            match self.route(rep) {
                Ok((type_name, is_interface, resolver)) => {
                    let pos = if let Some(p) = batches.iter().position(|b| b.type_name == type_name)
                    {
                        p
                    } else {
                        batches.push(Batch {
                            type_name,
                            is_interface,
                            resolver,
                            indices: Vec::new(),
                            representations: Vec::new(),
                        });
                        batches.len() - 1
                    };
                    let batch = &mut batches[pos];
                    batch.indices.push(i);
                    batch.representations.push(Representation {
                        fields: rep.as_object().cloned().unwrap_or_default(),
                    });
                }
                Err(err) => ctx.add_error_at(&[PathSegment::Index(i)], err),
            }
        }
        if batches.is_empty() {
            return ResolveFuture::ready(Ok(Value::List(out)));
        }

        let schema = ctx.schema;
        let data = ctx.data;
        let variables = ctx.variables;
        let mut metas = Vec::with_capacity(batches.len());
        let mut futures = Vec::with_capacity(batches.len());
        for batch in batches {
            let ectx = EntityContext {
                schema,
                type_name: batch.type_name,
                data,
                variables,
            };
            futures.push(batch.resolver.resolve_entities(ectx, batch.representations));
            metas.push((batch.type_name, batch.is_interface, batch.indices));
        }

        ResolveFuture::pending(async move {
            let results = JoinAll::new(futures).await;
            for ((type_name, is_interface, indices), result) in metas.into_iter().zip(results) {
                match result {
                    Ok(values) if values.len() == indices.len() => {
                        for (idx, value) in indices.into_iter().zip(values) {
                            match value.and_then(|v| finish_entity(v, type_name, is_interface)) {
                                Ok(v) => out[idx] = v,
                                Err(e) => ctx.add_error_at(&[PathSegment::Index(idx)], e),
                            }
                        }
                    }
                    Ok(values) => {
                        let err = FieldError::new(format!(
                            "Entity resolver for \"{type_name}\" returned {} results for {} representations",
                            values.len(),
                            indices.len()
                        ));
                        for idx in indices {
                            ctx.add_error_at(&[PathSegment::Index(idx)], err.clone());
                        }
                    }
                    Err(err) => {
                        for idx in indices {
                            ctx.add_error_at(&[PathSegment::Index(idx)], err.clone());
                        }
                    }
                }
            }
            Ok(Value::List(out))
        })
    }
}

impl EntitiesResolver {
    fn route<'s>(
        &'s self,
        rep: &Value,
    ) -> Result<(&'s str, bool, &'s Arc<dyn EntityResolver>), FieldError> {
        coerce_any(rep)?;
        let typename = rep
            .as_object()
            .and_then(|o| o.get("__typename"))
            .and_then(Value::as_str)
            .unwrap_or_default();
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
            entity.name.as_str(),
            entity.kind == EntityKind::Interface,
            resolver,
        ))
    }
}

/// Validate an entity resolver result and ensure it carries `__typename`.
fn finish_entity(value: Value, type_name: &str, is_interface: bool) -> Result<Value, FieldError> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Object(mut map) => {
            if !map.contains_key("__typename") {
                if is_interface {
                    return Err(FieldError::new(format!(
                        "Entity resolver for interface \"{type_name}\" must return objects with a \"__typename\""
                    )));
                }
                map.insert("__typename".to_owned(), Value::String(type_name.to_owned()));
            }
            Ok(Value::Object(map))
        }
        _ => Err(FieldError::new(format!(
            "Entity resolver for \"{type_name}\" must return an object or null"
        ))),
    }
}

/// Runtime-agnostic join over boxed futures, preserving input order.
struct JoinAll<'a, T> {
    futures: Vec<Option<BoxFuture<'a, T>>>,
    results: Vec<Option<T>>,
    remaining: usize,
}

impl<'a, T> JoinAll<'a, T> {
    fn new(futures: Vec<BoxFuture<'a, T>>) -> Self {
        let remaining = futures.len();
        let results = futures.iter().map(|_| None).collect();
        Self {
            futures: futures.into_iter().map(Some).collect(),
            results,
            remaining,
        }
    }
}

impl<T> Unpin for JoinAll<'_, T> {}

impl<T> Future for JoinAll<'_, T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<T>> {
        let this = &mut *self;
        for (slot, result) in this.futures.iter_mut().zip(this.results.iter_mut()) {
            if let Some(fut) = slot
                && let Poll::Ready(v) = fut.as_mut().poll(cx)
            {
                *result = Some(v);
                *slot = None;
                this.remaining -= 1;
            }
        }
        if this.remaining == 0 {
            Poll::Ready(
                this.results
                    .iter_mut()
                    .map(|r| r.take().expect("every future completed"))
                    .collect(),
            )
        } else {
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_coercion() {
        let ok = Value::object([("__typename", Value::from("P")), ("id", Value::Int(1))]);
        assert!(coerce_any(&ok).is_ok());
        assert_eq!(AnyCoercer.parse_value(&ok).unwrap(), ok);
        assert!(coerce_any(&Value::Int(1)).is_err());
        assert!(coerce_any(&Value::object([("id", Value::Int(1))])).is_err());
        assert!(coerce_any(&Value::object([("__typename", Value::Int(1))])).is_err());
        assert!(AnyCoercer.parse_value(&Value::Null).is_err());
    }

    #[test]
    fn representation_accessors() {
        let rep = Representation::new(Value::object([
            ("__typename", Value::from("P")),
            ("id", Value::Int(1)),
        ]))
        .unwrap();
        assert_eq!(rep.typename(), "P");
        assert_eq!(rep.get("id"), Some(&Value::Int(1)));
        assert_eq!(rep.fields().len(), 2);
        assert!(Representation::new(Value::Int(1)).is_none());
        assert!(Representation::new(Value::object([("id", Value::Int(1))])).is_none());
    }

    #[test]
    fn finish_entity_fills_typename() {
        let v = finish_entity(Value::object([("id", Value::Int(1))]), "P", false).unwrap();
        assert_eq!(
            v.as_object().unwrap().get("__typename"),
            Some(&Value::from("P"))
        );
        assert!(finish_entity(Value::object([("id", Value::Int(1))]), "I", true).is_err());
        assert_eq!(finish_entity(Value::Null, "P", false).unwrap(), Value::Null);
        assert!(finish_entity(Value::Int(1), "P", false).is_err());
    }

    #[test]
    fn join_all_preserves_order() {
        let futs: Vec<BoxFuture<'_, usize>> = (0..5_usize)
            .map(|i| Box::pin(async move { i * 2 }) as BoxFuture<'_, usize>)
            .collect();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(rt.block_on(JoinAll::new(futs)), vec![0, 2, 4, 6, 8]);
    }
}
