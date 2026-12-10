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
    /// `0` when `max_batch_size` is `None` (every slot resolves together),
    /// otherwise `max_batch_size.max(1)` clamped to `u32::MAX` so parked
    /// waiters can be grouped by chunk before `init_chunks` runs.
    chunk_size: u32,
    /// `chunk_size.trailing_zeros()` when `chunk_size` is a power of two, else `u8::MAX`.
    chunk_shift: u8,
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

/// Non-panicking outcome returned by internal slot/batch reads so futures can
/// transition to `Completed` and settle waiters before calling [`aborted`].
enum Outcome<T, E> {
    Ok(T),
    Err(E),
    Aborted,
}

struct WaiterEntry {
    id: NonZeroU32,
    chunk_idx: u32,
    count: u32,
    waker: Waker,
}

struct BatchInner {
    /// Inline slot for the first distinct `(chunk_idx, Waker)` group. In the
    /// common single-task GraphQL execution case all futures in a wave share
    /// one `Waker` and collapse into this slot with zero heap allocations,
    /// zero reallocs, one `Waker::clone`, and one `Waker::wake`.
    first: Option<WaiterEntry>,
    /// Overflow entries for additional distinct wakers or chunks.
    extra: Vec<WaiterEntry>,
    next_waiter_id: u32,
}

impl BatchInner {
    #[inline]
    fn alloc_id(&mut self) -> NonZeroU32 {
        let raw_id = self.next_waiter_id;
        self.next_waiter_id = raw_id
            .checked_add(1)
            .expect("waiter id overflow in single batch");
        NonZeroU32::new(raw_id).expect("waiter id starts at 1")
    }

    #[inline]
    fn find_by_id_mut(&mut self, id: NonZeroU32) -> Option<&mut WaiterEntry> {
        if let Some(f) = &mut self.first
            && f.id == id
        {
            return Some(f);
        }
        self.extra.iter_mut().find(|e| e.id == id)
    }

    fn insert_waiter(&mut self, chunk_idx: u32, waker: &Waker) -> NonZeroU32 {
        if let Some(f) = &mut self.first {
            if f.chunk_idx == chunk_idx && f.count < u32::MAX && waker.will_wake(&f.waker) {
                f.count += 1;
                return f.id;
            }
        } else if self.extra.is_empty() {
            let id = self.alloc_id();
            self.first = Some(WaiterEntry {
                id,
                chunk_idx,
                count: 1,
                waker: waker.clone(),
            });
            return id;
        }

        // O(1) tail check handles sequential chunks on one task without scanning
        // `extra` linearly when many distinct tasks park concurrently.
        if let Some(last) = self.extra.last_mut()
            && last.chunk_idx == chunk_idx
            && last.count < u32::MAX
            && waker.will_wake(&last.waker)
        {
            last.count += 1;
            return last.id;
        }

        let id = self.alloc_id();
        let entry = WaiterEntry {
            id,
            chunk_idx,
            count: 1,
            waker: waker.clone(),
        };
        if self.first.is_none() {
            self.first = Some(entry);
        } else {
            self.extra.push(entry);
        }
        id
    }
}

impl<V, E> Batch<V, E> {
    pub(crate) fn new(chunk_size: usize) -> Self {
        // Batches panic past `u32::MAX` slots, so any larger `max_batch_size`
        // can never split a batch into multiple chunks (`chunk_size = 0`).
        let chunk_size = u32::try_from(chunk_size).unwrap_or(0);
        let chunk_shift = if chunk_size != 0 && chunk_size.is_power_of_two() {
            u8::try_from(chunk_size.trailing_zeros()).expect("shift fits in u8")
        } else {
            u8::MAX
        };
        Self {
            fast_outcome: OnceLock::new(),
            chunked: OnceLock::new(),
            chunk_size,
            chunk_shift,
            has_waiters: AtomicBool::new(false),
            state: Mutex::new(BatchInner {
                first: None,
                extra: Vec::new(),
                next_waiter_id: 1,
            }),
        }
    }

    #[inline]
    fn chunk_of(&self, slot_idx: u32) -> u32 {
        if self.chunk_size == 0 {
            0
        } else if self.chunk_shift != u8::MAX {
            slot_idx >> self.chunk_shift
        } else {
            slot_idx / self.chunk_size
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
        self.try_read_outcome(slot_idx).map(|out| match out {
            Outcome::Ok(val) => Ok(val),
            Outcome::Err(err) => Err(err),
            Outcome::Aborted => aborted(),
        })
    }

    /// Non-panicking lock-free read of a single-chunk or chunked batch outcome.
    #[inline]
    fn try_read_outcome(&self, slot_idx: u32) -> Option<Outcome<Option<V>, E>>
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
) -> Option<Outcome<Option<V>, E>> {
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
    /// Must be called with `self.state` held. Once `has_waiters` is `true`,
    /// an earlier waiter already executed the `SeqCst` fence + `Acquire` outcome
    /// check before releasing `self.state`; because `self.state` synchronizes
    /// subsequent waiters with that earlier release, subsequent waiters can skip
    /// the redundant `SeqCst` fence.
    #[inline]
    fn mark_has_waiters_locked(&self) {
        if !self.has_waiters.load(Ordering::Relaxed) {
            self.has_waiters.store(true, Ordering::Relaxed);
            fence(Ordering::SeqCst);
        }
    }

    /// Check whether any waiter may have registered after publishing an outcome
    /// via `OnceLock::set` (`Release`).
    #[inline]
    fn has_waiters_after_publish(&self) -> bool {
        fence(Ordering::SeqCst);
        self.has_waiters.load(Ordering::Relaxed)
    }

    fn wake_all_waiters(&self) {
        let (first, extra) = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.first.take(), std::mem::take(&mut guard.extra))
        };
        if let Some(entry) = first {
            entry.waker.wake();
        }
        for entry in extra {
            entry.waker.wake();
        }
    }

    fn set_fast_outcome(&self, outcome: FastOutcome<V, E>) {
        if self.fast_outcome.set(outcome).is_err() {
            return;
        }
        if self.has_waiters_after_publish() {
            self.wake_all_waiters();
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
        let was_unset = self
            .chunked
            .set(Box::new(ChunkedOutcome {
                chunk_size,
                chunk_shift,
                chunk_mask: chunk_size - 1,
                chunks: chunks.into_boxed_slice(),
            }))
            .is_ok();
        debug_assert!(was_unset, "Batch::init_chunks called more than once");
    }

    /// Resolve a contiguous chunk in a multi-chunk batch lock-free and wake
    /// only the waiters attached to `chunk_idx`.
    pub(crate) fn resolve_chunk_ok(&self, chunk_idx: usize, values: Vec<Option<V>>) {
        self.set_chunk_outcome(chunk_idx, FastOutcome::Resolved(values));
    }

    /// Fail a contiguous chunk in a multi-chunk batch lock-free and wake
    /// waiters attached to `chunk_idx`.
    pub(crate) fn resolve_chunk_err(&self, chunk_idx: usize, err: E) {
        self.set_chunk_outcome(chunk_idx, FastOutcome::Failed(err));
    }

    fn set_chunk_outcome(&self, chunk_idx: usize, outcome: FastOutcome<V, E>) {
        let Some(chunked) = self.chunked.get() else {
            return;
        };
        if chunked.chunks[chunk_idx].set(outcome).is_err() {
            return;
        }
        if self.has_waiters_after_publish() {
            let chunk_u32 = u32::try_from(chunk_idx).expect("chunk index exceeds u32::MAX");
            let (first, extra) = {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let first = if guard
                    .first
                    .as_ref()
                    .is_some_and(|entry| entry.chunk_idx == chunk_u32)
                {
                    guard.first.take()
                } else {
                    None
                };
                let extra = extract_chunk_waiters(&mut guard.extra, chunk_u32);
                (first, extra)
            };
            if let Some(entry) = first {
                entry.waker.wake();
            }
            for waker in extra {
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
                self.wake_all_waiters();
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
        if let Some(first) = &mut guard.first
            && first.id == waiter_id
        {
            first.count -= 1;
            if first.count == 0 {
                guard.first = None;
            }
            return;
        }
        if let Some(pos) = guard.extra.iter().position(|e| e.id == waiter_id) {
            guard.extra[pos].count -= 1;
            if guard.extra[pos].count == 0 {
                guard.extra.swap_remove(pos);
            }
        }
    }
}

fn extract_chunk_waiters(waiters: &mut Vec<WaiterEntry>, chunk_idx: u32) -> Vec<Waker> {
    let mut ready = Vec::new();
    let mut i = 0;
    while i < waiters.len() {
        if waiters[i].chunk_idx == chunk_idx {
            let entry = waiters.swap_remove(i);
            ready.push(entry.waker);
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
) -> Outcome<Option<V>, E> {
    match outcome {
        FastOutcome::Resolved(values) => Outcome::Ok(values[slot_idx as usize].clone()),
        FastOutcome::Failed(err) => Outcome::Err(err.clone()),
        FastOutcome::Aborted => Outcome::Aborted,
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
#[track_caller]
fn polled_many_after_completion() -> ! {
    panic!("LoadManyFuture polled after completion")
}

#[cold]
#[inline(never)]
#[track_caller]
fn polled_ordered_after_completion() -> ! {
    panic!("LoadManyOrderedFuture polled after completion")
}

#[inline(never)]
fn poll_pending_slow<V: Clone, E: Clone>(
    batch: &Batch<V, E>,
    slot_idx: u32,
    waiter: &mut Waiter,
    cx: &mut Context<'_>,
) -> Option<Outcome<Option<V>, E>> {
    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Publish that a waiter is entering before re-checking outcomes.
    batch.mark_has_waiters_locked();

    if let Some(out) = batch.try_read_outcome(slot_idx) {
        // `slot_idx` is published, so `Finish` is guaranteed a no-op by
        // `PUBLISHED_FINISH_IS_NOOP`.
        *waiter = Waiter::Unregistered;
        return Some(out);
    }

    waiter.park(&mut guard, batch.chunk_of(slot_idx), cx.waker());
    None
}

impl<V, E> LoadFuture<V, E>
where
    V: Clone,
    E: Clone,
{
    #[inline]
    fn poll_outcome(&mut self, cx: &mut Context<'_>) -> Poll<Outcome<Option<V>, E>> {
        match &mut self.inner {
            LoadFutureInner::Ready(_) => {
                let LoadFutureInner::Ready(res) =
                    std::mem::replace(&mut self.inner, LoadFutureInner::Completed)
                else {
                    unreachable!("matched Ready above");
                };
                match res {
                    Ok(v) => Poll::Ready(Outcome::Ok(v)),
                    Err(e) => Poll::Ready(Outcome::Err(e)),
                }
            }
            LoadFutureInner::Pending {
                batch,
                slot_idx,
                waiter,
            } => {
                // Lock-free fast path for resolved single-chunk or chunked batches.
                if let Some(out) = batch.try_read_outcome(*slot_idx) {
                    // `slot_idx` is published and a `LoadFuture` only ever parks
                    // on its own `slot_idx`, so `Finish` is guaranteed a no-op
                    // by `PUBLISHED_FINISH_IS_NOOP`.
                    self.inner = LoadFutureInner::Completed;
                    return Poll::Ready(out);
                }

                if let Some(out) = poll_pending_slow(batch, *slot_idx, waiter, cx) {
                    self.inner = LoadFutureInner::Completed;
                    return Poll::Ready(out);
                }

                Poll::Pending
            }
            LoadFutureInner::Completed => polled_after_completion(),
        }
    }
}

impl<V, E> Future for LoadFuture<V, E>
where
    V: Clone,
    E: Clone,
{
    type Output = Result<Option<V>, E>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut().poll_outcome(cx) {
            Poll::Ready(Outcome::Ok(val)) => Poll::Ready(Ok(val)),
            Poll::Ready(Outcome::Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Outcome::Aborted) => aborted(),
            Poll::Pending => Poll::Pending,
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
    /// `chunk_idx`. Called with the batch lock held; refreshes this future's
    /// entry if the publisher has not taken it, else joins or inserts one.
    fn park(&mut self, guard: &mut BatchInner, chunk_idx: u32, waker: &Waker) {
        // Every phase parks the same way (checked at compile time by
        // `PARK_ALWAYS_REGISTERS`), so the phase is not computed here.
        if let Self::Registered(id) = *self
            && let Some(existing) = guard.find_by_id_mut(id)
        {
            if existing.chunk_idx == chunk_idx && waker.will_wake(&existing.waker) {
                return;
            }
            if existing.count == 1 {
                existing.chunk_idx = chunk_idx;
                existing.waker.clone_from(waker);
                return;
            }
            existing.count -= 1;
        }

        let id = guard.insert_waiter(chunk_idx, waker);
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

/// `waiter_transition(Unregistered | RegisteredOnPublished, Finish)` is
/// `(Unregistered, Nothing)`, which lets futures skip `Waiter::settle` once
/// their parked slot (or `fast_outcome`) is known to be published.
const _: () = {
    let phases = [
        WaiterPhase::Unregistered,
        WaiterPhase::RegisteredOnPublished,
    ];
    let mut i = 0;
    while i < phases.len() {
        let (next, effect) = waiter_transition(phases[i], WaiterEvent::Finish);
        assert!(matches!(next, WaiterPhase::Unregistered));
        assert!(matches!(effect, WaiterEffect::Nothing));
        i += 1;
    }
};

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
        batch: &Batch<V, E>,
        guard: &mut BatchInner,
        slot_idx: u32,
        waker: &Waker,
    ) {
        self.waiter.park(guard, batch.chunk_of(slot_idx), waker);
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

pub(crate) enum LoadManyState<K, V, E> {
    /// Already resolved during construction (all cache hits, empty input, or a cached error).
    Ready(Result<HashMap<K, V>, E>),
    /// All pending keys are contiguous slots `[start_slot .. start_slot + keys.len()]`
    /// in a single [`Batch`], with no pre-populated cache hits.
    SingleContiguous {
        batch: Arc<Batch<V, E>>,
        start_slot: u32,
        keys: Vec<K>,
        waiter: SlotWaiter,
    },
    /// All pending keys belong to a single [`Batch`] at arbitrary `slot_idx` offsets,
    /// possibly alongside already-resolved cache hits in `results`.
    SingleIndexed {
        batch: Arc<Batch<V, E>>,
        entries: Vec<(K, u32)>,
        waiter: SlotWaiter,
        results: HashMap<K, V>,
    },
    /// Fallback when pending keys span multiple distinct batches.
    Multi {
        pending: Vec<(K, LoadFuture<V, E>)>,
        results: HashMap<K, V>,
    },
    /// Terminal state after returning `Poll::Ready` or aborting.
    Completed,
}

/// Future returned by [`DataLoader::load_many`](crate::DataLoader::load_many).
///
/// Resolves to a `HashMap<K, V>` containing all keys for which a value was found
/// (missing keys are omitted), or the first error encountered.
pub struct LoadManyFuture<K, V, E> {
    state: LoadManyState<K, V, E>,
}

impl<K, V, E> LoadManyFuture<K, V, E> {
    pub(crate) fn new(state: LoadManyState<K, V, E>) -> Self {
        Self { state }
    }
}

impl<K, V, E> Drop for LoadManyFuture<K, V, E> {
    #[inline]
    fn drop(&mut self) {
        match &mut self.state {
            LoadManyState::SingleContiguous { batch, waiter, .. }
            | LoadManyState::SingleIndexed { batch, waiter, .. } => {
                waiter.settle(batch, WaiterEvent::Drop);
            }
            LoadManyState::Ready(_) | LoadManyState::Multi { .. } | LoadManyState::Completed => {}
        }
    }
}

impl<K, V, E> Unpin for LoadManyFuture<K, V, E> {}

#[inline]
fn resolve_contiguous_fast<K, V, E>(
    outcome: &FastOutcome<V, E>,
    start_slot: u32,
    keys: &mut Vec<K>,
) -> Outcome<HashMap<K, V>, E>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    match outcome {
        FastOutcome::Resolved(values) => {
            let start = start_slot as usize;
            let slice = &values[start..start + keys.len()];
            let mut results = HashMap::with_capacity(keys.len());
            for (key, maybe_val) in keys.drain(..).zip(slice.iter()) {
                if let Some(val) = maybe_val {
                    results.insert(key, val.clone());
                }
            }
            Outcome::Ok(results)
        }
        FastOutcome::Failed(err) => Outcome::Err(err.clone()),
        FastOutcome::Aborted => Outcome::Aborted,
    }
}

#[inline]
fn resolve_indexed_fast<K, V, E>(
    outcome: &FastOutcome<V, E>,
    entries: &mut Vec<(K, u32)>,
    results: &mut HashMap<K, V>,
) -> Outcome<(), E>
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
            Outcome::Ok(())
        }
        FastOutcome::Failed(err) => Outcome::Err(err.clone()),
        FastOutcome::Aborted => Outcome::Aborted,
    }
}

#[cold]
fn poll_many_contiguous_slow<K, V, E>(
    batch: &Arc<Batch<V, E>>,
    start_slot: u32,
    keys: &mut Vec<K>,
    waiter: &mut SlotWaiter,
    cx: &mut Context<'_>,
) -> Poll<Outcome<HashMap<K, V>, E>>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    let try_chunked = |keys: &mut Vec<K>| -> Outcome<Result<HashMap<K, V>, u32>, E> {
        if let Some(chunked) = batch.chunked.get() {
            let start = start_slot as usize;
            for offset in 0..keys.len() {
                let (chunk_idx, _) = chunked.split_index(start + offset);
                match chunked.chunks[chunk_idx].get() {
                    Some(FastOutcome::Resolved(_)) => {}
                    Some(FastOutcome::Failed(err)) => return Outcome::Err(err.clone()),
                    Some(FastOutcome::Aborted) => return Outcome::Aborted,
                    None => {
                        return Outcome::Ok(Err(
                            start_slot + u32::try_from(offset).expect("batch exceeds u32::MAX")
                        ));
                    }
                }
            }
            let mut results = HashMap::with_capacity(keys.len());
            for (offset, key) in keys.drain(..).enumerate() {
                let (chunk_idx, in_chunk) = chunked.split_index(start + offset);
                if let Some(FastOutcome::Resolved(vals)) = chunked.chunks[chunk_idx].get()
                    && let Some(val) = &vals[in_chunk]
                {
                    results.insert(key, val.clone());
                }
            }
            return Outcome::Ok(Ok(results));
        }
        Outcome::Ok(Err(start_slot))
    };

    if batch.chunked.get().is_some() {
        match try_chunked(keys) {
            Outcome::Ok(Ok(results)) => return Poll::Ready(Outcome::Ok(results)),
            Outcome::Err(err) => return Poll::Ready(Outcome::Err(err)),
            Outcome::Aborted => return Poll::Ready(Outcome::Aborted),
            Outcome::Ok(Err(_)) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters_locked();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_contiguous_fast(outcome, start_slot, keys);
        drop(guard);
        return Poll::Ready(res);
    }

    let wait_slot = match try_chunked(keys) {
        Outcome::Ok(Ok(results)) => {
            drop(guard);
            return Poll::Ready(Outcome::Ok(results));
        }
        Outcome::Err(err) => {
            drop(guard);
            return Poll::Ready(Outcome::Err(err));
        }
        Outcome::Aborted => {
            drop(guard);
            return Poll::Ready(Outcome::Aborted);
        }
        Outcome::Ok(Err(slot)) => slot,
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
) -> Poll<Outcome<(), E>>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    let drain_ready =
        |entries: &mut Vec<(K, u32)>, results: &mut HashMap<K, V>| -> Outcome<bool, E> {
            let mut i = 0;
            while i < entries.len() {
                if let Some(res) = batch.try_read_outcome(entries[i].1) {
                    match res {
                        Outcome::Ok(Some(val)) => {
                            if results.capacity() == 0 {
                                results.reserve(entries.len());
                            }
                            let (key, _) = entries.swap_remove(i);
                            results.insert(key, val);
                        }
                        Outcome::Ok(None) => {
                            entries.swap_remove(i);
                        }
                        Outcome::Err(err) => return Outcome::Err(err),
                        Outcome::Aborted => return Outcome::Aborted,
                    }
                } else {
                    i += 1;
                }
            }
            Outcome::Ok(entries.is_empty())
        };

    if batch.chunked.get().is_some() {
        match drain_ready(entries, results) {
            Outcome::Ok(true) => return Poll::Ready(Outcome::Ok(())),
            Outcome::Err(err) => return Poll::Ready(Outcome::Err(err)),
            Outcome::Aborted => return Poll::Ready(Outcome::Aborted),
            Outcome::Ok(false) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters_locked();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_indexed_fast(outcome, entries, results);
        drop(guard);
        return Poll::Ready(res);
    }

    if batch.chunked.get().is_some() {
        match drain_ready(entries, results) {
            Outcome::Ok(true) => {
                drop(guard);
                return Poll::Ready(Outcome::Ok(()));
            }
            Outcome::Err(err) => {
                drop(guard);
                return Poll::Ready(Outcome::Err(err));
            }
            Outcome::Aborted => {
                drop(guard);
                return Poll::Ready(Outcome::Aborted);
            }
            Outcome::Ok(false) => {}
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
) -> Poll<Outcome<(), E>>
where
    K: Eq + Hash,
    V: Clone,
    E: Clone,
{
    let mut i = 0;
    while i < pending.len() {
        match pending[i].1.poll_outcome(cx) {
            Poll::Ready(Outcome::Ok(Some(val))) => {
                if results.capacity() == 0 {
                    results.reserve(pending.len());
                }
                let (key, _) = pending.swap_remove(i);
                results.insert(key, val);
            }
            Poll::Ready(Outcome::Ok(None)) => {
                pending.swap_remove(i);
            }
            Poll::Ready(Outcome::Err(err)) => {
                return Poll::Ready(Outcome::Err(err));
            }
            Poll::Ready(Outcome::Aborted) => {
                return Poll::Ready(Outcome::Aborted);
            }
            Poll::Pending => {
                i += 1;
            }
        }
    }

    if pending.is_empty() {
        Poll::Ready(Outcome::Ok(()))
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
        match &mut this.state {
            LoadManyState::Ready(_) => {
                let LoadManyState::Ready(res) =
                    std::mem::replace(&mut this.state, LoadManyState::Completed)
                else {
                    unreachable!("matched Ready above");
                };
                Poll::Ready(res)
            }
            LoadManyState::SingleContiguous {
                batch,
                start_slot,
                keys,
                waiter,
            } => {
                let (outcome_poll, fast) = if let Some(outcome) = batch.fast_outcome.get() {
                    (
                        Poll::Ready(resolve_contiguous_fast(outcome, *start_slot, keys)),
                        true,
                    )
                } else {
                    (
                        poll_many_contiguous_slow(batch, *start_slot, keys, waiter, cx),
                        false,
                    )
                };
                match outcome_poll {
                    Poll::Ready(outcome) => {
                        if !fast {
                            waiter.settle(batch, WaiterEvent::Finish);
                        }
                        this.state = LoadManyState::Completed;
                        match outcome {
                            Outcome::Ok(map) => Poll::Ready(Ok(map)),
                            Outcome::Err(err) => Poll::Ready(Err(err)),
                            Outcome::Aborted => aborted(),
                        }
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyState::SingleIndexed {
                batch,
                entries,
                waiter,
                results,
            } => {
                let (outcome_poll, fast) = if let Some(outcome) = batch.fast_outcome.get() {
                    (
                        Poll::Ready(resolve_indexed_fast(outcome, entries, results)),
                        true,
                    )
                } else {
                    (
                        poll_many_indexed_slow(batch, entries, waiter, results, cx),
                        false,
                    )
                };
                match outcome_poll {
                    Poll::Ready(outcome) => {
                        if !fast {
                            waiter.settle(batch, WaiterEvent::Finish);
                        }
                        let map = if matches!(outcome, Outcome::Ok(())) {
                            std::mem::take(results)
                        } else {
                            HashMap::new()
                        };
                        this.state = LoadManyState::Completed;
                        match outcome {
                            Outcome::Ok(()) => Poll::Ready(Ok(map)),
                            Outcome::Err(err) => Poll::Ready(Err(err)),
                            Outcome::Aborted => aborted(),
                        }
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyState::Multi { pending, results } => {
                match poll_many_multi(pending, results, cx) {
                    Poll::Ready(outcome) => {
                        let map = if matches!(outcome, Outcome::Ok(())) {
                            std::mem::take(results)
                        } else {
                            HashMap::new()
                        };
                        this.state = LoadManyState::Completed;
                        match outcome {
                            Outcome::Ok(()) => Poll::Ready(Ok(map)),
                            Outcome::Err(err) => Poll::Ready(Err(err)),
                            Outcome::Aborted => aborted(),
                        }
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyState::Completed => polled_many_after_completion(),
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
    /// Already resolved during construction (all cache hits, empty input, or a cached error).
    Ready(Result<Vec<Option<V>>, E>),
    /// All entries are contiguous misses `[start_slot .. start_slot + len]` in a single [`Batch`].
    SingleContiguous {
        batch: Arc<Batch<V, E>>,
        start_slot: u32,
        len: u32,
        waiter: SlotWaiter,
    },
    /// All entries are pending slots (possibly non-contiguous or duplicated) in a single
    /// [`Batch`], with no pre-resolved cache hits. Stores compact 4-byte slot indices instead
    /// of `OrderedSlot<V>`.
    SingleSlots {
        batch: Arc<Batch<V, E>>,
        slots: Vec<u32>,
        waiter: SlotWaiter,
    },
    /// All pending entries belong to a single [`Batch`], mixed with ready cache hits.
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
    /// Terminal state after returning `Poll::Ready` or aborting.
    Completed,
}

/// Future returned by [`DataLoader::load_many_ordered`](crate::DataLoader::load_many_ordered).
///
/// Resolves to a `Vec<Option<V>>` preserving the exact order and length of the input keys,
/// or the first error encountered.
pub struct LoadManyOrderedFuture<V, E> {
    state: LoadManyOrderedState<V, E>,
}

impl<V, E> LoadManyOrderedFuture<V, E> {
    pub(crate) fn new(state: LoadManyOrderedState<V, E>) -> Self {
        Self { state }
    }
}

impl<V, E> Drop for LoadManyOrderedFuture<V, E> {
    #[inline]
    fn drop(&mut self) {
        match &mut self.state {
            LoadManyOrderedState::SingleContiguous { batch, waiter, .. }
            | LoadManyOrderedState::SingleSlots { batch, waiter, .. }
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
) -> Outcome<Vec<Option<V>>, E> {
    match outcome {
        FastOutcome::Resolved(values) => {
            let start = start_slot as usize;
            Outcome::Ok(values[start..start + len as usize].to_vec())
        }
        FastOutcome::Failed(err) => Outcome::Err(err.clone()),
        FastOutcome::Aborted => Outcome::Aborted,
    }
}

#[inline]
fn resolve_ordered_slots_fast<V: Clone, E: Clone>(
    outcome: &FastOutcome<V, E>,
    slots: &[u32],
) -> Outcome<Vec<Option<V>>, E> {
    match outcome {
        FastOutcome::Resolved(values) => Outcome::Ok(
            slots
                .iter()
                .map(|&idx| values[idx as usize].clone())
                .collect(),
        ),
        FastOutcome::Failed(err) => Outcome::Err(err.clone()),
        FastOutcome::Aborted => Outcome::Aborted,
    }
}

#[cold]
fn poll_ordered_slots_slow<V: Clone, E: Clone>(
    batch: &Arc<Batch<V, E>>,
    slots: &[u32],
    waiter: &mut SlotWaiter,
    cx: &mut Context<'_>,
) -> Poll<Outcome<Vec<Option<V>>, E>> {
    let try_chunked = || -> Outcome<Result<Vec<Option<V>>, u32>, E> {
        if let Some(chunked) = batch.chunked.get() {
            for &slot_idx in slots {
                let (chunk_idx, _) = chunked.split_index(slot_idx as usize);
                match chunked.chunks[chunk_idx].get() {
                    Some(FastOutcome::Resolved(_)) => {}
                    Some(FastOutcome::Failed(err)) => return Outcome::Err(err.clone()),
                    Some(FastOutcome::Aborted) => return Outcome::Aborted,
                    None => return Outcome::Ok(Err(slot_idx)),
                }
            }
            let mut out = Vec::with_capacity(slots.len());
            for &slot_idx in slots {
                let (chunk_idx, in_chunk) = chunked.split_index(slot_idx as usize);
                if let Some(FastOutcome::Resolved(vals)) = chunked.chunks[chunk_idx].get() {
                    out.push(vals[in_chunk].clone());
                }
            }
            return Outcome::Ok(Ok(out));
        }
        Outcome::Ok(Err(slots[0]))
    };

    if batch.chunked.get().is_some() {
        match try_chunked() {
            Outcome::Ok(Ok(out)) => return Poll::Ready(Outcome::Ok(out)),
            Outcome::Err(err) => return Poll::Ready(Outcome::Err(err)),
            Outcome::Aborted => return Poll::Ready(Outcome::Aborted),
            Outcome::Ok(Err(_)) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters_locked();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_ordered_slots_fast(outcome, slots);
        drop(guard);
        return Poll::Ready(res);
    }

    let wait_slot = match try_chunked() {
        Outcome::Ok(Ok(out)) => {
            drop(guard);
            return Poll::Ready(Outcome::Ok(out));
        }
        Outcome::Err(err) => {
            drop(guard);
            return Poll::Ready(Outcome::Err(err));
        }
        Outcome::Aborted => {
            drop(guard);
            return Poll::Ready(Outcome::Aborted);
        }
        Outcome::Ok(Err(slot)) => slot,
    };

    waiter.park(batch, &mut guard, wait_slot, cx.waker());
    Poll::Pending
}

#[inline]
fn resolve_ordered_indexed_fast<V: Clone, E: Clone>(
    outcome: &FastOutcome<V, E>,
    entries: &mut Vec<OrderedSlot<V>>,
) -> Outcome<Vec<Option<V>>, E> {
    match outcome {
        FastOutcome::Resolved(values) => {
            let out = entries
                .drain(..)
                .map(|entry| match entry {
                    OrderedSlot::Ready(v) => v,
                    OrderedSlot::Slot(idx) => values[idx as usize].clone(),
                })
                .collect();
            Outcome::Ok(out)
        }
        FastOutcome::Failed(err) => Outcome::Err(err.clone()),
        FastOutcome::Aborted => Outcome::Aborted,
    }
}

#[cold]
fn poll_ordered_contiguous_slow<V: Clone, E: Clone>(
    batch: &Arc<Batch<V, E>>,
    start_slot: u32,
    len: u32,
    waiter: &mut SlotWaiter,
    cx: &mut Context<'_>,
) -> Poll<Outcome<Vec<Option<V>>, E>> {
    let try_chunked = || -> Outcome<Result<Vec<Option<V>>, u32>, E> {
        if let Some(chunked) = batch.chunked.get() {
            let start = start_slot as usize;
            let count = len as usize;
            for offset in 0..count {
                let (chunk_idx, _) = chunked.split_index(start + offset);
                match chunked.chunks[chunk_idx].get() {
                    Some(FastOutcome::Resolved(_)) => {}
                    Some(FastOutcome::Failed(err)) => return Outcome::Err(err.clone()),
                    Some(FastOutcome::Aborted) => return Outcome::Aborted,
                    None => {
                        return Outcome::Ok(Err(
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
            return Outcome::Ok(Ok(out));
        }
        Outcome::Ok(Err(start_slot))
    };

    if batch.chunked.get().is_some() {
        match try_chunked() {
            Outcome::Ok(Ok(out)) => return Poll::Ready(Outcome::Ok(out)),
            Outcome::Err(err) => return Poll::Ready(Outcome::Err(err)),
            Outcome::Aborted => return Poll::Ready(Outcome::Aborted),
            Outcome::Ok(Err(_)) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters_locked();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_ordered_contiguous_fast(outcome, start_slot, len);
        drop(guard);
        return Poll::Ready(res);
    }

    let wait_slot = match try_chunked() {
        Outcome::Ok(Ok(out)) => {
            drop(guard);
            return Poll::Ready(Outcome::Ok(out));
        }
        Outcome::Err(err) => {
            drop(guard);
            return Poll::Ready(Outcome::Err(err));
        }
        Outcome::Aborted => {
            drop(guard);
            return Poll::Ready(Outcome::Aborted);
        }
        Outcome::Ok(Err(slot)) => slot,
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
) -> Poll<Outcome<Vec<Option<V>>, E>> {
    let try_resolve = |entries: &mut Vec<OrderedSlot<V>>| -> Outcome<Option<u32>, E> {
        let mut wait_slot = None;
        for entry in entries.iter_mut() {
            if let OrderedSlot::Slot(slot_idx) = *entry {
                if let Some(res) = batch.try_read_outcome(slot_idx) {
                    match res {
                        Outcome::Ok(v) => *entry = OrderedSlot::Ready(v),
                        Outcome::Err(err) => return Outcome::Err(err),
                        Outcome::Aborted => return Outcome::Aborted,
                    }
                } else if wait_slot.is_none() {
                    wait_slot = Some(slot_idx);
                }
            }
        }
        Outcome::Ok(wait_slot)
    };

    if batch.chunked.get().is_some() {
        match try_resolve(entries) {
            Outcome::Ok(None) => {
                let out = entries
                    .drain(..)
                    .map(|entry| match entry {
                        OrderedSlot::Ready(v) => v,
                        OrderedSlot::Slot(_) => unreachable!("no pending slots remain"),
                    })
                    .collect();
                return Poll::Ready(Outcome::Ok(out));
            }
            Outcome::Err(err) => return Poll::Ready(Outcome::Err(err)),
            Outcome::Aborted => return Poll::Ready(Outcome::Aborted),
            Outcome::Ok(Some(_)) => {}
        }
    }

    let mut guard = batch
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    batch.mark_has_waiters_locked();

    if let Some(outcome) = batch.fast_outcome.get() {
        let res = resolve_ordered_indexed_fast(outcome, entries);
        drop(guard);
        return Poll::Ready(res);
    }

    let wait_slot = if batch.chunked.get().is_some() {
        match try_resolve(entries) {
            Outcome::Ok(None) => {
                let out = entries
                    .drain(..)
                    .map(|entry| match entry {
                        OrderedSlot::Ready(v) => v,
                        OrderedSlot::Slot(_) => unreachable!("no pending slots remain"),
                    })
                    .collect();
                drop(guard);
                return Poll::Ready(Outcome::Ok(out));
            }
            Outcome::Err(err) => {
                drop(guard);
                return Poll::Ready(Outcome::Err(err));
            }
            Outcome::Aborted => {
                drop(guard);
                return Poll::Ready(Outcome::Aborted);
            }
            Outcome::Ok(Some(slot)) => slot,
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

    #[allow(clippy::too_many_lines)]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match &mut this.state {
            LoadManyOrderedState::Ready(_) => {
                let LoadManyOrderedState::Ready(res) =
                    std::mem::replace(&mut this.state, LoadManyOrderedState::Completed)
                else {
                    unreachable!("matched Ready above");
                };
                Poll::Ready(res)
            }
            LoadManyOrderedState::SingleContiguous {
                batch,
                start_slot,
                len,
                waiter,
            } => {
                let (outcome_poll, fast) = if let Some(outcome) = batch.fast_outcome.get() {
                    (
                        Poll::Ready(resolve_ordered_contiguous_fast(outcome, *start_slot, *len)),
                        true,
                    )
                } else {
                    (
                        poll_ordered_contiguous_slow(batch, *start_slot, *len, waiter, cx),
                        false,
                    )
                };
                match outcome_poll {
                    Poll::Ready(outcome) => {
                        if !fast {
                            waiter.settle(batch, WaiterEvent::Finish);
                        }
                        this.state = LoadManyOrderedState::Completed;
                        match outcome {
                            Outcome::Ok(v) => Poll::Ready(Ok(v)),
                            Outcome::Err(err) => Poll::Ready(Err(err)),
                            Outcome::Aborted => aborted(),
                        }
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyOrderedState::SingleSlots {
                batch,
                slots,
                waiter,
            } => {
                let (outcome_poll, fast) = if let Some(outcome) = batch.fast_outcome.get() {
                    (
                        Poll::Ready(resolve_ordered_slots_fast(outcome, slots)),
                        true,
                    )
                } else {
                    (poll_ordered_slots_slow(batch, slots, waiter, cx), false)
                };
                match outcome_poll {
                    Poll::Ready(outcome) => {
                        if !fast {
                            waiter.settle(batch, WaiterEvent::Finish);
                        }
                        this.state = LoadManyOrderedState::Completed;
                        match outcome {
                            Outcome::Ok(v) => Poll::Ready(Ok(v)),
                            Outcome::Err(err) => Poll::Ready(Err(err)),
                            Outcome::Aborted => aborted(),
                        }
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyOrderedState::SingleIndexed {
                batch,
                entries,
                waiter,
            } => {
                let (outcome_poll, fast) = if let Some(outcome) = batch.fast_outcome.get() {
                    (
                        Poll::Ready(resolve_ordered_indexed_fast(outcome, entries)),
                        true,
                    )
                } else {
                    (poll_ordered_indexed_slow(batch, entries, waiter, cx), false)
                };
                match outcome_poll {
                    Poll::Ready(outcome) => {
                        if !fast {
                            waiter.settle(batch, WaiterEvent::Finish);
                        }
                        this.state = LoadManyOrderedState::Completed;
                        match outcome {
                            Outcome::Ok(v) => Poll::Ready(Ok(v)),
                            Outcome::Err(err) => Poll::Ready(Err(err)),
                            Outcome::Aborted => aborted(),
                        }
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            LoadManyOrderedState::Multi { entries, remaining } => {
                for entry in entries.iter_mut() {
                    if let OrderedEntry::Pending(fut) = entry {
                        match fut.poll_outcome(cx) {
                            Poll::Ready(Outcome::Ok(val)) => {
                                *entry = OrderedEntry::Ready(val);
                                *remaining -= 1;
                            }
                            Poll::Ready(Outcome::Err(err)) => {
                                this.state = LoadManyOrderedState::Completed;
                                return Poll::Ready(Err(err));
                            }
                            Poll::Ready(Outcome::Aborted) => {
                                this.state = LoadManyOrderedState::Completed;
                                aborted();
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
            LoadManyOrderedState::Completed => polled_ordered_after_completion(),
        }
    }
}
