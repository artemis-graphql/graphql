--------------------------- MODULE TraceLifecycleAsIs ---------------------------
\* As-is model of one request's `ftv1` trace lifecycle, before it was made
\* explicit (kept as evidence; the explicit model is ../TraceLifecycle.tla).
\*
\* src/tracing/mod.rs at 870fa62 keeps the lifecycle in three places:
\*   - whether `on_request_start` stored a `TraceState` (`active`)
\*   - `TraceState::disabled: AtomicBool`, set by `wrap_subscribe` once
\*     `next.run` returns `Ok` (the only writer)
\*   - whether `on_request_end` got `Some(response)`
\* and the handlers branch on them:
\*   on_field_start / on_field_end   record unless `disabled`
\*   on_request_end(Some)            emit unless `disabled`
\*   on_request_end(None)            nothing
\*   on_request_cancelled            not implemented (default no-op)
\*
\* The environment is artemis-core. One request is a query (single
\* response), an incremental-delivery request, or a subscription. A
\* subscription's setup may be answered by an instrumentation registered
\* outside ftv1 (`Outer`): `wrap_subscribe` may short-circuit without calling
\* `next`, so ftv1's own `wrap_subscribe` never runs. With `Hostile`, core may
\* also break its documented contract (a second end, a field hook after the
\* end); findings that need it are latent.
EXTENDS Naturals

CONSTANTS Hostile, MaxEvents

Kinds == {"query", "incremental", "subscription"}
\* What the response that reached `on_request_end(Some(..))` was.
Responses == {"requestError", "single", "streamEvent"}

VARIABLES
    kind,          \* operation shape (env)
    outer,         \* an outer instrumentation answers wrap_subscribe (env)
    active,        \* should_trace matched: TraceState stored
    stage,         \* core's progress: start, exec, stream, closed
    events,        \* subscription events executed (bounded)
    late,          \* contract-breaking calls made after close (Hostile)
    disabled,      \* TraceState::disabled
    emits,         \* number of ftv1 extensions written
    emittedOn,     \* set of response kinds that received an ftv1 extension
    recordedEvent, \* a field of a subscription event was recorded
    recordedLate   \* a field was recorded after on_request_end

vars == <<kind, outer, active, stage, events, late, disabled, emits, emittedOn,
          recordedEvent, recordedLate>>

TypeOK ==
    /\ kind \in Kinds /\ outer \in BOOLEAN /\ active \in BOOLEAN
    /\ stage \in {"start", "exec", "stream", "closed"}
    /\ events \in 0..MaxEvents /\ late \in 0..1
    /\ disabled \in BOOLEAN /\ emits \in 0..3
    /\ emittedOn \subseteq Responses
    /\ recordedEvent \in BOOLEAN /\ recordedLate \in BOOLEAN

Init ==
    /\ kind \in Kinds /\ outer \in BOOLEAN /\ active \in BOOLEAN
    /\ stage = "start" /\ events = 0 /\ late = 0
    /\ disabled = FALSE /\ emits = 0 /\ emittedOn = {}
    /\ recordedEvent = FALSE /\ recordedLate = FALSE

\* ---- ftv1 handlers, as written ------------------------------------------

\* mod.rs on_field_start / on_field_end: `state?; if disabled return; record`.
\* `src` says what kind of execution the hook came from.
FieldHook(src) ==
    IF active /\ ~disabled
    THEN /\ recordedEvent' = (recordedEvent \/ src = "event")
         /\ recordedLate' = (recordedLate \/ stage = "closed")
    ELSE UNCHANGED <<recordedEvent, recordedLate>>

\* mod.rs on_request_end: `(Some(state), Some(resp)) else return;
\* if disabled return; encode; insert`.
RespondHook(r) ==
    IF active /\ ~disabled
    THEN /\ emits' = emits + 1 /\ emittedOn' = emittedOn \cup {r}
    ELSE UNCHANGED <<emits, emittedOn>>

NoRespond == UNCHANGED <<emits, emittedOn>>
NoField == UNCHANGED <<recordedEvent, recordedLate>>

\* ---- artemis-core --------------------------------------------------------

\* Parse / validation / persisted-operation rejection: a request error.
PrepareFails ==
    /\ stage = "start" /\ stage' = "closed"
    /\ RespondHook("requestError")
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField

BeginExecute ==
    /\ stage = "start" /\ kind \in {"query", "incremental"} /\ stage' = "exec"
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField /\ NoRespond

OperationField ==
    /\ stage = "exec"
    /\ FieldHook("operation")
    /\ UNCHANGED <<kind, outer, active, stage, events, late, disabled>> /\ NoRespond

FinishQuery ==
    /\ stage = "exec" /\ kind = "query" /\ stage' = "closed"
    /\ RespondHook("single")
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField

\* incremental/mod.rs: owned_hooks.finish(None) after the last payload.
FinishIncremental ==
    /\ stage = "exec" /\ kind = "incremental" /\ stage' = "closed"
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField /\ NoRespond

\* subscription.rs subscribe_instrumented: wrap_subscribe chain returns Ok.
\* ftv1's wrap_subscribe runs (and sets `disabled`) only when no outer
\* instrumentation short-circuited.
Subscribed ==
    /\ stage = "start" /\ kind = "subscription" /\ stage' = "stream"
    /\ disabled' = (disabled \/ (active /\ ~outer))
    /\ UNCHANGED <<kind, outer, active, events, late>> /\ NoField /\ NoRespond

\* wrap_subscribe chain returns Err(response): a request error.
SubscribeFails ==
    /\ stage = "start" /\ kind = "subscription" /\ stage' = "closed"
    /\ RespondHook("requestError")
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField

\* One source event executed: field hooks run for its fields.
EventField ==
    /\ stage = "stream" /\ events < MaxEvents /\ events' = events + 1
    /\ FieldHook("event")
    /\ UNCHANGED <<kind, outer, active, stage, late, disabled>> /\ NoRespond

\* subscription.rs:988-994: a source error is answered with one error
\* response and finish_request(Some(&mut response)).
SourceError ==
    /\ stage = "stream" /\ stage' = "closed"
    /\ RespondHook("streamEvent")
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField

SourceDone ==
    /\ stage = "stream" /\ stage' = "closed"
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField /\ NoRespond

\* Dropped future / stream, or a panicking resolver: on_request_cancelled.
Cancel ==
    /\ stage /= "closed" /\ stage' = "closed"
    /\ UNCHANGED <<kind, outer, active, events, late, disabled>> /\ NoField /\ NoRespond

\* Contract breaches (only with Hostile): a second on_request_end, or a
\* field hook after the request closed.
LateRespond ==
    /\ Hostile /\ stage = "closed" /\ late = 0 /\ late' = 1
    /\ RespondHook("single")
    /\ UNCHANGED <<kind, outer, active, stage, events, disabled>> /\ NoField
LateField ==
    /\ Hostile /\ stage = "closed" /\ late = 0 /\ late' = 1
    /\ FieldHook("operation")
    /\ UNCHANGED <<kind, outer, active, stage, events, disabled>> /\ NoRespond

Closed == stage = "closed"
Terminated == Closed /\ UNCHANGED vars

Next == PrepareFails \/ BeginExecute \/ OperationField \/ FinishQuery
        \/ FinishIncremental \/ Subscribed \/ SubscribeFails \/ EventField
        \/ SourceError \/ SourceDone \/ Cancel \/ LateRespond \/ LateField
        \/ Terminated

Spec == Init /\ [][Next]_vars
        /\ WF_vars(FinishQuery) /\ WF_vars(FinishIncremental)
        /\ WF_vars(SourceDone) /\ WF_vars(PrepareFails)

\* ---- properties ----------------------------------------------------------

\* Inline traces belong to single responses: request errors and a query's
\* one response. Never to a subscription event.
EmitOnlyOnSingleResponses == emittedOn \subseteq {"requestError", "single"}
EmitAtMostOnce == emits <= 1
NoEventRecording == ~recordedEvent
NoRecordingAfterEnd == ~recordedLate
Finishes == <>Closed

ProbeEmittedSingle == ~("single" \in emittedOn)
ProbeEmittedRequestError == ~("requestError" \in emittedOn)
ProbeIncrementalClosed == ~(Closed /\ kind = "incremental" /\ active)
ProbeStreamClosed == ~(Closed /\ kind = "subscription" /\ events = MaxEvents)
ProbeOuterStream == ~(stage = "stream" /\ outer /\ active)
ProbeSkipped == ~(Closed /\ ~active /\ kind = "query")
=============================================================================
