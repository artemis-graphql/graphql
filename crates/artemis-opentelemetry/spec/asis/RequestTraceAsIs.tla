--------------------------- MODULE RequestTraceAsIs ---------------------------
\* As-is model (origin/main 870fa62) of one request's trace state in
\* OpenTelemetryInstrumentation (src/instrumentation.rs): the decision in
\* `on_request_start` (l. 571-620) between RequestAction::Skip and
\* Continue, what it stores (`RequestTraceContext` in request data,
\* `OtelRequestState` as per-request state), what resolvers then see as
\* `Context::current()` (the context `wrap_execute` / `wrap_subscribe`
\* attach with `with_context`, or the caller's ambient context when the
\* instrumentation skipped), and the request span's lifecycle under
\* artemis-core's hook guarantees (docs/limits.md: exactly one of
\* on_request_end and on_request_cancelled after Continue; none after Skip;
\* every execute closed before the request).
\*
\* Init picks the tracer and the incoming parent (from `ParentTraceContext`,
\* a raw `Context` in request data, or ambient `Context::current()`):
\*   tracer: "recording" (SDK, sampled), "unsampled" (SDK whose sampler drops
\*           this span: valid ids, not recording), "noop" (copies the
\*           parent's SpanContext, opentelemetry::trace::noop), "shutdown"
\*           (SDK after TracerProvider::shutdown: empty SpanContext);
\*   parent: "none" (absent, or a malformed traceparent, which extraction
\*           drops), "sampled", "unsampled", "suppressed" (telemetry
\*           suppressed, no span), "suppressedSpan" (suppressed, valid span).
\* The SDK returns an empty, non-recording span for a suppressed parent.
\* The caller's ambient context during execution is "none" (no outer span),
\* the worst case for propagation.
EXTENDS Naturals

CONSTANTS
    Tracers,  \* subset of {"recording", "unsampled", "noop", "shutdown"}
    Parents   \* subset of {"none", "sampled", "unsampled", "suppressed", "suppressedSpan"}

ParentValid(p)      == p \in {"sampled", "unsampled", "suppressedSpan"}
ParentSuppressed(p) == p \in {"suppressed", "suppressedSpan"}

\* The request span opentelemetry gives back for (tracer, parent).
SpanValid(t, p) ==
    CASE t = "noop"     -> ParentValid(p)
      [] t = "shutdown" -> FALSE
      [] OTHER          -> ~ParentSuppressed(p)
SpanRecording(t, p) == t = "recording" /\ ~ParentSuppressed(p)

\* on_request_start, l. 603-609, as written.
Decide(t, p) ==
    IF ~ParentSuppressed(p) /\ ~SpanRecording(t, p) /\ ~SpanValid(t, p)
    THEN "skip" ELSE "traced"

VARIABLES
    tracer, parent,
    mode,      \* "unstarted" | "skip" | "traced"
    req,       \* request span: "none" | "open" | "ended" | "cancelled"
    reqEnds,   \* end() calls on the request span
    execs,     \* executions started and not yet closed (<= 2: @defer)
    started,   \* executions started so far
    seen,      \* what a resolver saw as Context::current() (meaningful once observed)
    observed,  \* a resolver has run
    stored,    \* span in RequestTraceContext: "request" | "parent" | "none"
    closed     \* core ran on_request_end / on_request_cancelled (or would have)

vars == <<tracer, parent, mode, req, reqEnds, execs, started, seen, observed, stored, closed>>

MaxExecs == 2

\* A resolver's view: does Context::current() carry a valid span, is it
\* the incoming parent's trace, and is telemetry suppressed?
View(valid, inTrace, suppressed) ==
    [valid |-> valid, inTrace |-> inTrace, suppressed |-> suppressed]

TypeOK ==
    /\ tracer \in Tracers /\ parent \in Parents
    /\ mode \in {"unstarted", "skip", "traced"}
    /\ req \in {"none", "open", "ended", "cancelled"}
    /\ reqEnds \in 0..3
    /\ execs \in 0..MaxExecs /\ started \in 0..MaxExecs
    /\ stored \in {"request", "parent", "none"}
    /\ closed \in BOOLEAN /\ observed \in BOOLEAN
    /\ seen \in [valid : BOOLEAN, inTrace : BOOLEAN, suppressed : BOOLEAN]

Init ==
    /\ tracer \in Tracers /\ parent \in Parents
    /\ mode = "unstarted" /\ req = "none" /\ reqEnds = 0
    /\ execs = 0 /\ started = 0 /\ stored = "none"
    /\ seen = View(FALSE, FALSE, FALSE) /\ observed = FALSE
    /\ closed = FALSE

RequestStart ==
    /\ mode = "unstarted"
    /\ LET m == Decide(tracer, parent) IN
       /\ mode' = m
       /\ req' = IF m = "traced" THEN "open" ELSE "none"
       \* Skip stores the parent (l. 607); Continue stores the request cx (l. 616).
       /\ stored' = IF m = "traced" THEN "request" ELSE "parent"
    /\ UNCHANGED <<tracer, parent, reqEnds, execs, started, seen, observed, closed>>

\* An execution (or subscription event, or deferred fragment) starts and a
\* resolver inside it reads Context::current().
Execute ==
    /\ mode \in {"skip", "traced"} /\ ~closed
    /\ started < MaxExecs
    /\ started' = started + 1
    /\ execs' = execs + 1
    /\ observed' = TRUE
    /\ seen' =
         IF mode = "traced"
         \* wrap_execute: exec_cx = request_cx.with_span(execute span)
         THEN View(SpanValid(tracer, parent),
                   ParentValid(parent) /\ SpanValid(tracer, parent),
                   ParentSuppressed(parent))
         \* skipped: nothing attached, the caller's ambient context
         ELSE View(FALSE, FALSE, FALSE)
    /\ UNCHANGED <<tracer, parent, mode, req, reqEnds, stored, closed>>

ExecuteClose ==
    /\ execs > 0
    /\ execs' = execs - 1
    /\ UNCHANGED <<tracer, parent, mode, req, reqEnds, started, seen, observed, stored, closed>>

\* on_request_end (l. 777-791) or on_request_cancelled (l. 793-800): core
\* closes every execution first and calls exactly one, only after Continue.
RequestClose(kind) ==
    /\ mode \in {"skip", "traced"} /\ ~closed /\ execs = 0
    /\ closed' = TRUE
    /\ IF mode = "traced"
       THEN /\ req' = kind /\ reqEnds' = reqEnds + 1
       ELSE UNCHANGED <<req, reqEnds>>
    /\ UNCHANGED <<tracer, parent, mode, execs, started, seen, observed, stored>>

\* A dropped request: every open execution is cancelled, then the request.
Cancel ==
    /\ mode \in {"skip", "traced"} /\ ~closed /\ execs > 0
    /\ execs' = 0
    /\ UNCHANGED <<tracer, parent, mode, req, reqEnds, started, seen, observed, stored, closed>>

Done == closed /\ UNCHANGED vars

Next == RequestStart \/ Execute \/ ExecuteClose \/ Cancel
        \/ RequestClose("ended") \/ RequestClose("cancelled") \/ Done

Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------
\* Lifecycle: the request span is ended once, never while an execution runs.
RequestEndedOnce == closed /\ mode = "traced" => reqEnds = 1
NoEndWhileExecuting == req \in {"ended", "cancelled"} => execs = 0
NoSpanWhenSkipped == mode = "skip" => req = "none"

\* Propagation: when the caller sent a valid trace context, a resolver's
\* Context::current() carries a valid span of that trace, so
\* inject_current_context continues it (unsampled included).
PropagatesIncomingTrace ==
    observed /\ ParentValid(parent) => seen.valid /\ seen.inTrace
\* Suppression the caller asked for stays in force inside resolvers.
KeepsSuppression ==
    observed /\ ParentSuppressed(parent) => seen.suppressed
\* request_context() and current_context() agree on the trace: a resolver
\* that reads one or the other links outbound calls to the same trace.
RequestContextAgrees ==
    observed /\ ParentValid(parent) =>
        ((stored = "parent") \/ (stored = "request" /\ SpanValid(tracer, parent)))
            = seen.inTrace
\* Fast path: no span work at all when there is nothing to record or carry.
SkipsWhenNothingToCarry ==
    mode # "unstarted" /\ ~SpanValid(tracer, parent) /\ ~SpanRecording(tracer, parent)
        /\ ~ParentValid(parent) /\ ~ParentSuppressed(parent) => mode = "skip"

ProbeTraced           == ~(closed /\ mode = "traced" /\ SpanRecording(tracer, parent))
ProbeUnsampledParent  == ~(observed /\ parent = "unsampled" /\ tracer = "recording")
ProbeSkipped          == ~(closed /\ mode = "skip")
ProbeCancelled        == ~(req = "cancelled")
ProbeTwoExecutions    == ~(started = 2)
=============================================================================
