//! The per-request `ftv1` trace lifecycle as one explicit state machine.
//!
//! Every instrumentation hook that touches a [`super::TraceState`] sends one
//! [`TraceEvent`] through [`transition`] and does what the returned
//! [`TraceAction`] says. The table is model-checked in
//! `spec/TraceLifecycle.tla` (`Step`) and pinned to it by
//! `transition_agrees_with_the_model`.

/// Where one traced request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum TracePhase {
    /// Recording field timings for a single response.
    Recording = 0,
    /// A subscription stream started: inline traces belong to single
    /// responses, so nothing more is recorded or emitted.
    Streaming = 1,
    /// `on_request_end` or `on_request_cancelled` ran. Final.
    Finished = 2,
}

impl TracePhase {
    #[inline]
    pub(crate) const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Recording,
            1 => Self::Streaming,
            _ => Self::Finished,
        }
    }
}

/// What happened to the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TraceEvent {
    /// `on_field_start` for a field that is not a subscription root field.
    FieldStart,
    /// `on_field_end`.
    FieldEnd,
    /// `on_field_start` for a root field of the schema's subscription type:
    /// a subscription event is executing. This is how the trace learns that
    /// a stream started even when an outer instrumentation answered
    /// `wrap_subscribe` without calling ours.
    SubscriptionField,
    /// Our `wrap_subscribe` saw the stream start (`Ok`).
    Subscribed,
    /// `on_request_end(Some(response))`: a single response (or a request
    /// error, or a subscription's source error).
    Respond,
    /// `on_request_end(None)`: a streaming response finished.
    EndStream,
    /// `on_request_cancelled`.
    Cancel,
}

/// What the hook must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TraceAction {
    /// Record the field event in the trace tree.
    Record,
    /// Nothing.
    Ignore,
    /// Encode the trace and attach `extensions.ftv1` to the response.
    Emit,
    /// The request is over without a trace; the tree is dropped with the
    /// request state.
    Discard,
}

/// The lifecycle table (`Step` in `spec/TraceLifecycle.tla`).
#[inline]
pub(crate) const fn transition(phase: TracePhase, event: TraceEvent) -> (TracePhase, TraceAction) {
    use TraceAction::{Discard, Emit, Ignore, Record};
    use TraceEvent::{
        Cancel, EndStream, FieldEnd, FieldStart, Respond, Subscribed, SubscriptionField,
    };
    use TracePhase::{Finished, Recording, Streaming};
    match (phase, event) {
        (Recording, FieldStart | FieldEnd) => (Recording, Record),
        (Recording, SubscriptionField | Subscribed)
        | (Streaming, FieldStart | FieldEnd | SubscriptionField | Subscribed) => {
            (Streaming, Ignore)
        }
        (Recording, Respond) => (Finished, Emit),
        (Recording | Streaming, EndStream | Cancel) | (Streaming, Respond) => (Finished, Discard),
        (Finished, _) => (Finished, Ignore),
    }
}

#[cfg(test)]
mod tests {
    use super::TraceAction::{Discard, Emit, Ignore, Record};
    use super::TraceEvent::{
        Cancel, EndStream, FieldEnd, FieldStart, Respond, Subscribed, SubscriptionField,
    };
    use super::TracePhase::{Finished, Recording, Streaming};
    use super::{TraceAction, TraceEvent, TracePhase, transition};

    /// `Step` in `spec/TraceLifecycle.tla`, one row per (phase, event).
    const SPEC_TABLE: [(TracePhase, TraceEvent, TracePhase, TraceAction); 21] = [
        (Recording, FieldStart, Recording, Record),
        (Recording, FieldEnd, Recording, Record),
        (Recording, SubscriptionField, Streaming, Ignore),
        (Recording, Subscribed, Streaming, Ignore),
        (Recording, Respond, Finished, Emit),
        (Recording, EndStream, Finished, Discard),
        (Recording, Cancel, Finished, Discard),
        (Streaming, FieldStart, Streaming, Ignore),
        (Streaming, FieldEnd, Streaming, Ignore),
        (Streaming, SubscriptionField, Streaming, Ignore),
        (Streaming, Subscribed, Streaming, Ignore),
        (Streaming, Respond, Finished, Discard),
        (Streaming, EndStream, Finished, Discard),
        (Streaming, Cancel, Finished, Discard),
        (Finished, FieldStart, Finished, Ignore),
        (Finished, FieldEnd, Finished, Ignore),
        (Finished, SubscriptionField, Finished, Ignore),
        (Finished, Subscribed, Finished, Ignore),
        (Finished, Respond, Finished, Ignore),
        (Finished, EndStream, Finished, Ignore),
        (Finished, Cancel, Finished, Ignore),
    ];

    #[test]
    fn transition_agrees_with_the_model() {
        let mut seen = std::collections::HashSet::new();
        for (phase, event, next, action) in SPEC_TABLE {
            assert_eq!(
                transition(phase, event),
                (next, action),
                "{phase:?} x {event:?}"
            );
            assert!(seen.insert((phase as u8, format!("{event:?}"))));
        }
        assert_eq!(seen.len(), 3 * 7);
    }

    #[test]
    fn phase_round_trips_through_u8() {
        for phase in [Recording, Streaming, Finished] {
            assert_eq!(TracePhase::from_u8(phase as u8), phase);
        }
    }
}
