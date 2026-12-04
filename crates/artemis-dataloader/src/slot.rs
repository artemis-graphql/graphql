//! Shared result slot and future types for [`DataLoader`](crate::DataLoader).

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

/// Shared slot connecting a queued batch key to one or more awaiting [`LoadFuture`]s.
///
/// The single-waiter common case stores its [`Waker`] inline without allocating a `Vec`.
/// Deduplicated concurrent waiters overflow into `rest`.
pub(crate) struct Slot<V, E> {
    state: Mutex<SlotState<V, E>>,
}

enum SlotState<V, E> {
    Pending {
        first: Option<(usize, Waker)>,
        rest: Vec<(usize, Waker)>,
        next_id: usize,
    },
    Resolved(Option<Result<Option<V>, E>>),
    Aborted,
}

impl<V, E> Slot<V, E> {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(SlotState::Pending {
                first: None,
                rest: Vec::new(),
                next_id: 0,
            }),
        }
    }

    /// Resolve this slot with `result` and wake all registered waiters.
    ///
    /// Releases the internal lock before invoking any [`Waker`] to avoid
    /// re-entrant lock contention or deadlocks on single-threaded executors.
    pub(crate) fn resolve(&self, result: Result<Option<V>, E>) {
        let prev = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(*guard, SlotState::Pending { .. }) {
                return;
            }
            std::mem::replace(&mut *guard, SlotState::Resolved(Some(result)))
        };

        wake_waiters(prev);
    }

    /// Mark this slot as aborted (e.g., if `dispatch()` was cancelled or panicked)
    /// and wake any registered waiters. No-op if already resolved.
    pub(crate) fn abort(&self) {
        let prev = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(*guard, SlotState::Pending { .. }) {
                return;
            }
            std::mem::replace(&mut *guard, SlotState::Aborted)
        };

        wake_waiters(prev);
    }

    fn unregister(&self, waiter_id: usize) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let SlotState::Pending { first, rest, .. } = &mut *guard {
            if let Some((id, _)) = first
                && *id == waiter_id
            {
                *first = rest.pop();
                return;
            }
            if let Some(pos) = rest.iter().position(|(id, _)| *id == waiter_id) {
                rest.swap_remove(pos);
            }
        }
    }
}

fn wake_waiters<V, E>(state: SlotState<V, E>) {
    if let SlotState::Pending { first, rest, .. } = state {
        if let Some((_, waker)) = first {
            waker.wake();
        }
        for (_, waker) in rest {
            waker.wake();
        }
    }
}

/// Future returned by [`DataLoader::load`](crate::DataLoader::load).
///
/// Resolves to:
/// - `Ok(Some(value))` when the batch loader returned a value for the key (or cache hit),
/// - `Ok(None)` when the batch loader succeeded without returning an entry for the key,
/// - `Err(error)` when the batch loader returned an error.
pub struct LoadFuture<V, E> {
    inner: LoadFutureInner<V, E>,
}

enum LoadFutureInner<V, E> {
    Ready(Option<Result<Option<V>, E>>),
    Pending {
        slot: Arc<Slot<V, E>>,
        waiter_id: Option<usize>,
    },
    Completed,
}

impl<V, E> LoadFuture<V, E> {
    pub(crate) fn ready(result: Result<Option<V>, E>) -> Self {
        Self {
            inner: LoadFutureInner::Ready(Some(result)),
        }
    }

    pub(crate) fn pending(slot: Arc<Slot<V, E>>) -> Self {
        Self {
            inner: LoadFutureInner::Pending {
                slot,
                waiter_id: None,
            },
        }
    }
}

impl<V, E> Unpin for LoadFuture<V, E> {}

impl<V, E> Future for LoadFuture<V, E>
where
    V: Clone,
    E: Clone,
{
    type Output = Result<Option<V>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match &mut this.inner {
            LoadFutureInner::Ready(opt) => {
                let res = opt.take().expect("LoadFuture polled after completion");
                this.inner = LoadFutureInner::Completed;
                Poll::Ready(res)
            }
            LoadFutureInner::Pending { slot, waiter_id } => {
                let mut guard = slot
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &mut *guard {
                    SlotState::Resolved(res_opt) => {
                        let out = if Arc::strong_count(slot) == 1 {
                            res_opt.take().expect("resolved slot empty")
                        } else {
                            res_opt.as_ref().expect("resolved slot empty").clone()
                        };
                        drop(guard);
                        this.inner = LoadFutureInner::Completed;
                        Poll::Ready(out)
                    }
                    SlotState::Aborted => {
                        drop(guard);
                        this.inner = LoadFutureInner::Completed;
                        panic!(
                            "artemis-dataloader: dispatch was cancelled or panicked before resolving key"
                        );
                    }
                    SlotState::Pending {
                        first,
                        rest,
                        next_id,
                    } => {
                        if let Some(id) = *waiter_id {
                            if let Some((fid, waker)) = first
                                && *fid == id
                            {
                                waker.clone_from(cx.waker());
                                return Poll::Pending;
                            }
                            if let Some((_, waker)) = rest.iter_mut().find(|(rid, _)| *rid == id) {
                                waker.clone_from(cx.waker());
                                return Poll::Pending;
                            }
                        }

                        let id = *next_id;
                        *next_id += 1;
                        *waiter_id = Some(id);
                        let waker = cx.waker().clone();
                        if first.is_none() {
                            *first = Some((id, waker));
                        } else {
                            rest.push((id, waker));
                        }
                        Poll::Pending
                    }
                }
            }
            LoadFutureInner::Completed => {
                panic!("LoadFuture polled after completion");
            }
        }
    }
}

impl<V, E> Drop for LoadFuture<V, E> {
    fn drop(&mut self) {
        if let LoadFutureInner::Pending {
            slot,
            waiter_id: Some(id),
        } = &self.inner
        {
            slot.unregister(*id);
        }
    }
}

/// Future returned by [`DataLoader::load_many`](crate::DataLoader::load_many).
///
/// Resolves to a `HashMap<K, V>` containing all keys for which a value was found
/// (missing keys are omitted), or the first error encountered.
pub struct LoadManyFuture<K, V, E> {
    results: HashMap<K, V>,
    pending: Vec<(K, LoadFuture<V, E>)>,
    immediate_error: Option<E>,
    completed: bool,
}

impl<K, V, E> LoadManyFuture<K, V, E> {
    pub(crate) fn new(
        results: HashMap<K, V>,
        pending: Vec<(K, LoadFuture<V, E>)>,
        immediate_error: Option<E>,
    ) -> Self {
        Self {
            results,
            pending,
            immediate_error,
            completed: false,
        }
    }
}

impl<K, V, E> Unpin for LoadManyFuture<K, V, E> {}

impl<K, V, E> Future for LoadManyFuture<K, V, E>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    type Output = Result<HashMap<K, V>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(!this.completed, "LoadManyFuture polled after completion");

        if let Some(err) = this.immediate_error.take() {
            this.pending.clear();
            this.results.clear();
            this.completed = true;
            return Poll::Ready(Err(err));
        }

        let mut i = 0;
        while i < this.pending.len() {
            match Pin::new(&mut this.pending[i].1).poll(cx) {
                Poll::Ready(Ok(Some(val))) => {
                    let (key, _) = this.pending.swap_remove(i);
                    this.results.insert(key, val);
                }
                Poll::Ready(Ok(None)) => {
                    this.pending.swap_remove(i);
                }
                Poll::Ready(Err(err)) => {
                    this.pending.clear();
                    this.results.clear();
                    this.completed = true;
                    return Poll::Ready(Err(err));
                }
                Poll::Pending => {
                    i += 1;
                }
            }
        }

        if this.pending.is_empty() {
            this.completed = true;
            Poll::Ready(Ok(std::mem::take(&mut this.results)))
        } else {
            Poll::Pending
        }
    }
}

/// Future returned by [`DataLoader::load_many_ordered`](crate::DataLoader::load_many_ordered).
///
/// Resolves to a `Vec<Option<V>>` preserving the exact order and length of the input keys,
/// or the first error encountered.
pub struct LoadManyOrderedFuture<V, E> {
    entries: Vec<OrderedEntry<V, E>>,
    remaining: usize,
    immediate_error: Option<E>,
    completed: bool,
}

pub(crate) enum OrderedEntry<V, E> {
    Ready(Option<V>),
    Pending(LoadFuture<V, E>),
}

impl<V, E> LoadManyOrderedFuture<V, E> {
    pub(crate) fn new(
        entries: Vec<OrderedEntry<V, E>>,
        remaining: usize,
        immediate_error: Option<E>,
    ) -> Self {
        Self {
            entries,
            remaining,
            immediate_error,
            completed: false,
        }
    }
}

impl<V, E> Unpin for LoadManyOrderedFuture<V, E> {}

impl<V, E> Future for LoadManyOrderedFuture<V, E>
where
    V: Clone,
    E: Clone,
{
    type Output = Result<Vec<Option<V>>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(
            !this.completed,
            "LoadManyOrderedFuture polled after completion"
        );

        if let Some(err) = this.immediate_error.take() {
            this.entries.clear();
            this.completed = true;
            return Poll::Ready(Err(err));
        }

        for entry in &mut this.entries {
            if let OrderedEntry::Pending(fut) = entry {
                match Pin::new(fut).poll(cx) {
                    Poll::Ready(Ok(val)) => {
                        *entry = OrderedEntry::Ready(val);
                        this.remaining -= 1;
                    }
                    Poll::Ready(Err(err)) => {
                        this.entries.clear();
                        this.completed = true;
                        return Poll::Ready(Err(err));
                    }
                    Poll::Pending => {}
                }
            }
        }

        if this.remaining == 0 {
            this.completed = true;
            let values = std::mem::take(&mut this.entries)
                .into_iter()
                .map(|entry| match entry {
                    OrderedEntry::Ready(v) => v,
                    OrderedEntry::Pending(_) => unreachable!("remaining == 0"),
                })
                .collect();
            Poll::Ready(Ok(values))
        } else {
            Poll::Pending
        }
    }
}
