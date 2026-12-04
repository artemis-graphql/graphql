//! Batch-scoped result storage and future types for [`DataLoader`](crate::DataLoader).

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

/// Shared resolution container for all keys queued in a single [`DataLoader`](crate::DataLoader)
/// batch.
///
/// Instead of allocating one `Arc` and one `Mutex` per key, all keys in a pending batch share
/// a single `Arc<Batch<V, E>>` and index into it by `slot_idx`.
///
/// For single-chunk batches (the common case when `max_batch_size` is unset or not exceeded),
/// completion populates [`Batch::fast_outcome`] (`OnceLock`) so [`LoadFuture::poll`] reads
/// results completely lock-free. When no waiters yielded before `dispatch()` completed,
/// `has_waiters` skips locking the internal [`Mutex`] altogether.
pub(crate) struct Batch<V, E> {
    fast_outcome: OnceLock<FastOutcome<V, E>>,
    has_waiters: AtomicBool,
    state: Mutex<BatchInner<V, E>>,
}

enum FastOutcome<V, E> {
    Resolved(Vec<Option<V>>),
    Failed(E),
    Aborted,
}

struct BatchInner<V, E> {
    /// Waiters registered before their slot resolved: `(waiter_id, slot_idx, waker)`.
    waiters: Vec<(NonZeroU32, u32, Waker)>,
    next_waiter_id: u32,
    /// Populated only when `max_batch_size` splits a batch into multiple chunks.
    partial: Option<Vec<SlotOutcome<V, E>>>,
}

enum SlotOutcome<V, E> {
    Pending,
    Resolved(Result<Option<V>, E>),
    Aborted,
}

impl<V, E> Batch<V, E> {
    pub(crate) fn new() -> Self {
        Self {
            fast_outcome: OnceLock::new(),
            has_waiters: AtomicBool::new(false),
            state: Mutex::new(BatchInner {
                waiters: Vec::new(),
                next_waiter_id: 1,
                partial: None,
            }),
        }
    }

    /// Resolve the entire single-chunk batch with `values` (indexed 1:1 with queued keys)
    /// and wake any registered waiters.
    pub(crate) fn resolve_all_ok(&self, values: Vec<Option<V>>) {
        self.set_fast_outcome(FastOutcome::Resolved(values));
    }

    /// Fail the entire single-chunk batch with `err` and wake any registered waiters.
    pub(crate) fn resolve_all_err(&self, err: E) {
        self.set_fast_outcome(FastOutcome::Failed(err));
    }

    fn set_fast_outcome(&self, outcome: FastOutcome<V, E>) {
        if self.fast_outcome.set(outcome).is_err() {
            return;
        }
        // Pairs with the `SeqCst` store to `has_waiters` in `LoadFuture::poll`.
        fence(Ordering::SeqCst);
        if self.has_waiters.load(Ordering::SeqCst) {
            let waiters = {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut guard.waiters)
            };
            for (_, _, waker) in waiters {
                waker.wake();
            }
        }
    }

    /// Prepare per-slot storage for a batch split across multiple `max_batch_size` chunks.
    pub(crate) fn init_partial(&self, len: usize) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut slots = Vec::with_capacity(len);
        slots.resize_with(len, || SlotOutcome::Pending);
        guard.partial = Some(slots);
    }

    /// Resolve a contiguous chunk `[start..start + values.len()]` in a multi-chunk batch
    /// and wake only the waiters attached to that range.
    pub(crate) fn resolve_chunk_ok(&self, start: usize, values: Vec<Option<V>>) {
        let end = start + values.len();
        let to_wake = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(slots) = guard.partial.as_mut() {
                for (offset, val) in values.into_iter().enumerate() {
                    let slot = &mut slots[start + offset];
                    if matches!(slot, SlotOutcome::Pending) {
                        *slot = SlotOutcome::Resolved(Ok(val));
                    }
                }
            }
            extract_range_waiters(&mut guard.waiters, start, end)
        };
        for waker in to_wake {
            waker.wake();
        }
    }

    /// Fail a contiguous chunk `[start..start + len]` in a multi-chunk batch
    /// and wake waiters attached to that range.
    pub(crate) fn resolve_chunk_err(&self, start: usize, len: usize, err: E)
    where
        E: Clone,
    {
        let end = start + len;
        let to_wake = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(slots) = guard.partial.as_mut() {
                for slot in &mut slots[start..end] {
                    if matches!(slot, SlotOutcome::Pending) {
                        *slot = SlotOutcome::Resolved(Err(err.clone()));
                    }
                }
            }
            extract_range_waiters(&mut guard.waiters, start, end)
        };
        for waker in to_wake {
            waker.wake();
        }
    }

    /// Mark any still-pending slots as aborted (if `dispatch()` was cancelled or panicked)
    /// and wake all remaining waiters.
    pub(crate) fn abort_unresolved(&self) {
        if self.fast_outcome.get().is_some() {
            return;
        }
        let waiters = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(slots) = guard.partial.as_mut() {
                for slot in slots.iter_mut() {
                    if matches!(slot, SlotOutcome::Pending) {
                        *slot = SlotOutcome::Aborted;
                    }
                }
                std::mem::take(&mut guard.waiters)
            } else {
                drop(guard);
                self.set_fast_outcome(FastOutcome::Aborted);
                return;
            }
        };
        for (_, _, waker) in waiters {
            waker.wake();
        }
    }

    fn unregister(&self, waiter_id: NonZeroU32) {
        if self.fast_outcome.get().is_some() {
            return;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = guard.waiters.iter().position(|(id, _, _)| *id == waiter_id) {
            guard.waiters.swap_remove(pos);
        }
    }
}

fn extract_range_waiters(
    waiters: &mut Vec<(NonZeroU32, u32, Waker)>,
    start: usize,
    end: usize,
) -> Vec<Waker> {
    let mut ready = Vec::new();
    let mut i = 0;
    while i < waiters.len() {
        let slot_idx = waiters[i].1 as usize;
        if slot_idx >= start && slot_idx < end {
            let (_, _, waker) = waiters.swap_remove(i);
            ready.push(waker);
        } else {
            i += 1;
        }
    }
    ready
}

#[inline]
fn read_fast_outcome<V: Clone, E: Clone>(
    outcome: &FastOutcome<V, E>,
    slot_idx: u32,
) -> Result<Option<V>, E> {
    match outcome {
        FastOutcome::Resolved(values) => Ok(values[slot_idx as usize].clone()),
        FastOutcome::Failed(err) => Err(err.clone()),
        FastOutcome::Aborted => {
            panic!("artemis-dataloader: dispatch was cancelled or panicked before resolving key")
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
        batch: Arc<Batch<V, E>>,
        slot_idx: u32,
        waiter_id: Option<NonZeroU32>,
    },
    Completed,
}

impl<V, E> LoadFuture<V, E> {
    pub(crate) fn ready(result: Result<Option<V>, E>) -> Self {
        Self {
            inner: LoadFutureInner::Ready(Some(result)),
        }
    }

    pub(crate) fn pending(batch: Arc<Batch<V, E>>, slot_idx: u32) -> Self {
        Self {
            inner: LoadFutureInner::Pending {
                batch,
                slot_idx,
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
            LoadFutureInner::Pending {
                batch,
                slot_idx,
                waiter_id,
            } => {
                // Lock-free fast path for resolved single-chunk batches.
                if let Some(outcome) = batch.fast_outcome.get() {
                    let out = read_fast_outcome(outcome, *slot_idx);
                    this.inner = LoadFutureInner::Completed;
                    return Poll::Ready(out);
                }

                let mut guard = batch
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);

                // Publish that a waiter is entering before re-checking `fast_outcome`,
                // pairing with the `SeqCst` fence + load in `Batch::set_fast_outcome`.
                batch.has_waiters.store(true, Ordering::SeqCst);

                if let Some(outcome) = batch.fast_outcome.get() {
                    let out = read_fast_outcome(outcome, *slot_idx);
                    drop(guard);
                    this.inner = LoadFutureInner::Completed;
                    return Poll::Ready(out);
                }

                if let Some(slots) = guard.partial.as_ref() {
                    match &slots[*slot_idx as usize] {
                        SlotOutcome::Resolved(res) => {
                            let out = res.clone();
                            drop(guard);
                            this.inner = LoadFutureInner::Completed;
                            return Poll::Ready(out);
                        }
                        SlotOutcome::Aborted => {
                            drop(guard);
                            this.inner = LoadFutureInner::Completed;
                            panic!(
                                "artemis-dataloader: dispatch was cancelled or panicked before resolving key"
                            );
                        }
                        SlotOutcome::Pending => {}
                    }
                }

                if let Some(id) = *waiter_id
                    && let Some((_, _, waker)) =
                        guard.waiters.iter_mut().find(|(wid, _, _)| *wid == id)
                {
                    waker.clone_from(cx.waker());
                    return Poll::Pending;
                }

                let raw_id = guard.next_waiter_id;
                guard.next_waiter_id = raw_id
                    .checked_add(1)
                    .expect("waiter id overflow in single batch");
                let id = NonZeroU32::new(raw_id).expect("waiter id starts at 1");
                *waiter_id = Some(id);
                guard.waiters.push((id, *slot_idx, cx.waker().clone()));
                Poll::Pending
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
            batch,
            waiter_id: Some(id),
            ..
        } = &self.inner
        {
            batch.unregister(*id);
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
                    if this.results.capacity() == 0 {
                        this.results.reserve(this.pending.len());
                    }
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
