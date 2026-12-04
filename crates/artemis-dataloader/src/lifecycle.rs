//! The per-key cache lifecycle, written down as one explicit state machine.
//!
//! A key's cache entry is in exactly one [`KeyPhase`]. Callers can push an entry
//! out of the cache in two ways ([`Eviction`]); what the loader's bookkeeping has
//! to do in response is decided here, in [`transition`], and nowhere else.
//!
//! The same table is model-checked in `spec/KeyCache.tla` together with the
//! queue, the dispatches in flight and every interleaving of the caller's
//! actions. `cargo test -p artemis-dataloader lifecycle` checks that this
//! function and that table agree on every `(phase, eviction)` pair.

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

#[cfg(test)]
mod tests {
    use super::{Effects, Eviction, KeyPhase, transition};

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
}
