//! Core [`BatchLoader`], [`LoaderConfig`], [`DataLoader`], and [`Dispatchable`] types.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::join::JoinAll;
use crate::slot::{LoadFuture, LoadManyFuture, LoadManyOrderedFuture, OrderedEntry, Slot};

/// Trait implemented by backend data sources to load a batch of keys at once.
///
/// The returned `HashMap` maps each found key to its value. Keys omitted from the
/// returned map resolve to `Ok(None)` in [`DataLoader::load`].
pub trait BatchLoader<K>: Send + Sync {
    /// Value type returned for each key.
    type Value: Clone + Send + Sync + 'static;
    /// Error type returned if the batch load fails.
    type Error: Clone + Send + Sync + 'static;

    /// Load values for `keys` in a single batch call.
    fn load(
        &self,
        keys: &[K],
    ) -> impl Future<Output = Result<HashMap<K, Self::Value>, Self::Error>> + Send;
}

/// Configuration options for a [`DataLoader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderConfig {
    /// Enable per-request memoization across dispatches (default: `true`).
    pub caching: bool,
    /// Deduplicate identical keys within the same pending batch even when
    /// `caching` is disabled (default: `true`).
    pub deduplicate: bool,
    /// Optional upper bound on the number of keys passed to a single
    /// [`BatchLoader::load`] call. When exceeded, batches are split into chunks
    /// executed concurrently during [`DataLoader::dispatch`]. `None` means unlimited.
    pub max_batch_size: Option<usize>,
    /// Whether batch errors should be cached when `caching` is enabled (default: `false`).
    pub cache_errors: bool,
}

impl Default for LoaderConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl LoaderConfig {
    /// Create a default configuration: caching enabled, deduplication enabled,
    /// unlimited batch size, and error caching disabled.
    pub const fn new() -> Self {
        Self {
            caching: true,
            deduplicate: true,
            max_batch_size: None,
            cache_errors: false,
        }
    }

    /// Enable or disable per-request caching.
    pub const fn with_caching(mut self, enabled: bool) -> Self {
        self.caching = enabled;
        self
    }

    /// Enable or disable within-batch deduplication (applies when caching is disabled;
    /// when caching is enabled, duplicate keys always share the cached entry).
    pub const fn with_deduplication(mut self, enabled: bool) -> Self {
        self.deduplicate = enabled;
        self
    }

    /// Set the maximum number of keys per [`BatchLoader::load`] invocation.
    ///
    /// A value of `0` is clamped to `1`.
    pub const fn with_max_batch_size(mut self, max_batch_size: usize) -> Self {
        let clamped = if max_batch_size == 0 {
            1
        } else {
            max_batch_size
        };
        self.max_batch_size = Some(clamped);
        self
    }

    /// Remove any maximum batch size limit.
    pub const fn with_unlimited_batch_size(mut self) -> Self {
        self.max_batch_size = None;
        self
    }

    /// Configure whether batch errors are cached (only applies when `caching` is `true`).
    pub const fn with_cache_errors(mut self, enabled: bool) -> Self {
        self.cache_errors = enabled;
        self
    }

    #[inline]
    fn effective_max_batch_size(&self) -> Option<usize> {
        self.max_batch_size.map(|n| n.max(1))
    }
}

enum CacheEntry<V, E> {
    Pending(Arc<Slot<V, E>>),
    Resolved(Result<Option<V>, E>),
}

struct LoaderState<K, V, E> {
    cache: HashMap<K, CacheEntry<V, E>>,
    pending_keys: Vec<K>,
    pending_slots: Vec<Arc<Slot<V, E>>>,
    /// Only used when `caching == false && deduplicate == true`.
    pending_index: HashMap<K, usize>,
    /// True if `pending_keys` may contain duplicate keys (either deduplication is
    /// disabled or a pending key was cleared from the cache before dispatch).
    pending_may_have_dups: bool,
}

impl<K, V, E> LoaderState<K, V, E> {
    fn new() -> Self {
        Self {
            cache: HashMap::new(),
            pending_keys: Vec::new(),
            pending_slots: Vec::new(),
            pending_index: HashMap::new(),
            pending_may_have_dups: false,
        }
    }
}

struct LoaderInner<K, L: BatchLoader<K>> {
    loader: L,
    config: LoaderConfig,
    state: Mutex<LoaderState<K, L::Value, L::Error>>,
}

/// Per-request batching and caching loader wrapping a [`BatchLoader`].
///
/// Cloning a `DataLoader` is cheap (an `Arc` increment) and shares the same
/// pending queue and cache.
pub struct DataLoader<K, L: BatchLoader<K>> {
    inner: Arc<LoaderInner<K, L>>,
}

impl<K, L: BatchLoader<K>> Clone for DataLoader<K, L> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<K, L> std::fmt::Debug for DataLoader<K, L>
where
    L: BatchLoader<K>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f.debug_struct("DataLoader")
            .field("config", &self.inner.config)
            .field("cached", &state.cache.len())
            .field("pending", &state.pending_keys.len())
            .finish()
    }
}

impl<K, L> DataLoader<K, L>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K>,
{
    /// Create a new `DataLoader` with the default [`LoaderConfig`].
    pub fn new(loader: L) -> Self {
        Self::with_config(loader, LoaderConfig::new())
    }

    /// Create a new `DataLoader` with an explicit [`LoaderConfig`].
    pub fn with_config(loader: L, config: LoaderConfig) -> Self {
        Self {
            inner: Arc::new(LoaderInner {
                loader,
                config,
                state: Mutex::new(LoaderState::new()),
            }),
        }
    }

    /// Inspect this loader's configuration.
    pub fn config(&self) -> &LoaderConfig {
        &self.inner.config
    }

    /// Access the underlying [`BatchLoader`].
    pub fn loader(&self) -> &L {
        &self.inner.loader
    }

    /// Enqueue `key` for loading (or return a cached result immediately).
    ///
    /// Enqueuing happens synchronously before the returned [`LoadFuture`] is polled,
    /// so callers may either collect futures and call [`DataLoader::dispatch`]
    /// directly or await them under an executor that drives dispatch between waves.
    pub fn load(&self, key: K) -> LoadFuture<L::Value, L::Error> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.enqueue_locked(&mut state, key)
    }

    /// Enqueue multiple keys under a single lock acquisition, returning a future
    /// that resolves to a `HashMap<K, Value>` of found entries.
    pub fn load_many<I>(&self, keys: I) -> LoadManyFuture<K, L::Value, L::Error>
    where
        I: IntoIterator<Item = K>,
    {
        let iter = keys.into_iter();
        let (lower, _) = iter.size_hint();
        let mut results = HashMap::new();
        let mut pending = Vec::new();
        let mut immediate_error = None;

        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for key in iter {
            if immediate_error.is_some() {
                break;
            }
            if self.inner.config.caching
                && let Some(entry) = state.cache.get(&key)
            {
                match entry {
                    CacheEntry::Resolved(Ok(Some(val))) => {
                        if results.capacity() == 0 && lower > 0 {
                            results.reserve(lower);
                        }
                        results.insert(key, val.clone());
                    }
                    CacheEntry::Resolved(Ok(None)) => {}
                    CacheEntry::Resolved(Err(err)) => {
                        immediate_error = Some(err.clone());
                    }
                    CacheEntry::Pending(slot) => {
                        if pending.capacity() == 0 && lower > 0 {
                            pending.reserve(lower);
                        }
                        pending.push((key, LoadFuture::pending(Arc::clone(slot))));
                    }
                }
                continue;
            }

            let fut = self.enqueue_locked(&mut state, key.clone());
            if pending.capacity() == 0 && lower > 0 {
                pending.reserve(lower);
            }
            pending.push((key, fut));
        }

        LoadManyFuture::new(results, pending, immediate_error)
    }

    /// Enqueue multiple keys under a single lock acquisition, returning a future
    /// that resolves to a `Vec<Option<Value>>` in the exact order of the input keys.
    pub fn load_many_ordered<I>(&self, keys: I) -> LoadManyOrderedFuture<L::Value, L::Error>
    where
        I: IntoIterator<Item = K>,
    {
        let iter = keys.into_iter();
        let (lower, _) = iter.size_hint();
        let mut entries = Vec::with_capacity(lower);
        let mut remaining = 0;
        let mut immediate_error = None;

        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for key in iter {
            if immediate_error.is_some() {
                break;
            }
            if self.inner.config.caching
                && let Some(entry) = state.cache.get(&key)
            {
                match entry {
                    CacheEntry::Resolved(Ok(val)) => {
                        entries.push(OrderedEntry::Ready(val.clone()));
                    }
                    CacheEntry::Resolved(Err(err)) => {
                        immediate_error = Some(err.clone());
                    }
                    CacheEntry::Pending(slot) => {
                        remaining += 1;
                        entries.push(OrderedEntry::Pending(LoadFuture::pending(Arc::clone(slot))));
                    }
                }
                continue;
            }

            let fut = self.enqueue_locked(&mut state, key);
            remaining += 1;
            entries.push(OrderedEntry::Pending(fut));
        }

        LoadManyOrderedFuture::new(entries, remaining, immediate_error)
    }

    fn enqueue_locked(
        &self,
        state: &mut LoaderState<K, L::Value, L::Error>,
        key: K,
    ) -> LoadFuture<L::Value, L::Error> {
        if self.inner.config.caching {
            if let Some(entry) = state.cache.get(&key) {
                return match entry {
                    CacheEntry::Resolved(res) => LoadFuture::ready(res.clone()),
                    CacheEntry::Pending(slot) => LoadFuture::pending(Arc::clone(slot)),
                };
            }

            let slot = Arc::new(Slot::new());
            state
                .cache
                .insert(key.clone(), CacheEntry::Pending(Arc::clone(&slot)));
            state.pending_keys.push(key);
            state.pending_slots.push(Arc::clone(&slot));
            return LoadFuture::pending(slot);
        }

        if self.inner.config.deduplicate {
            if let Some(&idx) = state.pending_index.get(&key) {
                return LoadFuture::pending(Arc::clone(&state.pending_slots[idx]));
            }

            let idx = state.pending_keys.len();
            let slot = Arc::new(Slot::new());
            state.pending_index.insert(key.clone(), idx);
            state.pending_keys.push(key);
            state.pending_slots.push(Arc::clone(&slot));
            return LoadFuture::pending(slot);
        }

        let slot = Arc::new(Slot::new());
        state.pending_may_have_dups = true;
        state.pending_keys.push(key);
        state.pending_slots.push(Arc::clone(&slot));
        LoadFuture::pending(slot)
    }

    /// Prime the cache with `Ok(Some(value))` for `key` if `key` is not already
    /// present in the cache.
    ///
    /// Returns `true` if the entry was inserted, or `false` if caching is disabled
    /// or `key` already exists in the cache.
    pub fn prime(&self, key: K, value: L::Value) -> bool {
        if !self.inner.config.caching {
            return false;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.cache.contains_key(&key) {
            return false;
        }
        state
            .cache
            .insert(key, CacheEntry::Resolved(Ok(Some(value))));
        true
    }

    /// Prime the cache with `Ok(None)` (known-absent key) if `key` is not already
    /// present in the cache.
    ///
    /// Returns `true` if the entry was inserted.
    pub fn prime_none(&self, key: K) -> bool {
        if !self.inner.config.caching {
            return false;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.cache.contains_key(&key) {
            return false;
        }
        state.cache.insert(key, CacheEntry::Resolved(Ok(None)));
        true
    }

    /// Prime the cache with `Ok(Some(value))` for `key`, overwriting any existing
    /// cached entry. No-op when caching is disabled.
    pub fn prime_overwrite(&self, key: K, value: L::Value) {
        if !self.inner.config.caching {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .cache
            .insert(key, CacheEntry::Resolved(Ok(Some(value))));
    }

    /// Prime multiple `(key, value)` pairs under a single lock acquisition,
    /// inserting only keys that are not already present in the cache.
    pub fn prime_many<I>(&self, entries: I)
    where
        I: IntoIterator<Item = (K, L::Value)>,
    {
        if !self.inner.config.caching {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, value) in entries {
            state
                .cache
                .entry(key)
                .or_insert_with(|| CacheEntry::Resolved(Ok(Some(value))));
        }
    }

    /// Remove a single key from the cache.
    pub fn clear(&self, key: &K) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(state.cache.remove(key), Some(CacheEntry::Pending(_))) {
            state.pending_may_have_dups = true;
        }
    }

    /// Remove all entries from the cache.
    pub fn clear_all(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.pending_keys.is_empty() {
            state.pending_may_have_dups = true;
        }
        state.cache.clear();
    }

    /// Number of entries currently stored in the cache.
    pub fn cache_len(&self) -> usize {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cache.len()
    }

    /// Returns `true` if there are keys queued for the next [`DataLoader::dispatch`].
    pub fn has_pending(&self) -> bool {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.pending_keys.is_empty()
    }

    /// Number of keys currently queued for the next [`DataLoader::dispatch`].
    pub fn pending_count(&self) -> usize {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_keys.len()
    }

    /// Dispatch all currently queued keys to the underlying [`BatchLoader`].
    ///
    /// Returns the number of queued keys dispatched (`0` if the queue was empty).
    ///
    /// If [`LoaderConfig::max_batch_size`] is exceeded, the queued keys are split
    /// into chunks of at most `max_batch_size` and executed concurrently.
    pub async fn dispatch(&self) -> usize {
        let (keys, slots, may_have_dups) = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.pending_keys.is_empty() {
                return 0;
            }
            let keys = std::mem::take(&mut state.pending_keys);
            let slots = std::mem::take(&mut state.pending_slots);
            let may_have_dups = state.pending_may_have_dups;
            state.pending_may_have_dups = false;
            if !state.pending_index.is_empty() {
                state.pending_index.clear();
            }
            (keys, slots, may_have_dups)
        };

        let dispatched = keys.len();
        let mut guard = DispatchGuard {
            inner: &self.inner,
            keys: &keys,
            slots: &slots,
            armed: true,
        };

        let max_batch = self.inner.config.effective_max_batch_size();
        match max_batch {
            Some(chunk_size) if keys.len() > chunk_size => {
                let mut futs: Vec<Pin<Box<dyn Future<Output = ()> + Send + '_>>> =
                    Vec::with_capacity(keys.len().div_ceil(chunk_size));
                for (chunk_keys, chunk_slots) in
                    keys.chunks(chunk_size).zip(slots.chunks(chunk_size))
                {
                    let inner = &self.inner;
                    futs.push(Box::pin(async move {
                        let result = inner.loader.load(chunk_keys).await;
                        resolve_batch(inner, chunk_keys, chunk_slots, result, may_have_dups);
                    }));
                }
                JoinAll::new(futs).await;
            }
            _ => {
                let result = self.inner.loader.load(&keys).await;
                resolve_batch(&self.inner, &keys, &slots, result, may_have_dups);
            }
        }

        guard.armed = false;
        dispatched
    }
}

fn resolve_batch<K, L>(
    inner: &LoaderInner<K, L>,
    keys: &[K],
    slots: &[Arc<Slot<L::Value, L::Error>>],
    result: Result<HashMap<K, L::Value>, L::Error>,
    may_have_dups: bool,
) where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K>,
{
    match result {
        Ok(mut map) => {
            if inner.config.caching {
                let mut resolved_values = Vec::with_capacity(keys.len());
                {
                    let mut state = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (key, slot) in keys.iter().zip(slots.iter()) {
                        let val = if may_have_dups {
                            map.get(key).cloned()
                        } else {
                            map.remove(key)
                        };
                        if let Some(entry) = state.cache.get_mut(key)
                            && matches!(entry, CacheEntry::Pending(s) if Arc::ptr_eq(s, slot))
                        {
                            *entry = CacheEntry::Resolved(Ok(val.clone()));
                        }
                        resolved_values.push(val);
                    }
                }
                for (slot, val) in slots.iter().zip(resolved_values) {
                    slot.resolve(Ok(val));
                }
            } else {
                for (key, slot) in keys.iter().zip(slots.iter()) {
                    let val = if may_have_dups {
                        map.get(key).cloned()
                    } else {
                        map.remove(key)
                    };
                    slot.resolve(Ok(val));
                }
            }
        }
        Err(err) => {
            if inner.config.caching {
                let mut state = inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (key, slot) in keys.iter().zip(slots.iter()) {
                    let is_same_pending = matches!(
                        state.cache.get(key),
                        Some(CacheEntry::Pending(s)) if Arc::ptr_eq(s, slot)
                    );
                    if is_same_pending {
                        if inner.config.cache_errors {
                            state
                                .cache
                                .insert(key.clone(), CacheEntry::Resolved(Err(err.clone())));
                        } else {
                            state.cache.remove(key);
                        }
                    }
                }
            }
            for slot in slots {
                slot.resolve(Err(err.clone()));
            }
        }
    }
}

/// Ensures that if `dispatch()` is cancelled (dropped mid-flight) or its
/// [`BatchLoader::load`] panics, any unresolved slots are aborted and stale
/// `Pending` cache entries are cleaned up rather than hanging waiters forever.
struct DispatchGuard<'a, K, L>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K>,
{
    inner: &'a LoaderInner<K, L>,
    keys: &'a [K],
    slots: &'a [Arc<Slot<L::Value, L::Error>>],
    armed: bool,
}

impl<K, L> Drop for DispatchGuard<'_, K, L>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K>,
{
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.inner.config.caching {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (key, slot) in self.keys.iter().zip(self.slots.iter()) {
                let is_same_pending = matches!(
                    state.cache.get(key),
                    Some(CacheEntry::Pending(s)) if Arc::ptr_eq(s, slot)
                );
                if is_same_pending {
                    state.cache.remove(key);
                }
            }
        }
        for slot in self.slots {
            slot.abort();
        }
    }
}

/// Object-safe dispatch interface implemented by every [`DataLoader`].
///
/// Used by [`LoaderRegistry`](crate::LoaderRegistry) and external executors
/// (such as `artemis-core`) to drive batching without knowing concrete key/value types.
pub trait Dispatchable: Send + Sync {
    /// Returns `true` if this loader has keys waiting to be dispatched.
    fn has_pending(&self) -> bool;

    /// Returns the number of keys currently queued for dispatch.
    fn pending_count(&self) -> usize;

    /// Dispatch all currently queued keys, returning the number of keys dispatched.
    fn dispatch_boxed(&self) -> Pin<Box<dyn Future<Output = usize> + Send + '_>>;

    /// Clear all cached entries in this loader.
    fn clear_all(&self);
}

impl<K, L> Dispatchable for DataLoader<K, L>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    L: BatchLoader<K> + 'static,
{
    fn has_pending(&self) -> bool {
        DataLoader::has_pending(self)
    }

    fn pending_count(&self) -> usize {
        DataLoader::pending_count(self)
    }

    fn dispatch_boxed(&self) -> Pin<Box<dyn Future<Output = usize> + Send + '_>> {
        Box::pin(self.dispatch())
    }

    fn clear_all(&self) {
        DataLoader::clear_all(self);
    }
}
