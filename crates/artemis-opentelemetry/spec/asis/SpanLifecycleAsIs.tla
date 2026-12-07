-------------------------- MODULE SpanLifecycleAsIs --------------------------
\* As-is model (before this pass, origin/main 870fa62) of how
\* OpenTelemetryInstrumentation (src/instrumentation.rs) ends the spans it
\* starts below the request span: graphql.parse / graphql.validate (started
\* and ended around a synchronous `next.run`), graphql.execute /
\* graphql.subscribe / graphql.subscription.event (a future), and field spans
\* on both routes of `wrap_field` (route A: no custom resolver, no context
\* attach; route B: custom resolver, context attached around `next.resolve`).
\*
\* One span site is chosen in Init. The environment is hostile: the inner
\* call (`next.run` / `next.resolve`, which runs user resolvers and inner
\* instrumentations) may return Ready (ok or error), return Pending, or
\* unwind (a panic); a pending future may be polled to completion, unwind, or
\* be dropped at any point, including before its first poll (a sibling field
\* panicking in the same poll drops sibling futures that were created but
\* not yet polled).
\*
\* As written in the code:
\* - sync sites (parse/validate, and the Ready path of both field routes)
\*   hold the span with no guard (instrumentation.rs:626-645, 657-667,
\*   471-490, 520-542): an unwind drops it without `end()`;
\* - async sites create `SpanEndGuard` inside the `async move` block
\*   (instrumentation.rs:501, 545, 707, 756), so it is armed only by the
\*   first poll: a future dropped before it drops the span without `end()`.
\* A span dropped without `end()` is "dropped": the OpenTelemetry API does
\* not promise to export it; opentelemetry_sdk ends it from Drop, without
\* graphql.cancelled and with the status of a success.
EXTENDS Naturals

CONSTANTS Sites   \* subset of {"parse", "fieldA", "fieldB", "execute"}

Kind(s) == CASE s = "parse"   -> "sync"
             [] s = "fieldA"  -> "field"
             [] s = "fieldB"  -> "field"
             [] s = "execute" -> "async"

VARIABLES
    site,     \* the span site this behaviour exercises
    step,     \* "idle" | "calling" | "pending" | "done"
    armed,    \* SpanEndGuard exists
    polled,   \* the future was polled at least once
    ends,     \* explicit Span::end calls
    endKind,  \* "none" | "ok" | "error" | "cancelled" | "dropped"
    outcome,  \* ground truth: "none" | "ok" | "error" | "abandoned"
    current   \* Context::current() as seen by code outside this field's call/poll

vars == <<site, step, armed, polled, ends, endKind, outcome, current>>

TypeOK ==
    /\ site \in Sites
    /\ step \in {"idle", "calling", "pending", "done"}
    /\ armed \in BOOLEAN /\ polled \in BOOLEAN
    /\ ends \in 0..3
    /\ endKind \in {"none", "ok", "error", "cancelled", "dropped"}
    /\ outcome \in {"none", "ok", "error", "abandoned"}
    /\ current \in {"enclosing", "field"}

Init ==
    /\ site \in Sites
    /\ step = "idle" /\ armed = FALSE /\ polled = FALSE
    /\ ends = 0 /\ endKind = "none" /\ outcome = "none"
    /\ current = "enclosing"

\* span_builder(..).start_with_context(..). Sync and field sites then call
\* `next` synchronously; async sites return the boxed future unpolled.
Start ==
    /\ step = "idle"
    /\ step' = IF Kind(site) = "async" THEN "pending" ELSE "calling"
    /\ current' = IF site = "fieldB" THEN "field" ELSE "enclosing"   \* _attach (l. 532)
    /\ UNCHANGED <<site, armed, polled, ends, endKind, outcome>>

\* The span is gone: ended explicitly, or dropped with it.
Finish(kind) ==
    /\ ends' = IF kind = "dropped" THEN ends ELSE ends + 1
    /\ endKind' = kind
    /\ step' = "done"

\* next returns Ready(res): span.end() / field_cx.span().end() right away.
ReturnReady(res) ==
    /\ step = "calling"
    /\ outcome' = res
    /\ Finish(res)
    /\ current' = "enclosing"
    /\ UNCHANGED <<site, armed, polled>>

\* next returns Pending: the span moves into a new `async move` block; the
\* guard is created inside it (armed on first poll).
ReturnPending ==
    /\ step = "calling"
    /\ Kind(site) = "field"
    /\ step' = "pending"
    /\ current' = "enclosing"
    /\ UNCHANGED <<site, armed, polled, ends, endKind, outcome>>

\* A panic inside next: no guard on the synchronous path.
UnwindInCall ==
    /\ step = "calling"
    /\ outcome' = "abandoned"
    /\ Finish("dropped")
    /\ current' = "enclosing"      \* ContextGuard drop on unwind
    /\ UNCHANGED <<site, armed, polled>>

\* First (or later) poll that does not complete. WithContext attaches and
\* detaches inside the poll, so nothing outside observes it.
PollPending ==
    /\ step = "pending"
    /\ ~polled
    /\ polled' = TRUE
    /\ armed' = TRUE               \* `let guard = SpanEndGuard::new(..)`
    /\ UNCHANGED <<site, step, ends, endKind, outcome, current>>

PollComplete(res) ==
    /\ step = "pending"
    /\ outcome' = res
    /\ Finish(res)                 \* guard.finish_ok / finish_*error
    /\ armed' = TRUE
    /\ polled' = TRUE
    /\ UNCHANGED <<site, current>>

\* Unwind inside a poll, or the future dropped between polls (or before the
\* first one).
Abandon ==
    /\ step = "pending"
    /\ outcome' = "abandoned"
    /\ Finish(IF armed THEN "cancelled" ELSE "dropped")
    /\ UNCHANGED <<site, armed, polled, current>>

UnwindInPoll ==
    /\ step = "pending"
    /\ outcome' = "abandoned"
    /\ Finish("cancelled")         \* the poll ran, so the guard exists
    /\ armed' = TRUE
    /\ polled' = TRUE
    /\ UNCHANGED <<site, current>>

Done == step = "done" /\ UNCHANGED vars

Next ==
    \/ Start
    \/ \E r \in {"ok", "error"} : ReturnReady(r) \/ PollComplete(r)
    \/ ReturnPending \/ UnwindInCall \/ PollPending \/ Abandon \/ UnwindInPoll
    \/ Done

Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------
\* Every started span is ended by an explicit end(), exactly once.
EndedOnce == step = "done" => ends = 1
NoDoubleEnd == ends <= 1
\* graphql.cancelled exactly on spans whose work was abandoned.
CancelledIffAbandoned ==
    step = "done" => ((endKind = "cancelled") <=> (outcome = "abandoned"))
\* Error status exactly on errors.
StatusMatchesOutcome ==
    step = "done" /\ outcome \in {"ok", "error"} => endKind = outcome
\* A field's context is never current outside its own call or poll.
ContextRestored == step # "calling" => current = "enclosing"

ProbeReadyOk        == ~(step = "done" /\ ~polled /\ outcome = "ok" /\ Kind(site) # "async")
ProbeReadyError     == ~(step = "done" /\ ~polled /\ outcome = "error")
ProbePendingOk      == ~(step = "done" /\ polled /\ outcome = "ok")
ProbeUnpolledDrop   == ~(step = "done" /\ ~polled /\ outcome = "abandoned" /\ Kind(site) # "sync")
ProbePolledDrop     == ~(step = "done" /\ polled /\ outcome = "abandoned")
ProbeUnwindInCall   == ~(step = "done" /\ outcome = "abandoned" /\ Kind(site) = "sync")
=============================================================================
