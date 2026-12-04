-------------------------- MODULE DispatchDriver ---------------------------
\* Model of the explicit DispatchDriver + JoinAll state machine in
\* crates/artemis-core/src/dispatch.rs.
\*
\* `NextPhase` and `NextAction` below are the exact transition table of
\* `driver_transition` in src/dispatch.rs, pinned by the unit test
\* `dispatch::tests::driver_transition_agrees_with_spec_on_every_pair`.
\* Everything else is the hostile async runtime + BatchDispatcher + sibling
\* resolver environment driving it.
\*
\* Rerun: see crates/artemis-core/spec/README.md.
EXTENDS Naturals, FiniteSets

CONSTANTS
    Resolvers,      \* e.g. {1, 2} (also checked at {1, 2, 3})
    MaxLoopSteps,   \* model-only bound on iterations inside a single poll()
    MaxEmptyWaves   \* model-only bound on empty-wave (0-key) stalling responses

VARIABLES
    \* ---- Explicit DispatchDriver state (src/dispatch.rs) ----
    phase,          \* DriverPhase: "PollingInner" | "Dispatching" | "PollingAfterEmptyWave" | "Done"
    action,         \* current DriverAction inside poll(), or "Idle" between polls
    dispatchFuture, \* in-flight dispatch future status when phase = "Dispatching":
                    \*   "none" | "pending_async" | "ready_ok" | "ready_zero"
    loopSteps,      \* model-only bound counter within a single poll() call

    \* ---- Explicit JoinAll state (src/dispatch.rs) ----
    joinState,      \* JoinAllState: "Polling" | "Done"
    slotState,      \* [r \in Resolvers -> "Pending" | "Ready"] (meaningful while joinState = "Polling")
    remaining,      \* JoinAllState::Polling::remaining

    \* ---- Hostile runtime / resolver / dispatcher environment ----
    resPhase,       \* [r \in Resolvers -> "init" | "wait_key" | "wait_io" | "io_ready" | "done"]
    polledThisWave, \* [r \in Resolvers -> BOOLEAN]
    keyQueued,      \* [r \in Resolvers -> BOOLEAN]
    keyInflight,    \* [r \in Resolvers -> BOOLEAN]
    keyResolved,    \* [r \in Resolvers -> BOOLEAN]
    phantomPending, \* remaining stalling empty waves where has_pending() = TRUE but dispatch() = 0
    woken,          \* whether runtime task waker is currently scheduled
    invalidStep,    \* safety flag: TRUE if driver_transition returned None
    coalesceViolated \* safety flag: TRUE if a dispatch wave started with an unpolled sibling

vars == <<phase, action, dispatchFuture, loopSteps, joinState, slotState,
          remaining, resPhase, polledThisWave, keyQueued, keyInflight,
          keyResolved, phantomPending, woken, invalidStep, coalesceViolated>>

\* ---- The explicit transition table (src/dispatch.rs::driver_transition) ----
\* Returns [ok |-> BOOLEAN, next |-> DriverPhase, act |-> DriverAction].
Transition(p, ev) ==
    CASE (p \in {"PollingInner", "PollingAfterEmptyWave"} /\ ev = "PollEntered") ->
            [ok |-> TRUE, next |-> "PollingInner", act |-> "PollInner"]
      [] (p = "Dispatching" /\ ev = "PollEntered") ->
            [ok |-> TRUE, next |-> "Dispatching", act |-> "PollDispatch"]
      [] (p = "Dispatching" /\ ev = "DispatchPending") ->
            [ok |-> TRUE, next |-> "Dispatching", act |-> "ReturnPending"]
      [] (p = "Dispatching" /\ ev = "DispatchReadyNonEmpty") ->
            [ok |-> TRUE, next |-> "PollingInner", act |-> "PollInner"]
      [] (p = "Dispatching" /\ ev = "DispatchReadyEmpty") ->
            [ok |-> TRUE, next |-> "PollingAfterEmptyWave", act |-> "PollInner"]
      [] (p \in {"PollingInner", "PollingAfterEmptyWave"} /\ ev = "InnerReady") ->
            [ok |-> TRUE, next |-> "Done", act |-> "ReturnReady"]
      [] (p = "PollingInner" /\ ev = "InnerPendingWithQueuedKeys") ->
            [ok |-> TRUE, next |-> "Dispatching", act |-> "StartDispatch"]
      [] (p = "PollingAfterEmptyWave" /\ ev = "InnerPendingWithQueuedKeys") ->
            [ok |-> TRUE, next |-> "PollingInner", act |-> "YieldAndWake"]
      [] (p \in {"PollingInner", "PollingAfterEmptyWave"} /\ ev = "InnerPendingIdle") ->
            [ok |-> TRUE, next |-> "PollingInner", act |-> "ReturnPending"]
      [] OTHER ->
            [ok |-> FALSE, next |-> p, act |-> "Idle"]

Init ==
    /\ phase = "PollingInner"
    /\ action = "Idle"
    /\ dispatchFuture = "none"
    /\ loopSteps = 0
    /\ joinState = "Polling"
    /\ slotState = [r \in Resolvers |-> "Pending"]
    /\ remaining = Cardinality(Resolvers)
    /\ resPhase = [r \in Resolvers |-> "init"]
    /\ polledThisWave = [r \in Resolvers |-> FALSE]
    /\ keyQueued = [r \in Resolvers |-> FALSE]
    /\ keyInflight = [r \in Resolvers |-> FALSE]
    /\ keyResolved = [r \in Resolvers |-> FALSE]
    /\ phantomPending \in 0..MaxEmptyWaves
    /\ woken = TRUE
    /\ invalidStep = FALSE
    /\ coalesceViolated = FALSE

\* Runtime invokes DispatchDriver::poll(cx)
EnterPoll ==
    /\ action = "Idle"
    /\ phase # "Done"
    /\ woken
    /\ LET tr == Transition(phase, "PollEntered") IN
       /\ invalidStep' = (invalidStep \/ ~tr.ok)
       /\ phase' = tr.next
       /\ action' = tr.act
    /\ loopSteps' = 0
    /\ woken' = FALSE
    /\ UNCHANGED <<dispatchFuture, joinState, slotState, remaining, resPhase,
                   polledThisWave, keyQueued, keyInflight, keyResolved,
                   phantomPending, coalesceViolated>>

\* DriverAction::PollDispatch
StepPollDispatch ==
    /\ action = "PollDispatch"
    /\ LET ev == CASE dispatchFuture = "pending_async" -> "DispatchPending"
                   [] dispatchFuture = "ready_ok"      -> "DispatchReadyNonEmpty"
                   [] dispatchFuture = "ready_zero"    -> "DispatchReadyEmpty"
                   [] OTHER                            -> "DispatchPending"
           tr == Transition(phase, ev)
       IN
       /\ invalidStep' = (invalidStep \/ ~tr.ok)
       /\ phase' = tr.next
       /\ dispatchFuture' = IF tr.next = "Dispatching" THEN dispatchFuture ELSE "none"
       /\ action' = IF tr.act = "ReturnPending" THEN "Idle" ELSE tr.act
    /\ UNCHANGED <<loopSteps, joinState, slotState, remaining, resPhase,
                   polledThisWave, keyQueued, keyInflight, keyResolved,
                   phantomPending, woken, coalesceViolated>>

\* DriverAction::PollInner (drives JoinAll::poll)
StepPollInner ==
    /\ action = "PollInner"
    /\ loopSteps < MaxLoopSteps
    /\ joinState = "Polling"
    /\ \E nextPhase \in [Resolvers -> {"wait_key", "wait_io", "done"}] :
        /\ \A r \in Resolvers :
            CASE resPhase[r] = "init"     -> nextPhase[r] \in {"wait_key", "wait_io", "done"}
              [] resPhase[r] = "io_ready" -> nextPhase[r] \in {"wait_key", "done"}
              [] resPhase[r] = "wait_key" -> nextPhase[r] = IF keyResolved[r] THEN "done" ELSE "wait_key"
              [] resPhase[r] = "wait_io"  -> nextPhase[r] = "wait_io"
              [] resPhase[r] = "done"     -> nextPhase[r] = "done"
        /\ LET newQueued  == [r \in Resolvers |->
                               keyQueued[r] \/ (nextPhase[r] = "wait_key" /\ resPhase[r] # "wait_key")]
               newSlots   == [r \in Resolvers |->
                               IF slotState[r] = "Pending" /\ nextPhase[r] = "done"
                               THEN "Ready" ELSE slotState[r]]
               newRem     == Cardinality({r \in Resolvers : newSlots[r] = "Pending"})
               pendingNow == (\E r \in Resolvers : newQueued[r]) \/ (phantomPending > 0)
               ev         == IF newRem = 0 THEN "InnerReady"
                             ELSE IF pendingNow THEN "InnerPendingWithQueuedKeys"
                             ELSE "InnerPendingIdle"
               tr         == Transition(phase, ev)
           IN
           /\ invalidStep' = (invalidStep \/ ~tr.ok)
           /\ phase' = tr.next
           /\ resPhase' = nextPhase
           /\ polledThisWave' = [r \in Resolvers |-> TRUE]
           /\ keyQueued' = newQueued
           /\ IF newRem = 0
              THEN /\ joinState' = "Done"
                   /\ slotState' = newSlots
                   /\ remaining' = 0
                   /\ action' = "Idle"
                   /\ UNCHANGED <<dispatchFuture, loopSteps, keyInflight, keyResolved,
                                  phantomPending, woken, coalesceViolated>>
              ELSE /\ joinState' = "Polling"
                   /\ slotState' = newSlots
                   /\ remaining' = newRem
                   /\ CASE tr.act = "YieldAndWake" ->
                             /\ woken' = TRUE
                             /\ action' = "Idle"
                             /\ UNCHANGED <<dispatchFuture, loopSteps, keyInflight,
                                            keyResolved, phantomPending, coalesceViolated>>
                        [] tr.act = "ReturnPending" ->
                             /\ action' = "Idle"
                             /\ UNCHANGED <<dispatchFuture, loopSteps, keyInflight,
                                            keyResolved, phantomPending, woken, coalesceViolated>>
                        [] tr.act = "StartDispatch" ->
                             /\ coalesceViolated' = (coalesceViolated \/ (\E r \in Resolvers : ~polledThisWave'[r]))
                             /\ action' = "StartDispatch"
                             /\ loopSteps' = loopSteps + 1
                             /\ UNCHANGED <<dispatchFuture, keyInflight, keyResolved,
                                            phantomPending, woken>>
                        [] OTHER ->
                             /\ action' = "Idle"
                             /\ UNCHANGED <<dispatchFuture, loopSteps, keyInflight,
                                            keyResolved, phantomPending, woken, coalesceViolated>>

\* DriverAction::StartDispatch: creates dispatch_owned() and moves to PollDispatch
StepStartDispatch ==
    /\ action = "StartDispatch"
    /\ action' = "PollDispatch"
    /\ IF \E r \in Resolvers : keyQueued[r]
       THEN \/ /\ dispatchFuture' = "pending_async"
               /\ keyInflight' = [r \in Resolvers |-> keyInflight[r] \/ keyQueued[r]]
               /\ keyQueued' = [r \in Resolvers |-> FALSE]
               /\ UNCHANGED <<keyResolved, phantomPending>>
            \/ /\ dispatchFuture' = "ready_ok"
               /\ keyResolved' = [r \in Resolvers |-> keyResolved[r] \/ keyQueued[r]]
               /\ keyQueued' = [r \in Resolvers |-> FALSE]
               /\ UNCHANGED <<keyInflight, phantomPending>>
            \/ (/\ phantomPending > 0
                /\ dispatchFuture' = "ready_zero"
                /\ phantomPending' = phantomPending - 1
                /\ UNCHANGED <<keyQueued, keyInflight, keyResolved>>)
       ELSE \/ /\ dispatchFuture' = "ready_zero"
               /\ phantomPending' = IF phantomPending > 0 THEN phantomPending - 1 ELSE 0
               /\ UNCHANGED <<keyQueued, keyInflight, keyResolved>>
            \/ /\ dispatchFuture' = "pending_async"
               /\ UNCHANGED <<keyQueued, keyInflight, keyResolved, phantomPending>>
    /\ UNCHANGED <<phase, loopSteps, joinState, slotState, remaining, resPhase,
                   polledThisWave, woken, invalidStep, coalesceViolated>>

\* Hostile environment: async dispatch future completes and wakes the task
AsyncDispatchCompletes ==
    /\ action = "Idle"
    /\ phase = "Dispatching"
    /\ dispatchFuture = "pending_async"
    /\ IF \E r \in Resolvers : keyInflight[r]
       THEN /\ dispatchFuture' = "ready_ok"
            /\ keyResolved' = [r \in Resolvers |-> keyResolved[r] \/ keyInflight[r]]
            /\ keyInflight' = [r \in Resolvers |-> FALSE]
            /\ woken' = TRUE
            /\ UNCHANGED phantomPending
       ELSE /\ dispatchFuture' = "ready_zero"
            /\ phantomPending' = IF phantomPending > 0 THEN phantomPending - 1 ELSE 0
            /\ woken' = TRUE
            /\ UNCHANGED <<keyInflight, keyResolved>>
    /\ UNCHANGED <<phase, action, loopSteps, joinState, slotState, remaining,
                   resPhase, polledThisWave, keyQueued, invalidStep, coalesceViolated>>

\* Hostile environment: sibling external I/O completes and wakes the task
ExternalIoCompletes(r) ==
    /\ action = "Idle"
    /\ phase # "Done"
    /\ resPhase[r] = "wait_io"
    /\ resPhase' = [resPhase EXCEPT ![r] = "io_ready"]
    /\ polledThisWave' = [polledThisWave EXCEPT ![r] = FALSE]
    /\ woken' = TRUE
    /\ UNCHANGED <<phase, action, dispatchFuture, loopSteps, joinState,
                   slotState, remaining, keyQueued, keyInflight, keyResolved,
                   phantomPending, invalidStep, coalesceViolated>>

\* Hostile environment: spurious runtime wakeup
SpuriousWakeup ==
    /\ action = "Idle"
    /\ phase # "Done"
    /\ ~woken
    /\ woken' = TRUE
    /\ UNCHANGED <<phase, action, dispatchFuture, loopSteps, joinState,
                   slotState, remaining, resPhase, polledThisWave, keyQueued,
                   keyInflight, keyResolved, phantomPending, invalidStep,
                   coalesceViolated>>

Terminated ==
    /\ phase = "Done"
    /\ action = "Idle"
    /\ UNCHANGED vars

Next ==
    \/ EnterPoll
    \/ StepPollDispatch
    \/ StepPollInner
    \/ StepStartDispatch
    \/ AsyncDispatchCompletes
    \/ \E r \in Resolvers : ExternalIoCompletes(r)
    \/ SpuriousWakeup
    \/ Terminated

Fairness ==
    /\ WF_vars(EnterPoll)
    /\ WF_vars(StepPollDispatch)
    /\ WF_vars(StepPollInner)
    /\ WF_vars(StepStartDispatch)
    /\ SF_vars(AsyncDispatchCompletes)
    /\ \A r \in Resolvers : SF_vars(ExternalIoCompletes(r))

Spec == Init /\ [][Next]_vars /\ Fairness

----------------------------------------------------------------------------
\* Safety invariants

TypeOK ==
    /\ phase \in {"PollingInner", "Dispatching", "PollingAfterEmptyWave", "Done"}
    /\ action \in {"Idle", "PollDispatch", "PollInner", "StartDispatch"}
    /\ joinState \in {"Polling", "Done"}

NoInvalidTransition == ~invalidStep

RemainingMatchesPending ==
    joinState = "Polling" =>
        remaining = Cardinality({r \in Resolvers : slotState[r] = "Pending"})

FrontierCoalesced == ~coalesceViolated

\* Whenever DispatchDriver returns Poll::Pending (action = "Idle") while not Done,
\* at least one wakeup source MUST be armed so the task cannot hang forever.
NeverParkedWithoutWakeup ==
    (action = "Idle" /\ phase # "Done") =>
        (woken
         \/ (phase = "Dispatching" /\ dispatchFuture = "pending_async")
         \/ (\E r \in Resolvers : resPhase[r] = "wait_io"))

\* Structural invariant of DriverStorage / JoinAllState:
\* active dispatch exists iff Dispatching; Done implies JoinAll is Done.
StoragePhaseConsistent ==
    /\ (phase = "Done") => (joinState = "Done" /\ dispatchFuture = "none")
    /\ (phase # "Dispatching") => (dispatchFuture = "none")
    /\ (action = "Idle") => (phase # "PollingAfterEmptyWave")

\* Liveness: every execution eventually reaches Done.
EventuallyDone == <>(phase = "Done")

----------------------------------------------------------------------------
\* Reachability probes (most specific first; every probe MUST be violated)
ProbeIoReadyDuringAsyncDispatch ==
    ~(\E r \in Resolvers : resPhase[r] = "io_ready" /\ phase = "Dispatching" /\ dispatchFuture = "pending_async")
ProbeEmptyWavePhase == phase # "PollingAfterEmptyWave"
ProbeBothIoAndKey   == ~(\E r1, r2 \in Resolvers : resPhase[r1] = "wait_io" /\ resPhase[r2] = "wait_key")
ProbeDispatching    == phase # "Dispatching"
ProbeDone           == phase # "Done"
=============================================================================
