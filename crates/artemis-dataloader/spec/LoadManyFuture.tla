-------------------------- MODULE LoadManyFuture ---------------------------
\* Explicit single-enum model of `LoadManyFuture` (`LoadManyState`, src/slot.rs)
\* and `LoadManyOrderedFuture` (`LoadManyOrderedState`, src/slot.rs).
\*
\* Replaces the four separate fields (`results`, `pending`, `immediate_error`,
\* `completed`) with one enum:
\*   ReadyOk | ReadyErr | Pending | Completed
\*
\* During construction (`load_many_cached_warm` / `load_many_ordered_cached_warm`),
\* hitting a cached error immediately drops the builder's `results` and `pending`
\* and returns `ReadyErr`. During `poll`, reading `FastOutcome::Aborted`
\* settles waiters and transitions the state to `Completed` (dropping `results`
\* and any sibling pending `LoadFuture`s) BEFORE calling `aborted()`.
\*
\* Rerun:
\*   npx --yes tla@0.0.15 -continue crates/artemis-dataloader/spec/LoadManyFuture.tla
EXTENDS Naturals

VARIABLES
    \* Builder locals during `load_many_cached_warm` (only meaningful while building)
    buildStep,
    builderResults,
    builderPending,
    \* Single-enum state of LoadManyFuture once constructed
    state,          \* "Building" | "ReadyOk" | "ReadyErr" | "Pending" | "Completed"
    \* Observable resources held by the live future
    holdsResults,
    holdsPending,
    \* Model-only ghost state for observable lifecycle outcome
    outcome         \* "building" | "live" | "ready_ok" | "ready_err" | "aborted_unwound" | "dropped"

vars == <<buildStep, builderResults, builderPending, state, holdsResults, holdsPending, outcome>>

Init ==
    /\ buildStep = 0
    /\ builderResults = FALSE
    /\ builderPending = FALSE
    /\ state = "Building"
    /\ holdsResults = FALSE
    /\ holdsPending = FALSE
    /\ outcome = "building"

\* ---- Construction: load_many_cached_warm / load_many_ordered_cached_warm ----

BuildCachedHit ==
    /\ state = "Building" /\ buildStep < 2
    /\ builderResults' = TRUE
    /\ buildStep' = buildStep + 1
    /\ IF buildStep + 1 = 2
       THEN /\ state' = IF builderPending THEN "Pending" ELSE "ReadyOk"
            /\ holdsResults' = TRUE
            /\ holdsPending' = builderPending
            /\ outcome' = "live"
       ELSE /\ UNCHANGED <<state, holdsResults, holdsPending, outcome>>
    /\ UNCHANGED builderPending

BuildMiss ==
    /\ state = "Building" /\ buildStep < 2
    /\ builderPending' = TRUE
    /\ buildStep' = buildStep + 1
    /\ IF buildStep + 1 = 2
       THEN /\ state' = "Pending"
            /\ holdsResults' = builderResults
            /\ holdsPending' = TRUE
            /\ outcome' = "live"
       ELSE /\ UNCHANGED <<state, holdsResults, holdsPending, outcome>>
    /\ UNCHANGED builderResults

\* Cached error immediately collapses to ReadyErr, dropping builder results & pending.
BuildCachedError ==
    /\ state = "Building" /\ buildStep < 2
    /\ buildStep' = 2
    /\ builderResults' = FALSE
    /\ builderPending' = FALSE
    /\ state' = "ReadyErr"
    /\ holdsResults' = FALSE
    /\ holdsPending' = FALSE
    /\ outcome' = "live"

\* ---- Poll: LoadManyFuture::poll / LoadManyOrderedFuture::poll ----

PollReadyOk ==
    /\ state = "ReadyOk"
    /\ state' = "Completed"
    /\ holdsResults' = FALSE
    /\ holdsPending' = FALSE
    /\ outcome' = "ready_ok"
    /\ UNCHANGED <<buildStep, builderResults, builderPending>>

PollReadyErr ==
    /\ state = "ReadyErr"
    /\ state' = "Completed"
    /\ holdsResults' = FALSE
    /\ holdsPending' = FALSE
    /\ outcome' = "ready_err"
    /\ UNCHANGED <<buildStep, builderResults, builderPending>>

PollPendingOk ==
    /\ state = "Pending"
    /\ state' = "Completed"
    /\ holdsResults' = FALSE
    /\ holdsPending' = FALSE
    /\ outcome' = "ready_ok"
    /\ UNCHANGED <<buildStep, builderResults, builderPending>>

PollPendingErr ==
    /\ state = "Pending"
    /\ state' = "Completed"
    /\ holdsResults' = FALSE
    /\ holdsPending' = FALSE
    /\ outcome' = "ready_err"
    /\ UNCHANGED <<buildStep, builderResults, builderPending>>

\* Reading Outcome::Aborted transitions state -> Completed (dropping results
\* and pending batches/wakers) BEFORE calling aborted() to panic!
PollPendingAbortedUnwind ==
    /\ state = "Pending"
    /\ state' = "Completed"
    /\ holdsResults' = FALSE
    /\ holdsPending' = FALSE
    /\ outcome' = "aborted_unwound"
    /\ UNCHANGED <<buildStep, builderResults, builderPending>>

DropFuture ==
    /\ state # "Building" /\ outcome # "dropped"
    /\ state' = "Completed"
    /\ holdsResults' = FALSE
    /\ holdsPending' = FALSE
    /\ outcome' = "dropped"
    /\ UNCHANGED <<buildStep, builderResults, builderPending>>

Terminated ==
    /\ outcome = "dropped"
    /\ UNCHANGED vars

Next ==
    \/ BuildCachedHit
    \/ BuildMiss
    \/ BuildCachedError
    \/ PollReadyOk
    \/ PollReadyErr
    \/ PollPendingOk
    \/ PollPendingErr
    \/ PollPendingAbortedUnwind
    \/ DropFuture
    \/ Terminated

Spec == Init /\ [][Next]_vars

\* ---- Invariants ----

TypeOK ==
    /\ buildStep \in 0..2
    /\ builderResults \in BOOLEAN
    /\ builderPending \in BOOLEAN
    /\ state \in {"Building", "ReadyOk", "ReadyErr", "Pending", "Completed"}
    /\ holdsResults \in BOOLEAN
    /\ holdsPending \in BOOLEAN
    /\ outcome \in {"building", "live", "ready_ok", "ready_err", "aborted_unwound", "dropped"}

\* Rule 1: A ReadyErr future holds neither pending batches nor cached results.
ImmediateErrorExclusive ==
    state = "ReadyErr" => (~holdsPending /\ ~holdsResults)

\* Rule 2: After an aborted() poll unwinds, the future is already Completed
\* and has released all pending batches/wakers and cached results.
AbortedUnwindMarksCompleted ==
    outcome = "aborted_unwound" => (state = "Completed" /\ ~holdsPending /\ ~holdsResults)

\* Rule 3: Completed holds no pending batches and no cached results.
CompletedIsClean ==
    state = "Completed" => (~holdsPending /\ ~holdsResults)

\* ---- Probes ----
ProbeReadyErrLive == ~(state = "ReadyErr" /\ outcome = "live")
ProbeReadyOk == ~(outcome = "ready_ok")
ProbeReadyErr == ~(outcome = "ready_err")
ProbeAborted == ~(outcome = "aborted_unwound")
=============================================================================
