//! The explicit lifecycles of incremental delivery, as transition tables.
//!
//! Two state machines, each a pure `const fn` table that the publisher
//! drives with `expect`: an impossible transition is a bug that panics
//! instead of silently corrupting the response.
//!
//! **The response** ([`PublisherPhase`]):
//!
//! ```text
//! Initial ──InitialWithPending──▶ Outstanding ──Payload──▶ Outstanding
//!    │                                │
//!    └──InitialComplete──▶ Draining ◀─┘ LastPayload
//!                             │
//!                             └──Taken──▶ Completed
//! any non-terminal ──Cancel──▶ Cancelled      any non-terminal ──Panic──▶ Failed
//! ```
//!
//! - `Initial`: the initial result is executing; nothing was sent.
//! - `Outstanding`: the initial payload was produced and deferred fragments
//!   or streams are pending; their work executes while the consumer polls.
//! - `Draining`: no work is left; the last payload (`hasNext: false`, or
//!   the single complete result) is being handed over.
//! - `Completed`: the last payload was taken; the stream ends. Terminal.
//! - `Cancelled`: dropped or closed before completing; all pending work and
//!   async item streams were dropped. Terminal.
//! - `Failed`: a resolver or item stream panicked; the unwind dropped
//!   everything and the stream is finished. Terminal.
//!
//! **Each deferred fragment, deferred grouped field set and stream**
//! ([`RecordPhase`]):
//!
//! ```text
//! Pending ──Release──▶ Executing ──Settle──▶ Settled ──Deliver──▶ Delivered
//!    │                     │  └───────────Deliver──────────────▶ Delivered
//!    │                     └──Fail──▶ Errored
//!    └──Fail──▶ Failed ──Release──▶ Errored
//! Pending | Executing | Settled | Failed ──Cancel──▶ Cancelled
//! ```
//!
//! - `Pending`: created by an execution unit, not yet announced (its parent
//!   fragment has not completed). A grouped field set is `Pending` until
//!   one of its fragments is released.
//! - `Executing`: announced (`pending` entry sent) and its work runs: a
//!   fragment's grouped field sets, a grouped field set's fields, a
//!   stream's item batches.
//! - `Settled` (grouped field sets only): finished, its result held until
//!   the first of its fragments completes.
//! - `Delivered`: its results were delivered and (fragments, streams) its
//!   `completed` entry sent.
//! - `Errored`: failed as a whole: `completed` with `errors` (fragments,
//!   streams), or a grouped field set whose fields nulled the fragment
//!   boundary.
//! - `Failed` (fragments only): a grouped field set it shares with an
//!   announced fragment failed before it was announced. It runs nothing
//!   (its other work was cancelled) and holds the errors; when its parent
//!   completes it is announced and completed with them in the same payload
//!   (graphql-js "Announces a nested fragment before completing its shared
//!   failure"), and if its parent fails it is cancelled unannounced.
//! - `Cancelled`: dropped without delivering, because its parent failed, its
//!   data became unreachable (a null bubbled above it) or the consumer
//!   cancelled the response. Its work is dropped immediately.

/// Where an incremental response is (see the [module docs](self)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PublisherPhase {
    Initial,
    Outstanding,
    Draining,
    Completed,
    Cancelled,
    Failed,
}

/// What the publisher observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PublisherEvent {
    /// The initial result is ready and announces pending work.
    InitialWithPending,
    /// The initial result is ready and nothing is pending: it is the single,
    /// complete result.
    InitialComplete,
    /// A subsequent payload with `hasNext: true` is ready.
    Payload,
    /// The last payload (`hasNext: false`) is ready.
    LastPayload,
    /// The consumer took the last payload.
    Taken,
    /// The consumer dropped or closed the stream.
    Cancel,
    /// A resolver or item stream panicked while the stream was polled.
    Panic,
}

/// The response's transition table. `None` for pairs that cannot happen.
pub(crate) const fn publisher_transition(
    phase: PublisherPhase,
    event: PublisherEvent,
) -> Option<PublisherPhase> {
    use PublisherEvent as E;
    use PublisherPhase as P;
    Some(match (phase, event) {
        (P::Initial, E::InitialWithPending) | (P::Outstanding, E::Payload) => P::Outstanding,
        (P::Initial, E::InitialComplete) | (P::Outstanding, E::LastPayload) => P::Draining,
        (P::Draining, E::Taken) => P::Completed,
        (P::Initial | P::Outstanding | P::Draining, E::Cancel) => P::Cancelled,
        (P::Initial | P::Outstanding | P::Draining, E::Panic) => P::Failed,
        (P::Completed | P::Cancelled | P::Failed, E::Cancel) => phase,
        _ => return None,
    })
}

/// Where a deferred fragment, grouped field set or stream is (see the
/// [module docs](self)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RecordPhase {
    Pending,
    Executing,
    Settled,
    Delivered,
    Errored,
    Cancelled,
    Failed,
}

/// What happened to a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RecordEvent {
    /// Announced: its parent completed (or it belongs to the initial result).
    Release,
    /// A grouped field set finished; its result waits for delivery.
    Settle,
    /// Its results were delivered and it completed.
    Deliver,
    /// It failed as a whole.
    Fail,
    /// Its parent failed, its data became unreachable, or the response was
    /// cancelled.
    Cancel,
}

/// The record transition table. `None` for pairs that cannot happen.
pub(crate) const fn record_transition(
    phase: RecordPhase,
    event: RecordEvent,
) -> Option<RecordPhase> {
    use RecordEvent as E;
    use RecordPhase as P;
    Some(match (phase, event) {
        (P::Pending, E::Release) => P::Executing,
        (P::Executing, E::Settle) => P::Settled,
        (P::Executing | P::Settled, E::Deliver) => P::Delivered,
        (P::Executing, E::Fail) | (P::Failed, E::Release) => P::Errored,
        (P::Pending, E::Fail) => P::Failed,
        (P::Pending | P::Executing | P::Settled | P::Failed, E::Cancel) => P::Cancelled,
        (P::Delivered | P::Errored | P::Cancelled, E::Cancel) => phase,
        _ => return None,
    })
}

impl RecordPhase {
    /// `true` while the record can still run work and produce results.
    pub(crate) const fn is_live(self) -> bool {
        matches!(self, Self::Pending | Self::Executing | Self::Settled)
    }

    /// `true` while the record still owes the client output: it is live,
    /// or it failed and still has to be announced and completed.
    pub(crate) const fn owes_output(self) -> bool {
        self.is_live() || matches!(self, Self::Failed)
    }
}

/// Test support: every phase and event, for tests pinning the tables.
#[cfg(test)]
pub(crate) mod all {
    use super::{PublisherEvent, PublisherPhase, RecordEvent, RecordPhase};

    pub(crate) const PUBLISHER_PHASES: [PublisherPhase; 6] = [
        PublisherPhase::Initial,
        PublisherPhase::Outstanding,
        PublisherPhase::Draining,
        PublisherPhase::Completed,
        PublisherPhase::Cancelled,
        PublisherPhase::Failed,
    ];
    pub(crate) const PUBLISHER_EVENTS: [PublisherEvent; 7] = [
        PublisherEvent::InitialWithPending,
        PublisherEvent::InitialComplete,
        PublisherEvent::Payload,
        PublisherEvent::LastPayload,
        PublisherEvent::Taken,
        PublisherEvent::Cancel,
        PublisherEvent::Panic,
    ];
    pub(crate) const RECORD_PHASES: [RecordPhase; 7] = [
        RecordPhase::Pending,
        RecordPhase::Executing,
        RecordPhase::Settled,
        RecordPhase::Delivered,
        RecordPhase::Errored,
        RecordPhase::Cancelled,
        RecordPhase::Failed,
    ];
    pub(crate) const RECORD_EVENTS: [RecordEvent; 5] = [
        RecordEvent::Release,
        RecordEvent::Settle,
        RecordEvent::Deliver,
        RecordEvent::Fail,
        RecordEvent::Cancel,
    ];
}

#[cfg(test)]
mod tests {
    use super::all::{PUBLISHER_EVENTS, PUBLISHER_PHASES, RECORD_EVENTS, RECORD_PHASES};
    use super::{
        PublisherEvent as E, PublisherPhase as P, RecordEvent as RE, RecordPhase as R,
        publisher_transition, record_transition,
    };

    /// The publisher table, row by row (every defined pair; all others are
    /// `None`): `PT` in `spec/Publisher.tla`, which `Emitter::emit_with`
    /// applies in the same step as the payload hand-over.
    #[test]
    fn publisher_table_is_pinned() {
        let rows = [
            (P::Initial, E::InitialWithPending, P::Outstanding),
            (P::Initial, E::InitialComplete, P::Draining),
            (P::Outstanding, E::Payload, P::Outstanding),
            (P::Outstanding, E::LastPayload, P::Draining),
            (P::Draining, E::Taken, P::Completed),
            (P::Initial, E::Cancel, P::Cancelled),
            (P::Outstanding, E::Cancel, P::Cancelled),
            (P::Draining, E::Cancel, P::Cancelled),
            (P::Initial, E::Panic, P::Failed),
            (P::Outstanding, E::Panic, P::Failed),
            (P::Draining, E::Panic, P::Failed),
            (P::Completed, E::Cancel, P::Completed),
            (P::Cancelled, E::Cancel, P::Cancelled),
            (P::Failed, E::Cancel, P::Failed),
        ];
        for phase in PUBLISHER_PHASES {
            for event in PUBLISHER_EVENTS {
                let expected = rows
                    .iter()
                    .find(|(p, e, _)| *p == phase && *e == event)
                    .map(|(_, _, to)| *to);
                assert_eq!(
                    publisher_transition(phase, event),
                    expected,
                    "{phase:?} {event:?}"
                );
            }
        }
    }

    /// The record table, row by row: `RT` in `spec/Publisher.tla` (with
    /// `Fixes = TRUE`) on every pair.
    #[test]
    fn record_table_is_pinned() {
        let rows = [
            (R::Pending, RE::Release, R::Executing),
            (R::Executing, RE::Settle, R::Settled),
            (R::Executing, RE::Deliver, R::Delivered),
            (R::Settled, RE::Deliver, R::Delivered),
            (R::Executing, RE::Fail, R::Errored),
            (R::Pending, RE::Fail, R::Failed),
            (R::Failed, RE::Release, R::Errored),
            (R::Pending, RE::Cancel, R::Cancelled),
            (R::Executing, RE::Cancel, R::Cancelled),
            (R::Settled, RE::Cancel, R::Cancelled),
            (R::Failed, RE::Cancel, R::Cancelled),
            (R::Delivered, RE::Cancel, R::Delivered),
            (R::Errored, RE::Cancel, R::Errored),
            (R::Cancelled, RE::Cancel, R::Cancelled),
        ];
        for phase in RECORD_PHASES {
            for event in RECORD_EVENTS {
                let expected = rows
                    .iter()
                    .find(|(p, e, _)| *p == phase && *e == event)
                    .map(|(_, _, to)| *to);
                assert_eq!(
                    record_transition(phase, event),
                    expected,
                    "{phase:?} {event:?}"
                );
            }
        }
    }

    fn reach<T: Copy + PartialEq>(start: T, edges: impl Fn(T) -> Vec<T>) -> Vec<T> {
        let mut seen = vec![start];
        let mut i = 0;
        while i < seen.len() {
            for next in edges(seen[i]) {
                if !seen.contains(&next) {
                    seen.push(next);
                }
            }
            i += 1;
        }
        seen
    }

    /// Terminal phases absorb cancellation; every live phase can be
    /// cancelled; every terminal phase is reachable from the start.
    #[test]
    fn terminal_phases_absorb_and_are_reachable() {
        for phase in PUBLISHER_PHASES {
            assert!(
                publisher_transition(phase, E::Cancel).is_some(),
                "{phase:?}"
            );
        }
        for phase in RECORD_PHASES {
            assert!(record_transition(phase, RE::Cancel).is_some(), "{phase:?}");
            assert_eq!(
                phase.owes_output(),
                record_transition(phase, RE::Cancel) != Some(phase)
            );
            assert_eq!(phase.is_live(), phase.owes_output() && phase != R::Failed);
        }
        let publisher = reach(P::Initial, |p| {
            PUBLISHER_EVENTS
                .iter()
                .filter_map(|e| publisher_transition(p, *e))
                .collect()
        });
        assert_eq!(publisher.len(), PUBLISHER_PHASES.len());
        let record = reach(R::Pending, |p| {
            RECORD_EVENTS
                .iter()
                .filter_map(|e| record_transition(p, *e))
                .collect()
        });
        assert_eq!(record.len(), RECORD_PHASES.len());
    }
}
