---------------------------- MODULE TraceLifecycle ----------------------------
\* One request's `ftv1` trace lifecycle after making it explicit (the as-is
\* model that found the bugs is asis/TraceLifecycleAsIs.tla).
\*
\* src/tracing/mod.rs: `TraceState` holds one `TracePhase` (an `AtomicU8`
\* written only under the tree lock, by `TraceState::step`), and every hook
\* sends a `TraceEvent` through one table,
\* `lifecycle::transition(TracePhase, TraceEvent) -> (TracePhase, TraceAction)`
\* (= Step below). The hook then does what the action says: record into the
\* tree, emit `extensions.ftv1`, or nothing. A field hook whose field is a
\* root field of the schema's subscription type is a `SubscriptionField`
\* event: it is how ftv1 learns that a subscription stream started even
\* when its own `wrap_subscribe` never ran.
\*
\* Pinned to the code by tracing::lifecycle::tests::transition_agrees_with_the_model
\* (all 3 x 7 pairs).
\*
\* The environment (artemis-core) is the same as in the as-is model,
\* including `Outer` (an outer instrumentation short-circuits
\* wrap_subscribe) and, with `Hostile`, core breaking its exactly-one-end
\* contract.
EXTENDS Naturals

CONSTANTS Hostile, MaxEvents

Kinds == {"query", "incremental", "subscription"}
Responses == {"requestError", "single", "streamEvent"}
Phases == {"Recording", "Streaming", "Finished"}
Events == {"FieldStart", "FieldEnd", "SubscriptionField", "Subscribed",
           "Respond", "EndStream", "Cancel"}
Actions == {"Record", "Ignore", "Emit", "Discard"}

\* The transition table (lifecycle::transition).
Step(p, e) ==
    CASE p = "Finished" -> <<"Finished", "Ignore">>
      [] p = "Recording" /\ e \in {"FieldStart", "FieldEnd"} -> <<"Recording", "Record">>
      [] p = "Recording" /\ e \in {"SubscriptionField", "Subscribed"} -> <<"Streaming", "Ignore">>
      [] p = "Recording" /\ e = "Respond" -> <<"Finished", "Emit">>
      [] p = "Streaming" /\ e \in {"Respond", "EndStream", "Cancel"} -> <<"Finished", "Discard">>
      [] p = "Recording" /\ e \in {"EndStream", "Cancel"} -> <<"Finished", "Discard">>
      [] p = "Streaming" -> <<"Streaming", "Ignore">>

VARIABLES kind, outer, active, stage, events, late, phase, emits, emittedOn,
          recordedEvent, recordedLate

vars == <<kind, outer, active, stage, events, late, phase, emits, emittedOn,
          recordedEvent, recordedLate>>

TypeOK ==
    /\ kind \in Kinds /\ outer \in BOOLEAN /\ active \in BOOLEAN
    /\ stage \in {"start", "exec", "stream", "event", "closed"}
    /\ events \in 0..MaxEvents /\ late \in 0..1
    /\ phase \in Phases
    /\ emits \in 0..3 /\ emittedOn \subseteq Responses
    /\ recordedEvent \in BOOLEAN /\ recordedLate \in BOOLEAN

Init ==
    /\ kind \in Kinds /\ outer \in BOOLEAN /\ active \in BOOLEAN
    /\ stage = "start" /\ events = 0 /\ late = 0
    /\ phase = "Recording"
    /\ emits = 0 /\ emittedOn = {}
    /\ recordedEvent = FALSE /\ recordedLate = FALSE

\* ---- ftv1: every hook goes through Step ---------------------------------
\* `src` says where a field hook came from; `r` what response an end carries.
Hook(e, src, r) ==
    IF ~active
    THEN UNCHANGED <<phase, emits, emittedOn, recordedEvent, recordedLate>>
    ELSE LET s == Step(phase, e) IN
         /\ phase' = s[1]
         /\ IF s[2] = "Record"
            THEN /\ recordedEvent' = (recordedEvent \/ src = "event")
                 /\ recordedLate' = (recordedLate \/ stage = "closed")
            ELSE UNCHANGED <<recordedEvent, recordedLate>>
         /\ IF s[2] = "Emit"
            THEN emits' = emits + 1 /\ emittedOn' = emittedOn \cup {r}
            ELSE UNCHANGED <<emits, emittedOn>>

Env == <<kind, outer, active, events, late>>

\* ---- artemis-core (as in the as-is model) -------------------------------
PrepareFails ==
    /\ stage = "start" /\ stage' = "closed"
    /\ Hook("Respond", "none", "requestError") /\ UNCHANGED Env
BeginExecute ==
    /\ stage = "start" /\ kind \in {"query", "incremental"} /\ stage' = "exec"
    /\ UNCHANGED <<Env, phase, emits, emittedOn, recordedEvent, recordedLate>>
OperationField ==
    /\ stage = "exec" /\ \E e \in {"FieldStart", "FieldEnd"} : Hook(e, "operation", "none")
    /\ UNCHANGED <<Env, stage>>
FinishQuery ==
    /\ stage = "exec" /\ kind = "query" /\ stage' = "closed"
    /\ Hook("Respond", "none", "single") /\ UNCHANGED Env
FinishIncremental ==
    /\ stage = "exec" /\ kind = "incremental" /\ stage' = "closed"
    /\ Hook("EndStream", "none", "none") /\ UNCHANGED Env
\* ftv1's wrap_subscribe sees Ok only when no outer instrumentation answered.
Subscribed ==
    /\ stage = "start" /\ kind = "subscription" /\ stage' = "stream"
    /\ IF outer THEN UNCHANGED <<phase, emits, emittedOn, recordedEvent, recordedLate>>
       ELSE Hook("Subscribed", "none", "none")
    /\ UNCHANGED Env
SubscribeFails ==
    /\ stage = "start" /\ kind = "subscription" /\ stage' = "closed"
    /\ Hook("Respond", "none", "requestError") /\ UNCHANGED Env
\* One source event: its root field (on the subscription type) first, then
\* the fields below it.
EventRootField ==
    /\ stage = "stream" /\ events < MaxEvents
    /\ events' = events + 1 /\ stage' = "event"
    /\ Hook("SubscriptionField", "event", "none")
    /\ UNCHANGED <<kind, outer, active, late>>
EventChildField ==
    /\ stage = "event" /\ \E e \in {"FieldStart", "FieldEnd"} : Hook(e, "event", "none")
    /\ UNCHANGED <<Env, stage>>
EventDone ==
    /\ stage = "event" /\ stage' = "stream"
    /\ UNCHANGED <<Env, phase, emits, emittedOn, recordedEvent, recordedLate>>
SourceError ==
    /\ stage = "stream" /\ stage' = "closed"
    /\ Hook("Respond", "none", "streamEvent") /\ UNCHANGED Env
SourceDone ==
    /\ stage = "stream" /\ stage' = "closed"
    /\ Hook("EndStream", "none", "none") /\ UNCHANGED Env
Cancel ==
    /\ stage /= "closed" /\ stage' = "closed"
    /\ Hook("Cancel", "none", "none") /\ UNCHANGED Env
LateRespond ==
    /\ Hostile /\ stage = "closed" /\ late = 0 /\ late' = 1
    /\ Hook("Respond", "none", "single")
    /\ UNCHANGED <<kind, outer, active, events, stage>>
LateField ==
    /\ Hostile /\ stage = "closed" /\ late = 0 /\ late' = 1
    /\ Hook("FieldStart", "operation", "none")
    /\ UNCHANGED <<kind, outer, active, events, stage>>

Closed == stage = "closed"
Terminated == Closed /\ UNCHANGED vars

Next == PrepareFails \/ BeginExecute \/ OperationField \/ FinishQuery
        \/ FinishIncremental \/ Subscribed \/ SubscribeFails \/ EventRootField
        \/ EventChildField \/ EventDone \/ SourceError \/ SourceDone \/ Cancel
        \/ LateRespond \/ LateField \/ Terminated

Spec == Init /\ [][Next]_vars
        /\ WF_vars(FinishQuery) /\ WF_vars(FinishIncremental)
        /\ WF_vars(SourceDone) /\ WF_vars(PrepareFails) /\ WF_vars(EventDone)

\* ---- properties (same as the as-is model, plus the phase) ---------------
\* Accepted exception: an outer instrumentation answered wrap_subscribe and
\* the source failed before its first event. Nothing tells ftv1 that this
\* request is a subscription, so the error response carries a trace with
\* only that root error (docs/known-limitations.md).
EmitOnlyOnSingleResponses ==
    "streamEvent" \in emittedOn => (outer /\ events = 0)
EmitAtMostOnce == emits <= 1
NoEventRecording == ~recordedEvent
NoRecordingAfterEnd == ~recordedLate
\* Once core closed the request, the trace is finished (nothing more is
\* recorded or emitted, and the state only waits to be dropped).
ClosedMeansFinished == (Closed /\ active) => phase = "Finished"
\* Finished is final.
FinishedIsFinal == [][phase = "Finished" => phase' = "Finished"]_vars
Finishes == <>Closed
Releases == active ~> (phase = "Finished")

ProbeEmittedSingle == ~("single" \in emittedOn)
ProbeEmittedRequestError == ~("requestError" \in emittedOn)
ProbeIncrementalClosed == ~(Closed /\ kind = "incremental" /\ active)
ProbeStreamClosed == ~(Closed /\ kind = "subscription" /\ events = MaxEvents)
ProbeOuterStreaming == ~(phase = "Streaming" /\ outer)
ProbeStreaming == ~(phase = "Streaming" /\ ~outer)
ProbeCancelledWhileRecording == ~(Closed /\ active /\ emits = 0 /\ kind = "query")
ProbeSkipped == ~(Closed /\ ~active /\ kind = "query")
=============================================================================
