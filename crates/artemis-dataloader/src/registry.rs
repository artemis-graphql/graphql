//! Request-scoped [`LoaderRegistry`] for managing heterogeneous [`DataLoader`]s.

use std::any::{Any, TypeId};
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;

use crate::hash::FastHashMap;
use crate::join::{BoxedDispatchFuture, INLINE_JOIN_CAP, JoinAllSum};
use crate::loader::{BatchLoader, DataLoader, Dispatchable};

/// Registries with at most this many loaders scan `loaders` linearly instead of
/// allocating hash maps for `by_type` / `by_name`.
const SMALL_REGISTRY_LIMIT: usize = 8;

trait RegisteredLoader: Dispatchable + Any + Send + Sync {
    fn as_any(&self) -> &dyn Any;
}

impl<K, L> RegisteredLoader for DataLoader<K, L>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
{
    fn as_any(&self) -> &dyn Any {
        self
    }
}

enum RegistryKey {
    Type(TypeId),
    Named(String),
    /// Key was moved into `by_type` / `by_name` once the registry crossed
    /// `SMALL_REGISTRY_LIMIT`.
    Indexed,
}

struct RegistryEntry {
    key: RegistryKey,
    loader: Box<dyn RegisteredLoader>,
}

/// A request-scoped registry of heterogeneous [`DataLoader`] instances.
///
/// Loaders are registered once when constructing the request context (either by
/// their concrete `(K, L)` type or by a string name) and then looked up lock-free
/// via `&self` during execution. Calling [`LoaderRegistry::dispatch_all`] dispatches
/// every loader with pending keys concurrently.
#[derive(Default)]
pub struct LoaderRegistry {
    loaders: Vec<RegistryEntry>,
    by_type: FastHashMap<TypeId, usize>,
    by_name: FastHashMap<String, usize>,
    /// `true` once `loaders.len()` has exceeded [`SMALL_REGISTRY_LIMIT`] and
    /// `by_type` / `by_name` are populated and kept in sync.
    indexed: bool,
}

impl std::fmt::Debug for LoaderRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoaderRegistry")
            .field("loader_count", &self.loaders.len())
            .field("pending_count", &self.pending_count())
            .finish_non_exhaustive()
    }
}

impl LoaderRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    #[cold]
    #[inline(never)]
    fn build_indices(&mut self) {
        self.indexed = true;
        for (idx, entry) in self.loaders.iter_mut().enumerate() {
            match std::mem::replace(&mut entry.key, RegistryKey::Indexed) {
                RegistryKey::Type(type_id) => {
                    self.by_type.insert(type_id, idx);
                }
                RegistryKey::Named(name) => {
                    self.by_name.insert(name, idx);
                }
                RegistryKey::Indexed => {}
            }
        }
    }

    /// Register a [`DataLoader`] keyed by its concrete `(K, L)` type.
    ///
    /// If a loader with the same `(K, L)` was previously registered by type, it is
    /// replaced.
    /// If the replaced loader was its last handle, keys still queued on it are
    /// aborted (see [`DataLoader`]).
    pub fn register<K, L>(&mut self, loader: DataLoader<K, L>) -> &mut Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        let type_id = TypeId::of::<DataLoader<K, L>>();
        let existing = if self.indexed {
            self.by_type.get(&type_id).copied()
        } else {
            self.loaders
                .iter()
                .position(|entry| matches!(entry.key, RegistryKey::Type(id) if id == type_id))
        };
        if let Some(idx) = existing {
            self.loaders[idx].loader = Box::new(loader);
        } else {
            let idx = self.loaders.len();
            if self.indexed {
                self.by_type.insert(type_id, idx);
                self.loaders.push(RegistryEntry {
                    key: RegistryKey::Indexed,
                    loader: Box::new(loader),
                });
            } else {
                self.loaders.push(RegistryEntry {
                    key: RegistryKey::Type(type_id),
                    loader: Box::new(loader),
                });
                if self.loaders.len() > SMALL_REGISTRY_LIMIT {
                    self.build_indices();
                }
            }
        }
        self
    }

    /// Builder-style variant of [`LoaderRegistry::register`].
    pub fn with<K, L>(mut self, loader: DataLoader<K, L>) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        self.register(loader);
        self
    }

    /// Register a [`DataLoader`] under a string name (useful when registering
    /// multiple loaders sharing the same `(K, L)` types).
    ///
    /// If a loader with the same name was previously registered, it is replaced.
    /// If the replaced loader was its last handle, keys still queued on it are
    /// aborted (see [`DataLoader`]).
    pub fn register_named<K, L>(
        &mut self,
        name: impl Into<String>,
        loader: DataLoader<K, L>,
    ) -> &mut Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        let name = name.into();
        let existing = if self.indexed {
            self.by_name.get(&name).copied()
        } else {
            self.loaders
                .iter()
                .position(|entry| matches!(&entry.key, RegistryKey::Named(n) if n == &name))
        };
        if let Some(idx) = existing {
            self.loaders[idx].loader = Box::new(loader);
        } else {
            let idx = self.loaders.len();
            if self.indexed {
                self.by_name.insert(name, idx);
                self.loaders.push(RegistryEntry {
                    key: RegistryKey::Indexed,
                    loader: Box::new(loader),
                });
            } else {
                self.loaders.push(RegistryEntry {
                    key: RegistryKey::Named(name),
                    loader: Box::new(loader),
                });
                if self.loaders.len() > SMALL_REGISTRY_LIMIT {
                    self.build_indices();
                }
            }
        }
        self
    }

    /// Builder-style variant of [`LoaderRegistry::register_named`].
    pub fn with_named<K, L>(mut self, name: impl Into<String>, loader: DataLoader<K, L>) -> Self
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        self.register_named(name, loader);
        self
    }

    /// Look up a loader registered by type `(K, L)`.
    #[inline]
    pub fn get<K, L>(&self) -> Option<&DataLoader<K, L>>
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        let type_id = TypeId::of::<DataLoader<K, L>>();
        let loader = if self.indexed {
            let &idx = self.by_type.get(&type_id)?;
            &self.loaders[idx].loader
        } else {
            &self
                .loaders
                .iter()
                .find(|entry| matches!(entry.key, RegistryKey::Type(id) if id == type_id))?
                .loader
        };
        loader.as_any().downcast_ref::<DataLoader<K, L>>()
    }

    /// Look up a loader registered by name, downcasting to `DataLoader<K, L>`.
    ///
    /// Returns `None` if no loader is registered under `name` or if the types do not match.
    #[inline]
    pub fn get_named<K, L>(&self, name: &str) -> Option<&DataLoader<K, L>>
    where
        K: Eq + Hash + Clone + Send + Sync + 'static,
        L: BatchLoader<K> + 'static,
    {
        let loader = if self.indexed {
            let &idx = self.by_name.get(name)?;
            &self.loaders[idx].loader
        } else {
            &self
                .loaders
                .iter()
                .find(|entry| matches!(&entry.key, RegistryKey::Named(n) if n == name))?
                .loader
        };
        loader.as_any().downcast_ref::<DataLoader<K, L>>()
    }

    /// Number of registered loaders.
    pub fn len(&self) -> usize {
        self.loaders.len()
    }

    /// Returns `true` if no loaders are registered.
    pub fn is_empty(&self) -> bool {
        self.loaders.is_empty()
    }

    /// Returns `true` if any registered loader has keys queued for dispatch.
    pub fn has_pending(&self) -> bool {
        self.loaders.iter().any(|entry| entry.loader.has_pending())
    }

    /// Total number of queued keys across all registered loaders.
    pub fn pending_count(&self) -> usize {
        self.loaders
            .iter()
            .map(|entry| entry.loader.pending_count())
            .sum()
    }

    /// Clear caches on all registered loaders.
    pub fn clear_all(&self) {
        for entry in &self.loaders {
            entry.loader.clear_all();
        }
    }

    /// Dispatch a single wave across all registered loaders that currently have pending keys.
    ///
    /// Pending loaders are dispatched concurrently. Returns the total number of queued keys
    /// dispatched across all loaders in this wave (`0` if nothing was pending).
    pub async fn dispatch_all(&self) -> usize {
        let mut inline: [Option<BoxedDispatchFuture<'_>>; INLINE_JOIN_CAP] =
            [const { None }; INLINE_JOIN_CAP];
        let mut inline_count = 0usize;
        let mut spilled: Option<Vec<BoxedDispatchFuture<'_>>> = None;

        for entry in &self.loaders {
            if entry.loader.has_pending() {
                let fut = entry.loader.dispatch_boxed();
                if let Some(vec) = &mut spilled {
                    vec.push(fut);
                } else if inline_count < INLINE_JOIN_CAP {
                    inline[inline_count] = Some(fut);
                    inline_count += 1;
                } else {
                    let mut vec = Vec::with_capacity(self.loaders.len());
                    for slot in &mut inline {
                        if let Some(existing) = slot.take() {
                            vec.push(existing);
                        }
                    }
                    vec.push(fut);
                    spilled = Some(vec);
                }
            }
        }

        if let Some(futs) = spilled {
            JoinAllSum::spilled(futs).await
        } else if inline_count == 1 {
            inline[0].take().expect("one pending future").await
        } else if inline_count > 1 {
            JoinAllSum::inline(inline, inline_count).await
        } else {
            0
        }
    }

    /// Repeatedly call [`LoaderRegistry::dispatch_all`] until no registered loader
    /// has any remaining pending keys.
    ///
    /// Useful when a batch loader triggers secondary loads against another registered
    /// loader. Returns the total number of keys dispatched across all waves.
    pub async fn dispatch_until_empty(&self) -> usize {
        let mut total = 0;
        loop {
            let dispatched = self.dispatch_all().await;
            if dispatched == 0 {
                break;
            }
            total += dispatched;
        }
        total
    }
}

impl Dispatchable for LoaderRegistry {
    fn has_pending(&self) -> bool {
        LoaderRegistry::has_pending(self)
    }

    fn pending_count(&self) -> usize {
        LoaderRegistry::pending_count(self)
    }

    fn dispatch_boxed(&self) -> Pin<Box<dyn Future<Output = usize> + Send + '_>> {
        Box::pin(self.dispatch_all())
    }

    fn clear_all(&self) {
        LoaderRegistry::clear_all(self);
    }
}
