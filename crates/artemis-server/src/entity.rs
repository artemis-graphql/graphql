//! Entity resolver adapters that feed `artemis-federation`'s per-type
//! [`EntityResolver`] batches, including a dataloader-backed resolver.

use std::future::Future;
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::Arc;

use artemis_core::{BoxFuture, FieldError, Value};
use artemis_dataloader::BatchLoader;
use artemis_federation::{EntityBatchResult, EntityContext, EntityResolver, Representation};

use crate::context::{EntityCtx, Shared};
use crate::error::{Error, codes};
use crate::value::IntoValue;

/// One representation at a time, synchronously.
pub(crate) struct EntityFn<F> {
    pub(crate) f: F,
    pub(crate) shared: Arc<Shared>,
}

impl<F, T> EntityResolver for EntityFn<F>
where
    F: Fn(EntityCtx<'_>, Representation) -> Result<T, Error> + Send + Sync,
    T: IntoValue,
{
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult> {
        let ctx = EntityCtx::new(ctx, &self.shared);
        let out = representations
            .into_iter()
            .map(|r| match (self.f)(ctx, r) {
                Ok(v) => Ok(v.into_value()),
                Err(e) => Err(self.shared.policy.map(e)),
            })
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }
}

/// A whole batch at once, asynchronously.
pub(crate) struct EntityBatchFn<F> {
    pub(crate) f: F,
    pub(crate) shared: Arc<Shared>,
}

impl<F, Fut, T> EntityResolver for EntityBatchFn<F>
where
    F: Fn(EntityCtx<'_>, Vec<Representation>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Vec<Result<T, Error>>, Error>> + Send + 'static,
    T: IntoValue,
{
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult> {
        let fut = (self.f)(EntityCtx::new(ctx, &self.shared), representations);
        let policy = &self.shared.policy;
        Box::pin(async move {
            let items = fut.await.map_err(|e| policy.map(e))?;
            Ok(items
                .into_iter()
                .map(|r| match r {
                    Ok(v) => Ok(v.into_value()),
                    Err(e) => Err(policy.map(e)),
                })
                .collect())
        })
    }
}

/// Resolves a batch through this request's `DataLoader<K, L>`: each
/// representation is projected to a key with `key`, the keys go through
/// one `load_many_ordered`, and the values come back in representation
/// order. A key the loader does not return resolves to `null` (not found).
///
/// The batch is dispatched by the executor together with any other loads of
/// the same level, and the loader's per-request cache is shared with field
/// resolvers using the same loader.
pub(crate) struct LoaderEntity<K, L, KF> {
    pub(crate) key: KF,
    pub(crate) name: Option<String>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) _types: PhantomData<fn() -> (K, L)>,
}

impl<K, L, KF> EntityResolver for LoaderEntity<K, L, KF>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
    L::Value: IntoValue,
    L::Error: Into<Error>,
    KF: Fn(&Representation) -> Option<K> + Send + Sync,
{
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> BoxFuture<'a, EntityBatchResult> {
        let ctx = EntityCtx::new(ctx, &self.shared);
        let loader = match &self.name {
            None => ctx.loader::<K, L>(),
            Some(name) => ctx.loader_named::<K, L>(name),
        };
        let loader = match loader {
            Ok(loader) => loader,
            Err(e) => return Box::pin(std::future::ready(Err(self.shared.policy.map(e)))),
        };
        let mut keys = Vec::with_capacity(representations.len());
        let has_key: Vec<bool> = representations
            .iter()
            .map(|r| match (self.key)(r) {
                Some(k) => {
                    keys.push(k);
                    true
                }
                None => false,
            })
            .collect();
        let fut = loader.load_many_ordered(keys);
        let policy = &self.shared.policy;
        let type_name = ctx.type_name();
        Box::pin(async move {
            let values = fut.await.map_err(|e| policy.map(e.into()))?;
            let mut values = values.into_iter();
            Ok(has_key
                .into_iter()
                .map(|has| {
                    if has {
                        Ok(values
                            .next()
                            .flatten()
                            .map_or(Value::Null, IntoValue::into_value))
                    } else {
                        Err(FieldError::new(format!(
                            "representation of {type_name} does not contain its key fields"
                        ))
                        .with_extension("code", Value::from(codes::BAD_USER_INPUT)))
                    }
                })
                .collect())
        })
    }
}
