//! Batch-scoped result storage and future types for [`DataLoader`](crate::DataLoader).

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

use crate::lifecycle::{WaiterEffect, WaiterEvent, WaiterPhase, waiter_transition};

/// Shared resolution container for all keys queued in a single [`DataLoader`](crate::DataLoader)
/// batch.
///
/// Instead of allocating one `Arc` and one `Mutex` per key, all keys in a pending batch share
/// a single `Arc<Batch<V, E>>` and index into it by `slot_idx`.
///
/// Both single-chunk batches (`fast_outcome`) and `max_batch_size`-split multi-chunk batches
/// (`chunked`) publish results through `OnceLock` so reads are completely lock-free. When no
/// waiters yielded before completion, `has_waiters` skips locking the internal [`Mutex`]
/// altogether.
pub(crate) struct Batch<V, E> {
    fast_outcome: OnceLock<FastOutcome<V, E>>,
    chunked: OnceLock<Box<ChunkedOutcome<V, E>>>,
    has_waiters: AtomicBool,
    state: Mutex<BatchInner>,
}

struct ChunkedOutcome<V, E> {
    chunk_size: usize,
    /// `chunk_size.trailing_zeros()` when `chunk_size` is a power of two, else `u8::MAX`.
    chunk_shift: u8,
    chunk_mask: usize,
    chunks: Box<[OnceLock<FastOutcome<V, E>>]>,
}

impl<V, E> ChunkedOutcome<V, E> {
    #[inline]
    fn split_index(&self, idx: usize) -> (usize, usize) {
        if self.chunk_shift == u8::MAX {
            (idx / self.chunk_size, idx % self.chunk_size)
        } else {
            (idx >> self.chunk_shift, idx & self.chunk_mask)
        }
    }
}

enum FastOutcome<V, E> {
    Resolved(Vec<Option<V>>),
    Failed(E),
    Aborted,
}

struct BatchInner {
    /// Waiters registered before their slot resolved: `(waiter_id, slot_idx, waker)`.
    waiters: Vec<(NonZeroU32, u32, Waker)>,
    next_waiter_id: u32,
}

impl<V, E> Batch<V, E> {
    pub(crate) fn new() -> Self {
        Self {
            fast_outcome: OnceLock::new(),
            chunked: OnceLock::new(),
            has_waiters: AtomicBool::new(false),
            state: Mutex::new(BatchInner {
                waiters: Vec::new(),
                next_waiter_id: 1,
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

    /// Lock-free read of a single-chunk or chunked batch outcome if it has already resolved.
    #[inline]
    pub(crate) fn try_read_fast(&self, slot_idx: u32) -> Option<Result<Option<V>, E>>
    where
        V: Clone,
        E: Clone,
    {
        if let Some(outcome) = self.fast_outcome.get() {
            return Some(read_fast_outcome(outcome, slot_idx));
        }
        if let Some(chunked) = self.chunked.get() {
            return read_chunked_outcome(chunked, slot_idx);
        }
        None
    }
}

#[cold]
#[inline(never)]
fn read_chunked_outcome<V: Clone, E: Clone>(
    chunked: &ChunkedOutcome<V, E>,
    slot_idx: u32,
) -> Option<Result<Option<V>, E>> {
    let (chunk_idx, offset) = chunked.split_index(slot_idx as usize);
    let outcome = chunked.chunks[chunk_idx].get()?;
    Some(read_fast_outcome(
        outcome,
        u32::try_from(offset).expect("chunk offset exceeds u32::MAX"),
    ))
}

impl<V, E> Batch<V, E> {
    /// Lock-free: whether `slot_idx` already has an outcome (value, error or
    /// abort), so its publisher owns any waiter entry registered on it.
    #[inline]
    fn is_published(&self, slot_idx: u32) -> bool {
        if self.fast_outcome.get().is_some() {
            return true;
        }
        self.chunked.get().is_some_and(|chunked| {
            let (chunk_idx, _) = chunked.split_index(slot_idx as usize);
            chunked.chunks[chunk_idx].get().is_some()
        })
    }

    /// Publish that a waiter is about to re-check outcomes and register under
    /// `self.state`.
    ///
    /// Pairs with [`Self::has_waiters_after_publish`] via full `SeqCst` fences on
    /// both sides (Dekker pattern): on ARMv8.3+ (`FEAT_LRCPC`), `OnceLock::get`
    /// compiles to `LDAPR` (`Acquire`), which can reorder ahead of a bare `STLR`
    /// (`SeqCst` store) without an explicit `fence(Ordering::SeqCst)`.
    #[inline]
    fn mark_has_waiters(&self) {
        self.has_waiters.store(true, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    /// Check whether any waiter may have registered after publishing an outcome
    /// via `OnceLock::set` (`Release`).
    #[inline]
    fn has_waiters_after_publish(&self) -> bool {
        fence(Ordering::SeqCst);
        self.has_waiters.load(Ordering::Relaxed)
    }

    fn set_fast_outcome(&self, outcome: FastOutcome<V, E>) {
        if self.fast_outcome.set(outcome).is_err() {
            return;
        }
        if self.has_waiters_after_publish() {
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

    /// Prepare lock-free per-chunk storage for a batch split across multiple
    /// `max_batch_size` chunks.
    pub(crate) fn init_chunks(&self, num_chunks: usize, chunk_size: usize) {
        let mut chunks = Vec::with_capacity(num_chunks);
        chunks.resize_with(num_chunks, OnceLock::new);
        let chunk_shift = if chunk_size.is_power_of_two() {
            u8::try_from(chunk_size.trailing_zeros()).expect("shift fits in u8")
        } else {
            u8::MAX
        };
        let _ = self.chunked.set(Box::new(ChunkedOutcome {
            chunk_size,
            chunk_shift,
            chunk_mask: chunk_size - 1,
            chunks: chunks.into_boxed_slice(),
        }));
    }

    /// Resolve a contiguous chunk `[start..start + values.len()]` in a multi-chunk batch
    /// lock-free and wake only the waiters attached to that range.
    pub(crate) fn resolve_chunk_ok(&self, chunk_idx: usize, start: usize, values: Vec<Option<V>>) {
        let end = start + values.len();
        self.set_chunk_outcome(chunk_idx, start, end, FastOutcome::Resolved(values));
    }

    /// Fail a contiguous chunk `[start..start + len]` in a multi-chunk batch
    /// lock-free and wake waiters attached to that range.
    pub(crate) fn resolve_chunk_err(&self, chunk_idx: usize, start: usize, len: usize, err: E) {
        let end = start + len;
        self.set_chunk_outcome(chunk_idx, start, end, FastOutcome::Failed(err));
    }

    fn set_chunk_outcome(
        &self,
        chunk_idx: usize,
        start: usize,
        end: usize,
        outcome: FastOutcome<V, E>,
    ) {
        let Some(chunked) = self.chunked.get() else {
            return;
        };
        if chunked.chunks[chunk_idx].set(outcome).is_err() {
            return;
        }
        if self.has_waiters_after_publish() {
            let to_wake = {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                extract_range_waiters(&mut guard.waiters, start, end)
            };
            for waker in to_wake {
                waker.wake();
            }
        }
    }

    /// Mark any still-pending slots as aborted (if `dispatch()` was cancelled or panicked)
    /// and wake all remaining waiters.
    pub(crate) fn abort_unresolved(&self) {
        if self.fast_outcome.get().is_some() {
            return;
        }
        if let Some(chunked) = self.chunked.get() {
            for slot in &chunked.chunks {
                let _ = slot.set(FastOutcome::Aborted);
            }
            if self.has_waiters_after_publish() {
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
            return;
        }
        self.set_fast_outcome(FastOutcome::Aborted);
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

/// Reading a slot whose batch was aborted: its `dispatch()` was cancelled or
/// panicked, or its `DataLoader` was dropped with the key still queued.
#[cold]
#[inline(never)]
#[track_caller]
fn aborted() -> ! {
    panic!(
        "artemis-dataloader: dispatch was cancelled or panicked, or the DataLoader was dropped, \
         before resolving key"
    )
}

#[inline]
fn read_fast_outcome<V: Clone, E: Clone>(
    outcome: &FastOutcome<V, E>,
    slot_idx: u32,
) -> Result<Option<V>, E> {
    match outcome {
        FastOutcome::Resolved(values) => Ok(values[slot_idx as usize].clone()),
        FastOutcome::Failed(err) => Err(err.clone()),
        FastOutcome::Aborted => aborted(),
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
    Ready(Result<Option<V>, E>),
    Pending {
        batch: Arc<Batch<V, E>>,
        slot_idx: u32,
        waiter: Waiter,
    },
    Completed,
}

impl<V, E> LoadFuture<V, E> {
    #[inline]
    pub(crate) fn ready(result: Result<Option<V>, E>) -> Self {
        Self {
            inner: LoadFutureInner::Ready(result),
        }
    }

    #[inline]
    pub(crate) fn pending(batch: Arc<Batch<V, E>>, slot_idx: u32) -> Self {
        Self {
            inner: LoadFutureInner::Pending {
                batch,
                slot_idx,
                waiter: Waiter::Unregistered,
            },
        }
    }
}

impl<V, E> Unpin for LoadFuture<V, E> {}

#[cold]
#[inline(never)]
#[track_caller]
fn polled_after_completion() -> ! {
    panic!("LoadFuture polled after completion")
}

#[cold]
#[inline(never)]
fn poll_pending_slow<V: Clone, E: Clone>(
    batch: &Batch<V, E>,
    slot_idx: u32,
    waiter: &mut Waiter,
    cx: &mut Context<'_>,
) -> Option<Result<Option<V>, E>> {
    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Publish that a waiter is entering before re-checking outcomes.
    batch.mark_has_waiters();

    if let Some(out) = batch.try_read_fast(slot_idx) {
        drop(guard);
        waiter.settle(batch, slot_idx, WaiterEvent::Finish);
        return Some(out);
    }

    waiter.park(&mut guard, slot_idx, cx.waker());
    None
}

impl<V, E> Future for LoadFuture<V, E>
where
    V: Clone,
    E: Clone,
{
    type Output = Result<Option<V>, E>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match &mut this.inner {
            LoadFutureInner::Ready(_) => {
                let LoadFutureInner::Ready(res) =
                    std::mem::replace(&mut this.inner, LoadFutureInner::Completed)
                else {
                    unreachable!("matched Ready above");
                };
                Poll::Ready(res)
            }
            LoadFutureInner::Pending {
                batch,
                slot_idx,
                waiter,
            } => {
                // Lock-free fast path for resolved single-chunk or chunked batches.
                if let Some(out) = batch.try_read_fast(*slot_idx) {
                    waiter.settle(batch, *slot_idx, WaiterEvent::Finish);
                    this.inner = LoadFutureInner::Completed;
                    return Poll::Ready(out);
                }

                if let Some(out) = poll_pending_slow(batch, *slot_idx, waiter, cx) {
                    this.inner = LoadFutureInner::Completed;
                    return Poll::Ready(out);
                }

                Poll::Pending
            }
            LoadFutureInner::Completed => polled_after_completion(),
        }
    }
}

/// One future's entry in a batch's waiter list: the explicit form of the
/// [`WaiterPhase`] machine in `src/lifecycle.rs`. Every future that can wait
/// on a batch keeps exactly one of these and changes it only through
/// [`Waiter::park`] and [`Waiter::settle`].
///
/// It is as small as the `Option<NonZeroU32>` it replaces: the slot it waits
/// on is passed in by the owner (a `LoadFuture` always waits on its own slot;
/// the multi-key futures keep theirs in [`SlotWaiter`]).
#[derive(Clone, Copy)]
pub(crate) enum Waiter {
    Unregistered,
    /// `id` names the entry in `BatchInner::waiters`.
    Registered(NonZeroU32),
}

impl Waiter {
    #[inline]
    fn phase<V, E>(self, batch: &Batch<V, E>, slot_idx: u32) -> WaiterPhase {
        match self {
            Self::Unregistered => WaiterPhase::Unregistered,
            Self::Registered(_) if batch.is_published(slot_idx) => {
                WaiterPhase::RegisteredOnPublished
            }
            Self::Registered(_) => WaiterPhase::Registered,
        }
    }

    /// `WaiterEvent::Park`: the poll returns `Pending` and waits on
    /// `slot_idx`. Called with the batch lock held; refreshes this future's
    /// entry if the publisher has not taken it, else pushes a new one.
    fn park(&mut self, guard: &mut BatchInner, slot_idx: u32, waker: &Waker) {
        // Every phase parks the same way (checked at compile time by
        // `PARK_ALWAYS_REGISTERS`), so the phase is not computed here.
        if let Self::Registered(id) = *self
            && let Some((_, existing_slot, existing_waker)) =
                guard.waiters.iter_mut().find(|(wid, _, _)| *wid == id)
        {
            *existing_slot = slot_idx;
            existing_waker.clone_from(waker);
            return;
        }

        let raw_id = guard.next_waiter_id;
        guard.next_waiter_id = raw_id
            .checked_add(1)
            .expect("waiter id overflow in single batch");
        let id = NonZeroU32::new(raw_id).expect("waiter id starts at 1");
        guard.waiters.push((id, slot_idx, waker.clone()));
        *self = Self::Registered(id);
    }

    /// `WaiterEvent::Finish` or `WaiterEvent::Drop`, for a future registered
    /// on `slot_idx`. Must be called without the batch lock held.
    #[inline]
    fn settle<V, E>(&mut self, batch: &Batch<V, E>, slot_idx: u32, event: WaiterEvent) {
        // Fast path: `UNREGISTERED_SETTLE_IS_NOOP` checks at compile time that
        // `Unregistered` on `Finish` or `Drop` is always `(Unregistered, Nothing)`.
        if matches!(*self, Self::Unregistered) {
            return;
        }
        self.settle_registered(batch, slot_idx, event);
    }

    #[cold]
    #[inline(never)]
    fn settle_registered<V, E>(&mut self, batch: &Batch<V, E>, slot_idx: u32, event: WaiterEvent) {
        let (_, effect) = waiter_transition(self.phase(batch, slot_idx), event);
        match effect {
            WaiterEffect::Nothing => {}
            WaiterEffect::Unregister => {
                if let Self::Registered(id) = *self {
                    batch.unregister(id);
                }
            }
            WaiterEffect::Register => unreachable!("only Park registers"),
        }
        *self = Self::Unregistered;
    }
}

/// `waiter_transition(Unregistered, Finish | Drop)` is `(Unregistered, Nothing)`,
/// which is what lets [`Waiter::settle`] return immediately when unregistered.
const _: () = {
    let events = [WaiterEvent::Finish, WaiterEvent::Drop];
    let mut i = 0;
    while i < events.len() {
        let (next, effect) = waiter_transition(WaiterPhase::Unregistered, events[i]);
        assert!(matches!(next, WaiterPhase::Unregistered));
        assert!(matches!(effect, WaiterEffect::Nothing));
        i += 1;
    }
};

/// `waiter_transition(phase, Park)` is `Register` from every phase, which is
/// what lets [`Waiter::park`] skip computing the phase.
const PARK_ALWAYS_REGISTERS: () = {
    let phases = [
        WaiterPhase::Unregistered,
        WaiterPhase::Registered,
        WaiterPhase::RegisteredOnPublished,
    ];
    let mut i = 0;
    while i < phases.len() {
        assert!(matches!(
            waiter_transition(phases[i], WaiterEvent::Park).1,
            WaiterEffect::Register
        ));
        i += 1;
    }
};
const _: () = PARK_ALWAYS_REGISTERS;

/// A [`Waiter`] together with the slot it last parked on, for the
/// single-batch multi-key futures, whose wait slot changes between polls.
#[derive(Clone, Copy)]
pub(crate) struct SlotWaiter {
    waiter: Waiter,
    slot: u32,
}

impl SlotWaiter {
    pub(crate) const UNREGISTERED: Self = Self {
        waiter: Waiter::Unregistered,
        slot: 0,
    };

    fn park<V, E>(
        &mut self,
        _batch: &Batch<V, E>,
        guard: &mut BatchInner,
        slot_idx: u32,
        waker: &Waker,
    ) {
        self.waiter.park(guard, slot_idx, waker);
        self.slot = slot_idx;
    }

    #[inline]
    fn settle<V, E>(&mut self, batch: &Batch<V, E>, event: WaiterEvent) {
        self.waiter.settle(batch, self.slot, event);
    }
}

impl<V, E> Drop for LoadFuture<V, E> {
    #[inline]
    fn drop(&mut self) {
        if let LoadFutureInner::Pending {
            batch,
            slot_idx,
            waiter,
        } = &mut self.inner
        {
            waiter.settle(batch, *slot_idx, WaiterEvent::Drop);
        }
    }
}

pub(crate) enum LoadManyPending<K, V, E> {
    Empty,
    /// All pending keys are contiguous slots `[start_slot .. start_slot + keys.len()]`
    /// in a single [`Batch`].
    SingleContiguous {
        batch: Arc<Batch<V, E>>,
        start_slot: u32,
        keys: Vec<K>,
        waiter: SlotWaiter,
    },
    /// All pending keys belong to a single [`Batch`] at arbitrary `slot_idx` offsets.
    SingleIndexed {
        batch: Arc<Batch<V, E>>,
        entries: Vec<(K, u32)>,
        waiter: SlotWaiter,
    },
    /// Fallback when pending keys span multiple distinct batches.
    Multi(Vec<(K, LoadFuture<V, E>)>),
}

impl<K, V, E> LoadManyPending<K, V, E> {
    pub(crate) fn push_batch_slot(
        &mut self,
        key: K,
        batch: &Arc<Batch<V, E>>,
        slot_idx: u32,
        hint: usize,
    ) {
        match self {
            Self::Empty => {
                let mut entries = Vec::with_capacity(hint);
                entries.push((key, slot_idx));
                *self = Self::SingleIndexed {
                    batch: Arc::clone(batch),
                    entries,
                    waiter: SlotWaiter::UNREGISTERED,
                };
            }
            Self::SingleIndexed {
                batch: existing_batch,
                entries,
                ..
            } => {
                if Arc::ptr_eq(existing_batch, batch) {
                    entries.push((key, slot_idx));
                } else {
                    let old_batch = Arc::clone(existing_batch);
                    let old_entries = std::mem::take(entries);
                    let mut multi = Vec::with_capacity(old_entries.len() + 1);
                    for (k, s) in old_entries {
                        multi.push((k, LoadFuture::pending(Arc::clone(&old_batch), s)));
                    }
                    multi.push((key, LoadFuture::pending(Arc::clone(batch), slot_idx)));
                    *self = Self::Multi(multi);
                }
            }
            Self::SingleContiguous {
                batch: existing_batch,
                start_slot,
                keys,
                ..
            } => {
                if Arc::ptr_eq(existing_batch, batch) {
                    let base = *start_slot;
                    let old_keys = std::mem::take(keys);
                    let mut entries = Vec::with_capacity(old_keys.len() + 1);
                    for (offset, k) in old_keys.into_iter().enumerate() {
                        let s = base + u32::try_from(offset).expect("batch exceeds u32::MAX");
                        entries.push((k, s));
                    }
                    entries.push((key, slot_idx));
                    *self = Self::SingleIndexed {
                        batch: Arc::clone(existing_batch),
                        entries,
                        waiter: SlotWaiter::UNREGISTERED,
                    };
                } else {
                    let old_batch = Arc::clone(existing_batch);
                    let base = *start_slot;
                    let old_keys = std::mem::take(keys);
                    let mut multi = Vec::with_capacity(old_keys.len() + 1);
                    for (offset, k) in old_keys.into_iter().enumerate() {
                        let s = base + u32::try_from(offset).expect("batch exceeds u32::MAX");
                        multi.push((k, LoadFuture::pending(Arc::clone(&old_batch), s)));
                    }
                    multi.push((key, LoadFuture::pending(Arc::clone(batch), slot_idx)));
                    *self = Self::Multi(multi);
                }
            }
            Self::Multi(multi) => {
                multi.push((key, LoadFuture::pending(Arc::clone(batch), slot_idx)));
            }
        }
    }
}

/// Future returned by [`DataLoader::load_many`](crate::DataLoader::load_many).
///
/// Resolves to a `HashMap<K, V>` containing all keys for which a value was found
/// (missing keys are omitted), or the first error encountered.
pub struct LoadManyFuture<K, V, E> {
    results: HashMap<K, V>,
    pending: LoadManyPending<K, V, E>,
    immediate_error: Option<E>,
    completed: bool,
}

impl<K, V, E> LoadManyFuture<K, V, E> {
    pub(crate) fn new(
        results: HashMap<K, V>,
        pending: LoadManyPending<K, V, E>,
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

impl<K, V, E> Drop for LoadManyFuture<K, V, E> {
    #[inline]
    fn drop(&mut self) {
        match &mut self.pending {
            LoadManyPending::SingleContiguous { batch, waiter, .. }
            | LoadManyPending::SingleIndexed { batch, waiter, .. } => {
                waiter.settle(batch, WaiterEvent::Drop);
            }
            LoadManyPending::Empty | LoadManyPending::Multi(_) => {}
        }
    }
}

impl<K, V, E> Unpin for LoadManyFuture<K, V, E> {}

#[inline]
fn resolve_contiguous_fast<K, V, E>(
    outcome: &FastOutcome<V, E>,
    start_slot: u32,
    keys: &mut Vec<K>,
    results: &mut HashMap<K, V>,
) -> Result<(), E>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    match outcome {
        FastOutcome::Resolved(values) => {
            let start = start_slot as usize;
            let slice = &values[start..start + keys.len()];
            if results.capacity() == 0 && !keys.is_empty() {
                results.reserve(keys.len());
            }
            for (key, maybe_val) in keys.drain(..).zip(slice.iter()) {
                if let Some(val) = maybe_val {
                    results.insert(key, val.clone());
                }
            }
            Ok(())
        }
        FastOutcome::Failed(err) => Err(err.clone()),
        FastOutcome::Aborted => aborted(),
    }
}

#[inline]
fn resolve_indexed_fast<K, V, E>(
    outcome: &FastOutcome<V, E>,
    entries: &mut Vec<(K, u32)>,
    results: &mut HashMap<K, V>,
) -> Result<(), E>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    match outcome {
        FastOutcome::Resolved(values) => {
            if results.capacity() == 0 && !entries.is_empty() {
                results.reserve(entries.len());
            }
            for (key, slot_idx) in entries.drain(..) {
                if let Some(val) = &values[slot_idx as usize] {
                    results.insert(key, val.clone());
                }
            }
            Ok(())
        }
        FastOutcome::Failed(err) => Err(err.clone()),
        FastOutcome::Aborted => aborted(),
    }
}

#[cold]
fn poll_many_contiguous_slow<K, V, E>(
    batch: &Arc<Batch<V, E>>,
    start_slot: u32,
    keys: &mut Vec<K>,
    waiter: &mut SlotWaiter,
    results: &mut HashMap<K, V>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), E>>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    let try_chunked = |keys: &mut Vec<K>, results: &mut HashMap<K, V>| -> Result<Option<u32>, E> {
        if let Some(chunked) = batch.chunked.get() {
            let start = start_slot as usize;
            for offset in 0..keys.len() {
                let (chunk_idx, _) = chunked.split_index(start + offset);
                match chunked.chunks[chunk_idx].get() {
                    Some(FastOutcome::Resolved(_)) => {}
                    Some(FastOutcome::Failed(err)) => return Err(err.clone()),
                    Some(FastOutcome::Aborted) => aborted(),
                    None => {
                        return Ok(Some(
                            start_slot + u32::try_from(offset).expect("batch exceeds u32::MAX"),
                        ));
                    }
                }
            }
            if results.capacity() == 0 && !keys.is_empty() {
                results.reserve(keys.len());
            }
            for (offset, key) in keys.drain(..).enumerate() {
                let (chunk_idx, in_chunk) = chunked.split_index(start + offset);
                if let Some(FastOutcome::Resolved(vals)) = chunked.chunks[chunk_idx].get()
                    && let Some(val) = &vals[in_chunk]
                {
                    results.insert(key, val.clone());
                }
            }
            return Ok(None);
        }
        Ok(Some(start_slot))
    };

    if batch.chunked.get().is_some() {
        match try_chunked(keys, results) {
            Ok(None) => return Poll::Ready(Ok(())),
            Err(err) => return Poll::Ready(Err(err)),
            Ok(Some(_)) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_contiguous_fast(outcome, start_slot, keys, results);
        drop(guard);
        return Poll::Ready(res);
    }

    let wait_slot = match try_chunked(keys, results) {
        Ok(None) => {
            drop(guard);
            return Poll::Ready(Ok(()));
        }
        Err(err) => {
            drop(guard);
            return Poll::Ready(Err(err));
        }
        Ok(Some(slot)) => slot,
    };

    waiter.park(batch, &mut guard, wait_slot, cx.waker());
    Poll::Pending
}

#[cold]
fn poll_many_indexed_slow<K, V, E>(
    batch: &Arc<Batch<V, E>>,
    entries: &mut Vec<(K, u32)>,
    waiter: &mut SlotWaiter,
    results: &mut HashMap<K, V>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), E>>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    let drain_ready =
        |entries: &mut Vec<(K, u32)>, results: &mut HashMap<K, V>| -> Result<bool, E> {
            let mut i = 0;
            while i < entries.len() {
                if let Some(res) = batch.try_read_fast(entries[i].1) {
                    match res {
                        Ok(Some(val)) => {
                            if results.capacity() == 0 {
                                results.reserve(entries.len());
                            }
                            let (key, _) = entries.swap_remove(i);
                            results.insert(key, val);
                        }
                        Ok(None) => {
                            entries.swap_remove(i);
                        }
                        Err(err) => return Err(err),
                    }
                } else {
                    i += 1;
                }
            }
            Ok(entries.is_empty())
        };

    if batch.chunked.get().is_some() {
        match drain_ready(entries, results) {
            Ok(true) => return Poll::Ready(Ok(())),
            Err(err) => return Poll::Ready(Err(err)),
            Ok(false) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_indexed_fast(outcome, entries, results);
        drop(guard);
        return Poll::Ready(res);
    }

    if batch.chunked.get().is_some() {
        match drain_ready(entries, results) {
            Ok(true) => {
                drop(guard);
                return Poll::Ready(Ok(()));
            }
            Err(err) => {
                drop(guard);
                return Poll::Ready(Err(err));
            }
            Ok(false) => {}
        }
    }

    let wait_slot = entries[0].1;
    waiter.park(batch, &mut guard, wait_slot, cx.waker());
    Poll::Pending
}

#[cold]
fn poll_many_multi<K, V, E>(
    pending: &mut Vec<(K, LoadFuture<V, E>)>,
    results: &mut HashMap<K, V>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), E>>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    let mut i = 0;
    while i < pending.len() {
        match Pin::new(&mut pending[i].1).poll(cx) {
            Poll::Ready(Ok(Some(val))) => {
                if results.capacity() == 0 {
                    results.reserve(pending.len());
                }
                let (key, _) = pending.swap_remove(i);
                results.insert(key, val);
            }
            Poll::Ready(Ok(None)) => {
                pending.swap_remove(i);
            }
            Poll::Ready(Err(err)) => {
                return Poll::Ready(Err(err));
            }
            Poll::Pending => {
                i += 1;
            }
        }
    }

    if pending.is_empty() {
        Poll::Ready(Ok(()))
    } else {
        Poll::Pending
    }
}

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
            this.pending = LoadManyPending::Empty;
            this.results.clear();
            this.completed = true;
            return Poll::Ready(Err(err));
        }

        let outcome_poll = match &mut this.pending {
            LoadManyPending::Empty => Poll::Ready(Ok(())),
            LoadManyPending::SingleContiguous {
                batch,
                start_slot,
                keys,
                waiter,
            } => {
                let p = if let Some(outcome) = batch.fast_outcome.get() {
                    Poll::Ready(resolve_contiguous_fast(
                        outcome,
                        *start_slot,
                        keys,
                        &mut this.results,
                    ))
                } else {
                    poll_many_contiguous_slow(
                        batch,
                        *start_slot,
                        keys,
                        waiter,
                        &mut this.results,
                        cx,
                    )
                };
                if p.is_ready() {
                    waiter.settle(batch, WaiterEvent::Finish);
                }
                p
            }
            LoadManyPending::SingleIndexed {
                batch,
                entries,
                waiter,
            } => {
                let p = if let Some(outcome) = batch.fast_outcome.get() {
                    Poll::Ready(resolve_indexed_fast(outcome, entries, &mut this.results))
                } else {
                    poll_many_indexed_slow(batch, entries, waiter, &mut this.results, cx)
                };
                if p.is_ready() {
                    waiter.settle(batch, WaiterEvent::Finish);
                }
                p
            }
            LoadManyPending::Multi(pending) => poll_many_multi(pending, &mut this.results, cx),
        };

        match outcome_poll {
            Poll::Ready(Ok(())) => {
                this.pending = LoadManyPending::Empty;
                this.completed = true;
                Poll::Ready(Ok(std::mem::take(&mut this.results)))
            }
            Poll::Ready(Err(err)) => {
                this.pending = LoadManyPending::Empty;
                this.results.clear();
                this.completed = true;
                Poll::Ready(Err(err))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub(crate) enum OrderedSlot<V> {
    Ready(Option<V>),
    Slot(u32),
}

pub(crate) enum OrderedEntry<V, E> {
    Ready(Option<V>),
    Pending(LoadFuture<V, E>),
}

pub(crate) enum LoadManyOrderedState<V, E> {
    Ready(Vec<Option<V>>),
    /// All entries are contiguous misses `[start_slot .. start_slot + len]` in a single [`Batch`].
    SingleContiguous {
        batch: Arc<Batch<V, E>>,
        start_slot: u32,
        len: u32,
        waiter: SlotWaiter,
    },
    /// All pending entries belong to a single [`Batch`], mixed with ready hits or duplicates.
    SingleIndexed {
        batch: Arc<Batch<V, E>>,
        entries: Vec<OrderedSlot<V>>,
        waiter: SlotWaiter,
    },
    /// Fallback when pending entries span multiple distinct batches.
    Multi {
        entries: Vec<OrderedEntry<V, E>>,
        remaining: usize,
    },
    Completed,
}

/// Future returned by [`DataLoader::load_many_ordered`](crate::DataLoader::load_many_ordered).
///
/// Resolves to a `Vec<Option<V>>` preserving the exact order and length of the input keys,
/// or the first error encountered.
pub struct LoadManyOrderedFuture<V, E> {
    state: LoadManyOrderedState<V, E>,
    immediate_error: Option<E>,
}

impl<V, E> LoadManyOrderedFuture<V, E> {
    pub(crate) fn new(state: LoadManyOrderedState<V, E>, immediate_error: Option<E>) -> Self {
        Self {
            state,
            immediate_error,
        }
    }
}

impl<V, E> Drop for LoadManyOrderedFuture<V, E> {
    #[inline]
    fn drop(&mut self) {
        match &mut self.state {
            LoadManyOrderedState::SingleContiguous { batch, waiter, .. }
            | LoadManyOrderedState::SingleIndexed { batch, waiter, .. } => {
                waiter.settle(batch, WaiterEvent::Drop);
            }
            LoadManyOrderedState::Ready(_)
            | LoadManyOrderedState::Multi { .. }
            | LoadManyOrderedState::Completed => {}
        }
    }
}

impl<V, E> Unpin for LoadManyOrderedFuture<V, E> {}

#[inline]
fn resolve_ordered_contiguous_fast<V: Clone, E: Clone>(
    outcome: &FastOutcome<V, E>,
    start_slot: u32,
    len: u32,
) -> Result<Vec<Option<V>>, E> {
    match outcome {
        FastOutcome::Resolved(values) => {
            let start = start_slot as usize;
            Ok(values[start..start + len as usize].to_vec())
        }
        FastOutcome::Failed(err) => Err(err.clone()),
        FastOutcome::Aborted => aborted(),
    }
}

#[inline]
fn resolve_ordered_indexed_fast<V: Clone, E: Clone>(
    outcome: &FastOutcome<V, E>,
    entries: &mut Vec<OrderedSlot<V>>,
) -> Result<Vec<Option<V>>, E> {
    match outcome {
        FastOutcome::Resolved(values) => {
            let out = entries
                .drain(..)
                .map(|entry| match entry {
                    OrderedSlot::Ready(v) => v,
                    OrderedSlot::Slot(idx) => values[idx as usize].clone(),
                })
                .collect();
            Ok(out)
        }
        FastOutcome::Failed(err) => Err(err.clone()),
        FastOutcome::Aborted => aborted(),
    }
}

#[cold]
fn poll_ordered_contiguous_slow<V: Clone, E: Clone>(
    batch: &Arc<Batch<V, E>>,
    start_slot: u32,
    len: u32,
    waiter: &mut SlotWaiter,
    cx: &mut Context<'_>,
) -> Poll<Result<Vec<Option<V>>, E>> {
    let try_chunked = || -> Result<Result<Vec<Option<V>>, u32>, E> {
        if let Some(chunked) = batch.chunked.get() {
            let start = start_slot as usize;
            let count = len as usize;
            for offset in 0..count {
                let (chunk_idx, _) = chunked.split_index(start + offset);
                match chunked.chunks[chunk_idx].get() {
                    Some(FastOutcome::Resolved(_)) => {}
                    Some(FastOutcome::Failed(err)) => return Err(err.clone()),
                    Some(FastOutcome::Aborted) => aborted(),
                    None => {
                        return Ok(Err(
                            start_slot + u32::try_from(offset).expect("batch exceeds u32::MAX")
                        ));
                    }
                }
            }
            let mut out = Vec::with_capacity(count);
            for offset in 0..count {
                let (chunk_idx, in_chunk) = chunked.split_index(start + offset);
                if let Some(FastOutcome::Resolved(vals)) = chunked.chunks[chunk_idx].get() {
                    out.push(vals[in_chunk].clone());
                }
            }
            return Ok(Ok(out));
        }
        Ok(Err(start_slot))
    };

    if batch.chunked.get().is_some() {
        match try_chunked() {
            Ok(Ok(out)) => return Poll::Ready(Ok(out)),
            Err(err) => return Poll::Ready(Err(err)),
            Ok(Err(_)) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_ordered_contiguous_fast(outcome, start_slot, len);
        drop(guard);
        return Poll::Ready(res);
    }

    let wait_slot = match try_chunked() {
        Ok(Ok(out)) => {
            drop(guard);
            return Poll::Ready(Ok(out));
        }
        Err(err) => {
            drop(guard);
            return Poll::Ready(Err(err));
        }
        Ok(Err(slot)) => slot,
    };

    waiter.park(batch, &mut guard, wait_slot, cx.waker());
    Poll::Pending
}

#[cold]
fn poll_ordered_indexed_slow<V: Clone, E: Clone>(
    batch: &Arc<Batch<V, E>>,
    entries: &mut Vec<OrderedSlot<V>>,
    waiter: &mut SlotWaiter,
    cx: &mut Context<'_>,
) -> Poll<Result<Vec<Option<V>>, E>> {
    let try_resolve = |entries: &mut Vec<OrderedSlot<V>>| -> Result<Option<u32>, E> {
        let mut wait_slot = None;
        for entry in entries.iter_mut() {
            if let OrderedSlot::Slot(slot_idx) = *entry {
                if let Some(res) = batch.try_read_fast(slot_idx) {
                    *entry = OrderedSlot::Ready(res?);
                } else if wait_slot.is_none() {
                    wait_slot = Some(slot_idx);
                }
            }
        }
        Ok(wait_slot)
    };

    if batch.chunked.get().is_some() {
        match try_resolve(entries) {
            Ok(None) => {
                let out = entries
                    .drain(..)
                    .map(|entry| match entry {
                        OrderedSlot::Ready(v) => v,
                        OrderedSlot::Slot(_) => unreachable!("no pending slots remain"),
                    })
                    .collect();
                return Poll::Ready(Ok(out));
            }
            Err(err) => return Poll::Ready(Err(err)),
            Ok(Some(_)) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_ordered_indexed_fast(outcome, entries);
        drop(guard);
        return Poll::Ready(res);
    }

    let wait_slot = if batch.chunked.get().is_some() {
        match try_resolve(entries) {
            Ok(None) => {
                let out = entries
                    .drain(..)
                    .map(|entry| match entry {
                        OrderedSlot::Ready(v) => v,
                        OrderedSlot::Slot(_) => unreachable!("no pending slots remain"),
                    })
                    .collect();
                drop(guard);
                return Poll::Ready(Ok(out));
            }
            Err(err) => {
                drop(guard);
                return Poll::Ready(Err(err));
            }
            Ok(Some(slot)) => slot,
        }
    } else {
        entries
            .iter()
            .find_map(|entry| match entry {
                OrderedSlot::Slot(idx) => Some(*idx),
                OrderedSlot::Ready(_) => None,
            })
            .expect("SingleIndexed must contain at least one pending slot")
    };

    waiter.park(batch, &mut guard, wait_slot, cx.waker());
    Poll::Pending
}

impl<V, E> Future for LoadManyOrderedFuture<V, E>
where
    V: Clone,
    E: Clone,
{
    type Output = Result<Vec<Option<V>>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(
            !matches!(this.state, LoadManyOrderedState::Completed),
            "LoadManyOrderedFuture polled after completion"
        );

        if let Some(err) = this.immediate_error.take() {
            this.state = LoadManyOrderedState::Completed;
            return Poll::Ready(Err(err));
        }

        match &mut this.state {
            LoadManyOrderedState::Ready(values) => {
                let out = std::mem::take(values);
                this.state = LoadManyOrderedState::Completed;
                Poll::Ready(Ok(out))
            }
            LoadManyOrderedState::SingleContiguous {
                batch,
                start_slot,
                len,
                waiter,
            } => {
                let outcome_poll = if let Some(outcome) = batch.fast_outcome.get() {
                    Poll::Ready(resolve_ordered_contiguous_fast(outcome, *start_slot, *len))
                } else {
                    poll_ordered_contiguous_slow(batch, *start_slot, *len, waiter, cx)
                };
                match outcome_poll {
                    Poll::Ready(res) => {
                        waiter.settle(batch, WaiterEvent::Finish);
                        this.state = LoadManyOrderedState::Completed;
                        Poll::Ready(res)
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyOrderedState::SingleIndexed {
                batch,
                entries,
                waiter,
            } => {
                let outcome_poll = if let Some(outcome) = batch.fast_outcome.get() {
                    Poll::Ready(resolve_ordered_indexed_fast(outcome, entries))
                } else {
                    poll_ordered_indexed_slow(batch, entries, waiter, cx)
                };
                match outcome_poll {
                    Poll::Ready(res) => {
                        waiter.settle(batch, WaiterEvent::Finish);
                        this.state = LoadManyOrderedState::Completed;
                        Poll::Ready(res)
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyOrderedState::Multi { entries, remaining } => {
                for entry in entries.iter_mut() {
                    if let OrderedEntry::Pending(fut) = entry {
                        match Pin::new(fut).poll(cx) {
                            Poll::Ready(Ok(val)) => {
                                *entry = OrderedEntry::Ready(val);
                                *remaining -= 1;
                            }
                            Poll::Ready(Err(err)) => {
                                this.state = LoadManyOrderedState::Completed;
                                return Poll::Ready(Err(err));
                            }
                            Poll::Pending => {}
                        }
                    }
                }

                if *remaining == 0 {
                    let values = std::mem::take(entries)
                        .into_iter()
                        .map(|entry| match entry {
                            OrderedEntry::Ready(v) => v,
                            OrderedEntry::Pending(_) => unreachable!("remaining == 0"),
                        })
                        .collect();
                    this.state = LoadManyOrderedState::Completed;
                    Poll::Ready(Ok(values))
                } else {
                    Poll::Pending
                }
            }
            LoadManyOrderedState::Completed => {
                unreachable!("asserted non-completed above")
            }
        }
    }
}
