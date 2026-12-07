//! Explicit state machines of a request's trace (see `spec/README.md`).
//!
//! - [`request_mode`] decides, once per request, whether the request is
//!   traced, carries the caller's context through untouched, or skips the
//!   instrumentation (`spec/RequestTrace.tla`).
//! - [`span_transition`] is the lifecycle of every span this crate starts
//!   below the request span; [`SpanGuard`] is its only writer, armed in the
//!   same step that starts the span (`spec/SpanLifecycle.tla`).

use opentelemetry::trace::{Span, Status, TraceContextExt};
use opentelemetry::{Context, KeyValue};

use crate::semconv;

/// What one request's instrumentation does, decided in `on_request_start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestMode {
    /// The request span is valid or recording: emit the span tree.
    Traced,
    /// No span of ours can carry the trace (a shut-down tracer, suppressed
    /// telemetry, a tracer returning invalid spans), but the caller sent a
    /// valid trace context or suppression: start no spans, and make the
    /// caller's context current while resolvers run.
    PassThrough,
    /// Nothing to record and nothing to carry: opt out of every remaining
    /// hook (`RequestAction::Skip`), keeping core's uninstrumented path.
    Skip,
}

/// What `on_request_start` knows when it decides: four independent inputs
/// of one decision table (the state is [`RequestMode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct RequestFacts {
    /// The request span has a valid `SpanContext`.
    pub(crate) span_valid: bool,
    /// The request span is recording.
    pub(crate) span_recording: bool,
    /// The parent context carries a valid span (the caller's trace).
    pub(crate) parent_valid: bool,
    /// The parent context suppresses telemetry.
    pub(crate) parent_suppressed: bool,
}

/// The decision table of `spec/RequestTrace.tla` (`Decide`), pinned on all
/// 16 inputs by `tests::request_mode_agrees_with_spec_on_every_input`.
pub(crate) const fn request_mode(facts: RequestFacts) -> RequestMode {
    if facts.span_valid || facts.span_recording {
        RequestMode::Traced
    } else if facts.parent_valid || facts.parent_suppressed {
        RequestMode::PassThrough
    } else {
        RequestMode::Skip
    }
}

/// Phase of a span below the request span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpanPhase {
    /// Started; its guard will end it.
    Open,
    /// `end()` has been called.
    Ended,
}

/// What happened to the work a span covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpanEvent {
    /// The work finished without errors.
    Completed,
    /// The work finished with errors, already recorded on the span.
    Failed,
    /// The guard was dropped first: the future was dropped (before or after
    /// its first poll) or a panic unwound through it.
    Abandoned,
}

/// Side effect of a [`span_transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpanAction {
    /// `end()`.
    End,
    /// Set `graphql.cancelled = true`, then `end()`.
    EndCancelled,
    /// Nothing: the span already ended.
    Ignore,
}

/// Transition function of a span's lifecycle: the exact table of
/// `spec/SpanLifecycle.tla`, pinned on all 6 pairs by
/// `tests::span_transition_agrees_with_spec_on_every_pair`.
pub(crate) const fn span_transition(phase: SpanPhase, event: SpanEvent) -> (SpanPhase, SpanAction) {
    match (phase, event) {
        (SpanPhase::Open, SpanEvent::Completed | SpanEvent::Failed) => {
            (SpanPhase::Ended, SpanAction::End)
        }
        (SpanPhase::Open, SpanEvent::Abandoned) => (SpanPhase::Ended, SpanAction::EndCancelled),
        (SpanPhase::Ended, _) => (SpanPhase::Ended, SpanAction::Ignore),
    }
}

/// Where a guarded span lives: anything that can annotate and end it.
pub(crate) trait SpanSlot {
    fn set_attribute(&mut self, attribute: KeyValue);
    fn set_status(&mut self, status: Status);
    fn add_event(&mut self, name: &'static str, attributes: Vec<KeyValue>);
    fn end(&mut self);
}

/// A span inside the [`Context`] that is attached while its work runs
/// (execute, subscribe, custom-resolver fields, the request span).
impl SpanSlot for Context {
    fn set_attribute(&mut self, attribute: KeyValue) {
        self.span().set_attribute(attribute);
    }

    fn set_status(&mut self, status: Status) {
        self.span().set_status(status);
    }

    fn add_event(&mut self, name: &'static str, attributes: Vec<KeyValue>) {
        self.span().add_event(name, attributes);
    }

    fn end(&mut self) {
        self.span().end();
    }
}

/// A span owned directly, with no context attach (parse / validate, and
/// default-field spans that resolve at once), or moved into a context when
/// a default field's resolution turns out to be pending.
pub(crate) enum SpanHandle<S> {
    Detached(S),
    Attached(Context),
}

impl<S: Span + Send + Sync + 'static> SpanSlot for SpanHandle<S> {
    fn set_attribute(&mut self, attribute: KeyValue) {
        match self {
            Self::Detached(span) => span.set_attribute(attribute),
            Self::Attached(cx) => cx.set_attribute(attribute),
        }
    }

    fn set_status(&mut self, status: Status) {
        match self {
            Self::Detached(span) => span.set_status(status),
            Self::Attached(cx) => cx.set_status(status),
        }
    }

    fn add_event(&mut self, name: &'static str, attributes: Vec<KeyValue>) {
        match self {
            Self::Detached(span) => span.add_event(name, attributes),
            Self::Attached(cx) => SpanSlot::add_event(cx, name, attributes),
        }
    }

    fn end(&mut self) {
        match self {
            Self::Detached(span) => span.end(),
            Self::Attached(cx) => SpanSlot::end(cx),
        }
    }
}

impl<S: Span + Send + Sync + 'static> SpanHandle<S> {
    /// Move a detached span into `parent.with_span(span)` and return that
    /// context.
    pub(crate) fn attach_to(&mut self, parent: &Context) -> Context {
        if let Self::Attached(cx) = self {
            return cx.clone();
        }
        let Self::Detached(span) = std::mem::replace(self, Self::Attached(Context::new())) else {
            unreachable!("checked above")
        };
        let cx = parent.with_span(span);
        *self = Self::Attached(cx.clone());
        cx
    }
}

/// The only writer of a span's [`SpanPhase`]. Created in the step that
/// starts the span, before any code that can unwind or be dropped runs, so
/// every started span ends exactly once: [`SpanGuard::complete`] or
/// [`SpanGuard::fail`], or `Drop` (abandoned: `graphql.cancelled`).
pub(crate) struct SpanGuard<H: SpanSlot> {
    slot: H,
    phase: SpanPhase,
}

impl<H: SpanSlot> SpanGuard<H> {
    pub(crate) const fn open(slot: H) -> Self {
        Self {
            slot,
            phase: SpanPhase::Open,
        }
    }

    pub(crate) const fn slot_mut(&mut self) -> &mut H {
        &mut self.slot
    }

    /// The work finished without errors.
    pub(crate) fn complete(mut self) {
        self.apply(SpanEvent::Completed);
    }

    /// The work finished with errors (record them on [`Self::slot_mut`]
    /// first).
    pub(crate) fn fail(mut self) {
        self.apply(SpanEvent::Failed);
    }

    fn apply(&mut self, event: SpanEvent) {
        let (phase, action) = span_transition(self.phase, event);
        self.phase = phase;
        match action {
            SpanAction::End => self.slot.end(),
            SpanAction::EndCancelled => {
                self.slot
                    .set_attribute(KeyValue::new(semconv::GRAPHQL_CANCELLED, true));
                self.slot.end();
            }
            SpanAction::Ignore => {}
        }
    }
}

impl<H: SpanSlot> Drop for SpanGuard<H> {
    fn drop(&mut self) {
        self.apply(SpanEvent::Abandoned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_transition_agrees_with_spec_on_every_pair() {
        use SpanAction as A;
        use SpanEvent as E;
        use SpanPhase as P;
        for phase in [P::Open, P::Ended] {
            for event in [E::Completed, E::Failed, E::Abandoned] {
                // `Transition(p, e)` of spec/SpanLifecycle.tla.
                let expected = match (phase, event) {
                    (P::Open, E::Completed | E::Failed) => (P::Ended, A::End),
                    (P::Open, E::Abandoned) => (P::Ended, A::EndCancelled),
                    (P::Ended, _) => (P::Ended, A::Ignore),
                };
                assert_eq!(
                    span_transition(phase, event),
                    expected,
                    "mismatch for ({phase:?}, {event:?})"
                );
            }
        }
    }

    #[test]
    fn request_mode_agrees_with_spec_on_every_input() {
        for bits in 0..16_u8 {
            let facts = RequestFacts {
                span_valid: bits & 1 != 0,
                span_recording: bits & 2 != 0,
                parent_valid: bits & 4 != 0,
                parent_suppressed: bits & 8 != 0,
            };
            // `Decide(t, p)` of spec/RequestTrace.tla, over its inputs.
            let expected = if facts.span_valid || facts.span_recording {
                RequestMode::Traced
            } else if facts.parent_valid || facts.parent_suppressed {
                RequestMode::PassThrough
            } else {
                RequestMode::Skip
            };
            assert_eq!(request_mode(facts), expected, "mismatch for {facts:?}");
        }
    }
}
