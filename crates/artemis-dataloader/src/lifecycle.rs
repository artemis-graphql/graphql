//! The lifecycles of the loader, each written down as one explicit state
//! machine with one pure transition function.
//!
//! - [`transition`]: a key's cache entry ([`KeyPhase`]) and what the loader's
//!   bookkeeping owes when a caller evicts it. Model-checked in
//!   `spec/KeyCache.tla`.
//! - [`batch_transition`]: a [`Batch`](crate::slot::Batch) from the moment it
//!   is the loader's pending batch until it is settled ([`BatchPhase`]), and
//!   when its unresolved slots must be aborted so no waiter hangs.
//! - [`waiter_transition`]: one future's registration in a batch's waiter list
//!   ([`WaiterPhase`]), and when it must remove its entry.
//!
//! The last two are model-checked together in `spec/BatchWaiters.tla`, with
//! every interleaving of dispatches, publications, polls, drops and the
//! loader going away. `cargo test -p artemis-dataloader lifecycle` checks
//! that each function agrees with its table in the spec on every pair.

/// Where a key is in its lifecycle, as far as the cache can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyPhase {
    /// No cache entry. The next `load` queues the key.
    Absent,
    /// Waiting in the queue for the next `dispatch()`: a `Batch` entry that
    /// points at the pending batch. The key occupies a slot in `pending_keys`.
    Queued,
    /// A `Batch` entry whose batch has left the queue: in flight, or published.
    Dispatched,
    /// Holds a value (or a known miss) directly: primed by the caller.
    Resolved,
}

/// A caller action that pushes a key's entry out of the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Eviction {
    /// `DataLoader::clear`: the entry is removed.
    Clear,
    /// `DataLoader::prime_overwrite`: the entry is replaced by a value.
    Overwrite,
}

/// Bookkeeping the loader owes after an eviction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Effects {
    /// Advance `cache_mutation_epoch`: some batch can no longer find all of its
    /// slots by looking its keys up in the cache.
    pub(crate) bump_epoch: bool,
    /// Set `pending_may_have_dups`: the key still holds a slot in the queue but
    /// the cache no longer knows, so a later `load` can queue it a second time.
    pub(crate) mark_dups: bool,
}

const NOTHING: Effects = Effects {
    bump_epoch: false,
    mark_dups: false,
};

/// The whole transition table: the phase a key is left in and what the loader
/// must update, for every phase a key can be evicted from.
#[inline]
pub(crate) const fn transition(phase: KeyPhase, eviction: Eviction) -> (KeyPhase, Effects) {
    let next = match eviction {
        Eviction::Clear => KeyPhase::Absent,
        Eviction::Overwrite => KeyPhase::Resolved,
    };
    // The effects depend only on the phase the key is evicted from, never on
    // how: a queued key keeps its slot in `pending_keys` either way.
    let effects = match phase {
        KeyPhase::Absent | KeyPhase::Resolved => NOTHING,
        KeyPhase::Dispatched => Effects {
            bump_epoch: true,
            mark_dups: false,
        },
        KeyPhase::Queued => Effects {
            bump_epoch: true,
            mark_dups: true,
        },
    };
    (next, effects)
}

/// Where a batch is, as seen by whoever owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchPhase {
    /// `LoaderState::pending_batch`: keys can still join; nothing has run.
    Queued,
    /// Taken by `dispatch()`; its `DispatchGuard` is armed.
    InFlight,
    /// Every slot has an outcome (published or aborted), or will get one from
    /// a publish already under way. Nothing is owed any more.
    Settled,
}

/// Something that happens to the owner of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchEvent {
    /// `dispatch()` takes the pending batch.
    Dispatch,
    /// `dispatch()` returns after publishing every chunk.
    Settle,
    /// The `dispatch()` future is dropped, or the batch loader panics.
    Cancel,
    /// The last `DataLoader` handle is dropped.
    LoaderDropped,
}

/// What the owner must do to the batch after a [`BatchEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchEffect {
    Nothing,
    /// Give every unresolved slot the `Aborted` outcome and wake its waiters
    /// (`Batch::abort_unresolved`), so no waiter is left without a way out.
    Abort,
}

/// The batch owner's transition table, for every `(phase, event)` pair.
///
/// A queued batch whose loader is dropped can never be dispatched, so it is
/// aborted exactly like a cancelled dispatch.
#[inline]
pub(crate) const fn batch_transition(
    phase: BatchPhase,
    event: BatchEvent,
) -> (BatchPhase, BatchEffect) {
    use BatchEffect::{Abort, Nothing};
    use BatchEvent::{Cancel, Dispatch, LoaderDropped, Settle};
    use BatchPhase::{InFlight, Queued, Settled};
    match (phase, event) {
        (Queued, LoaderDropped) | (InFlight, Cancel) => (Settled, Abort),
        (InFlight, Settle) | (Settled, _) => (Settled, Nothing),
        // A queued batch is neither settled nor cancelled by a dispatch that
        // never took it.
        (Queued, Settle | Cancel) => (Queued, Nothing),
        // An in-flight batch is no longer the loader's, and `dispatch()`
        // borrows the loader, so it cannot be dropped under it.
        (Queued, Dispatch) | (InFlight, Dispatch | LoaderDropped) => (InFlight, Nothing),
    }
}

/// Where one future (`LoadFuture`, or a single-batch `LoadManyFuture` /
/// `LoadManyOrderedFuture`) is in a batch's waiter list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaiterPhase {
    /// The future owns no entry.
    Unregistered,
    /// It registered its waker on a slot that has no outcome yet: only the
    /// future itself can remove that entry before the slot resolves.
    Registered,
    /// It registered on a slot that already has an outcome: the publisher
    /// takes (or already took) the entry and wakes it.
    RegisteredOnPublished,
}

/// Something that happens to a waiting future.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaiterEvent {
    /// A poll returns `Pending` and must be woken when its slot resolves.
    Park,
    /// A poll returns `Ready` (a value, an error, or an abort panic).
    Finish,
    /// The future is dropped.
    Drop,
}

/// What the future must do to the batch's waiter list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaiterEffect {
    Nothing,
    /// Add an entry, or point the existing one at the new slot and waker.
    Register,
    /// Remove the future's entry (`Batch::unregister`).
    Unregister,
}

/// The waiter transition table, for every `(phase, event)` pair.
///
/// A future that finishes while its entry sits on an unpublished slot (a
/// multi-key future that saw an error on another chunk first) removes the
/// entry, so the batch does not keep its waker alive, or wake it, after it
/// has finished.
#[inline]
pub(crate) const fn waiter_transition(
    phase: WaiterPhase,
    event: WaiterEvent,
) -> (WaiterPhase, WaiterEffect) {
    use WaiterEffect::{Nothing, Register, Unregister};
    use WaiterEvent::{Drop, Finish, Park};
    use WaiterPhase::{Registered, RegisteredOnPublished, Unregistered};
    match (phase, event) {
        (_, Park) => (Registered, Register),
        (Unregistered, Finish | Drop) | (RegisteredOnPublished, Finish) => (Unregistered, Nothing),
        (Registered, Finish | Drop) | (RegisteredOnPublished, Drop) => (Unregistered, Unregister),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BatchEffect, BatchEvent, BatchPhase, Effects, Eviction, KeyPhase, WaiterEffect,
        WaiterEvent, WaiterPhase, batch_transition, transition, waiter_transition,
    };

    /// Mirrors `NextPhase` and `EvictionEffects` in `spec/KeyCache.tla`, one row
    /// per `(phase, eviction)` pair: `(phase, eviction, next, bump_epoch, mark_dups)`.
    /// Change the spec and this table together, then rerun the model check.
    const SPEC_TABLE: [(KeyPhase, Eviction, KeyPhase, bool, bool); 8] = [
        (
            KeyPhase::Absent,
            Eviction::Clear,
            KeyPhase::Absent,
            false,
            false,
        ),
        (
            KeyPhase::Absent,
            Eviction::Overwrite,
            KeyPhase::Resolved,
            false,
            false,
        ),
        (
            KeyPhase::Queued,
            Eviction::Clear,
            KeyPhase::Absent,
            true,
            true,
        ),
        (
            KeyPhase::Queued,
            Eviction::Overwrite,
            KeyPhase::Resolved,
            true,
            true,
        ),
        (
            KeyPhase::Dispatched,
            Eviction::Clear,
            KeyPhase::Absent,
            true,
            false,
        ),
        (
            KeyPhase::Dispatched,
            Eviction::Overwrite,
            KeyPhase::Resolved,
            true,
            false,
        ),
        (
            KeyPhase::Resolved,
            Eviction::Clear,
            KeyPhase::Absent,
            false,
            false,
        ),
        (
            KeyPhase::Resolved,
            Eviction::Overwrite,
            KeyPhase::Resolved,
            false,
            false,
        ),
    ];

    #[test]
    fn transition_agrees_with_the_model_on_every_pair() {
        for (phase, eviction, next, bump_epoch, mark_dups) in SPEC_TABLE {
            assert_eq!(
                transition(phase, eviction),
                (
                    next,
                    Effects {
                        bump_epoch,
                        mark_dups
                    }
                ),
                "({phase:?}, {eviction:?})"
            );
        }
    }

    /// Mirrors `BatchNext` / `BatchFx` in `spec/BatchWaiters.tla`, one row per
    /// `(phase, event)` pair: `(phase, event, next, effect)`.
    const BATCH_TABLE: [(BatchPhase, BatchEvent, BatchPhase, BatchEffect); 12] = {
        use BatchEffect::{Abort, Nothing};
        use BatchEvent::{Cancel, Dispatch, LoaderDropped, Settle};
        use BatchPhase::{InFlight, Queued, Settled};
        [
            (Queued, Dispatch, InFlight, Nothing),
            (Queued, Settle, Queued, Nothing),
            (Queued, Cancel, Queued, Nothing),
            (Queued, LoaderDropped, Settled, Abort),
            (InFlight, Dispatch, InFlight, Nothing),
            (InFlight, Settle, Settled, Nothing),
            (InFlight, Cancel, Settled, Abort),
            (InFlight, LoaderDropped, InFlight, Nothing),
            (Settled, Dispatch, Settled, Nothing),
            (Settled, Settle, Settled, Nothing),
            (Settled, Cancel, Settled, Nothing),
            (Settled, LoaderDropped, Settled, Nothing),
        ]
    };

    #[test]
    fn batch_transition_agrees_with_the_model_on_every_pair() {
        for (phase, event, next, effect) in BATCH_TABLE {
            assert_eq!(
                batch_transition(phase, event),
                (next, effect),
                "({phase:?}, {event:?})"
            );
        }
    }

    /// Mirrors `WaiterNext` / `WaiterFx` in `spec/BatchWaiters.tla`.
    const WAITER_TABLE: [(WaiterPhase, WaiterEvent, WaiterPhase, WaiterEffect); 9] = {
        use WaiterEffect::{Nothing, Register, Unregister};
        use WaiterEvent::{Drop, Finish, Park};
        use WaiterPhase::{Registered, RegisteredOnPublished, Unregistered};
        [
            (Unregistered, Park, Registered, Register),
            (Unregistered, Finish, Unregistered, Nothing),
            (Unregistered, Drop, Unregistered, Nothing),
            (Registered, Park, Registered, Register),
            (Registered, Finish, Unregistered, Unregister),
            (Registered, Drop, Unregistered, Unregister),
            (RegisteredOnPublished, Park, Registered, Register),
            (RegisteredOnPublished, Finish, Unregistered, Nothing),
            (RegisteredOnPublished, Drop, Unregistered, Unregister),
        ]
    };

    #[test]
    fn waiter_transition_agrees_with_the_model_on_every_pair() {
        for (phase, event, next, effect) in WAITER_TABLE {
            assert_eq!(
                waiter_transition(phase, event),
                (next, effect),
                "({phase:?}, {event:?})"
            );
        }
    }
}
