------------------------ MODULE SubscriptionStreamAsIs ------------------------
\* As-is model of a subscription's response stream, before this pass: PR #32's
\* `SourceEventMapper` (src/subscription.rs at 9a524fc) wrapped in
\* `ResponseStream`, driven by an async runtime and a hostile environment.
\* Kept as evidence; the fixed model is ../SubscriptionStream.tla.
\*
\* What one `poll_next` does (src/subscription.rs:549-608, one atomic step
\* here: it runs synchronously on the consumer's task with `&mut self`):
\*   Created   --Polled--> Streaming, then as Streaming          (:556)
\*   Streaming  polls the source (:563):
\*     Pending        -> Pending (the source keeps the waker)
\*     Some(Ok(ev))   -> Executing with a new execution, then as Executing
\*     Some(Err(e))   -> Errored, yields the error response (:576)
\*     None           -> Completed, yields None (:583)
\*   Executing  polls the execution (:590):
\*     Pending        -> Pending (the execution's leaves keep the waker)
\*     Ready(resp)    -> Streaming, yields resp (:593)
\*   Completed / Errored / Cancelled -> None (:603); `ResponseStream` then
\*     drops the mapper (:309).
\* The source is not polled while an event executes (backpressure: the
\* source buffers, the stream holds at most one event).
\*
\* Environment:
\* - the producer queues up to N events, then completes or fails (EndKind);
\* - an event's execution finishes later (resolvers, its own dataloader
\*   waves: DispatchDriver.tla) or at once, and may panic (`Panicky`);
\* - the source may await a load on the *subscription's* dataloader before
\*   yielding each event (`SourceLoads`: a loader taken from the subscribe
\*   resolver's ctx and moved into the stream). Its keys are queued on
\*   `ExecutionRequest::dispatcher`, which only the subscribe step drives
\*   (DispatchDriver around the async subscribe resolver, :805); nothing
\*   dispatches it afterwards;
\* - the consumer polls when woken (or spuriously), abandons a pending
\*   `next()` (select!), catches a panic and polls again, drops or closes
\*   the stream at any time.
EXTENDS Naturals, Sequences

CONSTANT N

Terminal == {"completed", "errored", "cancelled"}
Phases == {"created", "streaming", "executing"} \cup Terminal

VARIABLE s
vars == <<s>>

TypeOK ==
    /\ s.phase \in Phases
    /\ s.srcAlive \in BOOLEAN /\ s.srcWaker \in BOOLEAN
    /\ s.produced \in 0..N /\ s.taken \in 0..N /\ s.ended \in BOOLEAN
    /\ s.load \in {"none", "queued", "inflight", "done"} /\ s.loadWaker \in BOOLEAN
    /\ s.exec \in {"none", "pending", "ready", "poisoned"} /\ s.execWaker \in BOOLEAN
    /\ s.started \in 0..N /\ s.closed \in 0..N /\ s.open \in 0..1
    /\ s.consumer \in {"idle", "waiting", "gone"} /\ s.woken \in BOOLEAN
    /\ s.lastOut \in {"-", "pending", "some", "nil", "panic"}
    /\ s.panics \in 0..3

Init ==
    \E endKind \in {"complete", "error"}, srcLoads \in BOOLEAN, panicky \in BOOLEAN :
        s = [phase |-> "created", srcAlive |-> TRUE, srcWaker |-> FALSE,
             produced |-> 0, taken |-> 0, ended |-> FALSE, endKind |-> endKind,
             srcLoads |-> srcLoads, load |-> "none", loadWaker |-> FALSE,
             exec |-> "none", execWaker |-> FALSE, panicky |-> panicky,
             started |-> 0, closed |-> 0, open |-> 0,
             responses |-> << >>, consumer |-> "idle", woken |-> FALSE,
             lastFrom |-> "created", lastOut |-> "-", panics |-> 0,
             droppedIn |-> "-"]

\* ---- one poll_next ---------------------------------------------------------

\* The execution of the current event after one poll of it (:590-601).
AfterExec(x, r) ==
    CASE r = "ready" ->
            [x EXCEPT !.responses = Append(x.responses, x.taken), !.exec = "none",
                      !.open = 0, !.closed = x.closed + 1, !.phase = "streaming",
                      !.execWaker = FALSE, !.lastOut = "some"]
      [] r = "pending" ->
            [x EXCEPT !.exec = "pending", !.execWaker = TRUE, !.phase = "executing",
                      !.lastOut = "pending"]
      \* A resolver panics: the unwind leaves the poll. The execution's
      \* locals are dropped by the unwind (ExecuteHooks::drop runs
      \* on_execute_cancelled; the event's scope goes), the async block is
      \* poisoned, and the mapper stays Executing with its source.
      [] r = "panic" ->
            [x EXCEPT !.exec = "poisoned", !.open = 0, !.closed = x.closed + 1,
                      !.phase = "executing", !.execWaker = FALSE,
                      !.panics = x.panics + 1, !.lastOut = "panic"]

ExecOutcomes(x, fresh) ==
    { AfterExec(x, r) :
        r \in (IF fresh THEN {"ready", "pending"}
               ELSE IF x.exec = "ready" THEN {"ready"} ELSE {"pending"})
              \cup (IF x.panicky /\ x.exec /= "ready" THEN {"panic"} ELSE {}) }

\* The source yields its next event: a new execution starts (:565-575).
StartEvent(x) ==
    [x EXCEPT !.taken = x.taken + 1, !.load = "none", !.started = x.started + 1,
              !.open = 1, !.exec = "pending", !.phase = "executing", !.srcWaker = FALSE]

SourceOutcomes(x) ==
    IF x.srcLoads /\ x.taken < x.produced /\ x.load /= "done"
    \* The source awaits its load: the key is queued on the subscription's
    \* loader and the LoadFuture keeps the waker. Nothing dispatches it.
    THEN {[x EXCEPT !.load = IF x.load = "none" THEN "queued" ELSE x.load,
                    !.loadWaker = TRUE, !.lastOut = "pending"]}
    ELSE IF x.taken < x.produced THEN ExecOutcomes(StartEvent(x), TRUE)
    ELSE IF x.ended
    THEN IF x.endKind = "complete"
         THEN {[x EXCEPT !.phase = "completed", !.srcAlive = FALSE, !.srcWaker = FALSE,
                         !.loadWaker = FALSE, !.lastOut = "nil"]}
         ELSE {[x EXCEPT !.phase = "errored", !.srcAlive = FALSE, !.srcWaker = FALSE,
                         !.loadWaker = FALSE, !.responses = Append(x.responses, 0),
                         !.lastOut = "some"]}
    ELSE {[x EXCEPT !.srcWaker = TRUE, !.lastOut = "pending"]}

PollOutcomes(x) ==
    CASE x.phase \in Terminal -> {[x EXCEPT !.lastOut = "nil"]}
      \* Polling a poisoned async block panics again.
      [] x.phase = "executing" /\ x.exec = "poisoned" ->
            {[x EXCEPT !.panics = x.panics + 1, !.lastOut = "panic"]}
      [] x.phase = "executing" -> ExecOutcomes(x, FALSE)
      [] OTHER -> SourceOutcomes([x EXCEPT !.phase = "streaming"])

PollStep ==
    /\ s.consumer /= "gone" /\ s.panics < 3
    /\ \E n \in PollOutcomes([s EXCEPT !.woken = FALSE, !.lastFrom = s.phase]) :
         s' = [n EXCEPT !.consumer = IF n.lastOut = "pending" THEN "waiting" ELSE "idle"]

\* The executor polls the consumer's task once it was woken.
PollWoken == s.consumer = "waiting" /\ s.woken /\ PollStep
\* A new `next()` call, a spurious poll, or a poll after catching a panic.
Poll == PollStep

\* ---- environment ----------------------------------------------------------

WakeSource(x) ==
    IF x.srcWaker THEN [x EXCEPT !.srcWaker = FALSE, !.woken = TRUE] ELSE x

Produce ==
    /\ s.srcAlive /\ ~s.ended /\ s.produced < N
    /\ s' = WakeSource([s EXCEPT !.produced = s.produced + 1])

EndSource ==
    /\ s.srcAlive /\ ~s.ended
    /\ s' = WakeSource([s EXCEPT !.ended = TRUE])

ExecDone ==
    /\ s.exec = "pending"
    /\ s' = [s EXCEPT !.exec = "ready", !.execWaker = FALSE, !.woken = s.woken \/ s.execWaker]

\* The consumer drops its pending `next()` future (it lost a select!).
Abandon ==
    /\ s.consumer = "waiting"
    /\ s' = [s EXCEPT !.consumer = "idle"]

\* Drop or close (:288, :611): the mapper's state goes, with the source, the
\* execution (its hooks report the cancellation), and every waker they
\* held; keys queued on the subscription's loaders are aborted with it.
Drop ==
    /\ s.consumer /= "gone"
    /\ s' = [s EXCEPT !.consumer = "gone",
                      !.phase = IF s.phase \in Terminal THEN s.phase ELSE "cancelled",
                      !.srcAlive = FALSE, !.exec = "none", !.open = 0,
                      !.closed = s.closed + s.open,
                      !.srcWaker = FALSE, !.execWaker = FALSE, !.loadWaker = FALSE,
                      !.load = IF s.load \in {"queued", "inflight"} THEN "none" ELSE s.load,
                      !.droppedIn = s.phase]

Gone == s.consumer = "gone" /\ UNCHANGED vars

Next == Poll \/ Produce \/ EndSource \/ ExecDone \/ Abandon \/ Drop \/ Gone

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Produce \/ EndSource) /\ WF_vars(ExecDone) /\ WF_vars(PollWoken)

-----------------------------------------------------------------------------
\* Properties (the same in ../SubscriptionStream.tla).

NumEvents(seq) == Len(SelectSeq(seq, LAMBDA r : r > 0))

\* Exactly one response per source event, in source order; a source error
\* is one final response.
InOrderExactlyOnce ==
    \A i \in 1..Len(s.responses) :
        s.responses[i] = i \/ (s.responses[i] = 0 /\ i = Len(s.responses))
\* Completion and errors lose nothing that was produced before them.
NoneLost ==
    /\ s.phase = "completed" => Len(s.responses) = s.produced
    /\ s.phase = "errored" => NumEvents(s.responses) = s.produced
                              /\ s.responses[Len(s.responses)] = 0
\* The stream holds at most the event it is executing (the source buffers);
\* only a drop or a poll that unwinds discards it.
AtMostOneEventHeld ==
    (s.consumer /= "gone" /\ s.panics = 0) =>
        s.taken = NumEvents(s.responses) + (IF s.exec /= "none" THEN 1 ELSE 0)
\* A finished stream owns nothing: no source, no execution, no waker.
TerminalOwnsNothing ==
    s.phase \in Terminal =>
        ~s.srcAlive /\ s.exec = "none" /\ ~s.srcWaker /\ ~s.execWaker /\ ~s.loadWaker
\* Dropping or closing releases everything at once, in every phase,
\* including the subscription's queued keys.
DroppedOwnsNothing ==
    s.consumer = "gone" =>
        /\ s.phase \in Terminal /\ ~s.srcAlive /\ s.exec = "none"
        /\ s.load \notin {"queued", "inflight"}
\* Every execution's hooks run once: started = ended or cancelled + running.
HooksBalanced ==
    /\ s.started = s.closed + s.open
    /\ s.open = (IF s.exec \in {"pending", "ready"} THEN 1 ELSE 0)
\* Fused: a finished stream returns None.
FusedAfterTerminal == s.lastFrom \in Terminal => s.lastOut \in {"nil", "-"}
\* A poll that unwound leaves the stream finished, its source released
\* (a transport that catches the panic can poll or drop it safely).
UnwoundOwnsNothing == s.panics > 0 => s.phase \in Terminal /\ ~s.srcAlive
PollAfterPanicIsNone == s.panics <= 1
\* No response once finished.
NothingAfterTerminal ==
    [][s.phase \in Terminal => s'.responses = s.responses]_vars
\* No lost wake-up: a pending `next()` is eventually answered (or abandoned,
\* or the stream dropped), whatever the source awaits.
NextResolves == s.consumer = "waiting" ~> s.consumer /= "waiting"

\* Probes: each must be violated (reachable).
ProbeCompleted == ~(s.phase = "completed" /\ Len(s.responses) = N)
ProbeErrored == ~(s.phase = "errored" /\ Len(s.responses) > 1)
ProbeExecutingWithNextQueued == ~(s.phase = "executing" /\ s.exec = "pending" /\ s.produced > s.taken)
ProbeDroppedMidEvent == ~(s.droppedIn = "executing")
ProbeDroppedWaiting == ~(s.droppedIn = "streaming")
ProbeDroppedUnpolled == ~(s.droppedIn = "created")
ProbeAbandonedMidEvent == ~(s.consumer = "idle" /\ s.exec = "pending" /\ s.execWaker)
ProbeSourceLoadQueued == ~(s.load = "queued")
ProbePanicked == ~(s.panics > 0)
ProbeFusedPoll == ~(s.lastFrom \in Terminal /\ s.lastOut = "nil")
=============================================================================
