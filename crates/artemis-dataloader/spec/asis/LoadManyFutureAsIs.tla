------------------------ MODULE LoadManyFutureAsIs ------------------------
\* As-is model of `LoadManyFuture` (crates/artemis-dataloader/src/slot.rs:688-1065)
\* and its constructor `load_many_cached_warm` (loader.rs:1044-1147).
\* `LoadManyOrderedFuture` (slot.rs:1104-1428, loader.rs:1428-1492) has the same
\* separate `immediate_error: Option<E>` field and the same `aborted()` unwind gap.
\*
\* Models loading 2 keys (k1, k2) where each key during construction can be:
\*   - a cached/primed value hit (adds to `results`)
\*   - a cache miss or in-flight batch slot (adds to `pending`)
\*   - a cached error hit (`cache_errors = true`, sets `immediate_error` & breaks)
\* Followed by polling the future (receiving Pending, Ok, Err, or Aborted unwind)
\* or dropping it.
\*
\* Rerun:
\*   node .../scripts/check.mjs crates/artemis-dataloader/spec/asis/LoadManyFutureAsIs.tla
EXTENDS Naturals

VARIABLES
    \* Construction loop cursor (0 = building k1, 1 = building k2, 2 = constructed)
    buildStep,
    \* LoadManyFuture fields (slot.rs:688-693)
    hasResults,     \* !results.is_empty()
    pending,        \* "Empty" | "SingleIndexed"
    immediateErr,   \* immediate_error.is_some()
    completed,      \* completed: bool
    \* Model-only ghost state for observable lifecycle outcome
    outcome         \* "building" | "live" | "ready_ok" | "ready_err" | "aborted_unwound" | "dropped"

vars == <<buildStep, hasResults, pending, immediateErr, completed, outcome>>

Init ==
    /\ buildStep = 0
    /\ hasResults = FALSE
    /\ pending = "Empty"
    /\ immediateErr = FALSE
    /\ completed = FALSE
    /\ outcome = "building"

\* ---- Construction: load_many_cached_warm (loader.rs:1094-1146) ----

\* Key hits cached/primed value -> results.insert(key, val) (loader.rs:1101, 1119).
BuildCachedHit ==
    /\ outcome = "building" /\ buildStep < 2
    /\ hasResults' = TRUE
    /\ buildStep' = buildStep + 1
    /\ outcome' = IF buildStep + 1 = 2 THEN "live" ELSE "building"
    /\ UNCHANGED <<pending, immediateErr, completed>>

\* Key misses cache or hits in-flight batch -> pending.push_batch_slot(...) (loader.rs:1040, 1128).
BuildMiss ==
    /\ outcome = "building" /\ buildStep < 2
    /\ pending' = "SingleIndexed"
    /\ buildStep' = buildStep + 1
    /\ outcome' = IF buildStep + 1 = 2 THEN "live" ELSE "building"
    /\ UNCHANGED <<hasResults, immediateErr, completed>>

\* Key hits cached error -> *immediate_error = Some(err); break; (loader.rs:1123-1124).
\* Does NOT clear `results` or `pending`!
BuildCachedError ==
    /\ outcome = "building" /\ buildStep < 2
    /\ immediateErr' = TRUE
    /\ buildStep' = 2
    /\ outcome' = "live"
    /\ UNCHANGED <<hasResults, pending, completed>>

\* ---- Poll: LoadManyFuture::poll (slot.rs:991-1064) ----

\* First branch: immediate_error.take() is Some (slot.rs:995-1000).
PollImmediateErr ==
    /\ outcome = "live" /\ ~completed /\ immediateErr
    /\ immediateErr' = FALSE
    /\ pending' = "Empty"
    /\ hasResults' = FALSE
    /\ completed' = TRUE
    /\ outcome' = "ready_err"
    /\ UNCHANGED buildStep

\* Empty pending resolves immediately with Ok(results) (slot.rs:1003, 1051-1055).
PollEmptyOk ==
    /\ outcome = "live" /\ ~completed /\ ~immediateErr /\ pending = "Empty"
    /\ hasResults' = FALSE
    /\ completed' = TRUE
    /\ outcome' = "ready_ok"
    /\ UNCHANGED <<buildStep, pending, immediateErr>>

\* Pending slot not ready yet -> Poll::Pending (slot.rs:1062).
PollPendingWait ==
    /\ outcome = "live" /\ ~completed /\ ~immediateErr /\ pending = "SingleIndexed"
    /\ UNCHANGED vars

\* Pending slot resolves Ok (slot.rs:1051-1055).
PollPendingOk ==
    /\ outcome = "live" /\ ~completed /\ ~immediateErr /\ pending = "SingleIndexed"
    /\ pending' = "Empty"
    /\ hasResults' = FALSE
    /\ completed' = TRUE
    /\ outcome' = "ready_ok"
    /\ UNCHANGED <<buildStep, immediateErr>>

\* Pending slot resolves Err (slot.rs:1056-1061).
PollPendingErr ==
    /\ outcome = "live" /\ ~completed /\ ~immediateErr /\ pending = "SingleIndexed"
    /\ pending' = "Empty"
    /\ hasResults' = FALSE
    /\ completed' = TRUE
    /\ outcome' = "ready_err"
    /\ UNCHANGED <<buildStep, immediateErr>>

\* Pending slot reads FastOutcome::Aborted -> calls aborted() which panics!
\* Unwinds BEFORE setting completed = true or clearing pending/results
\* (slot.rs:752, 780, 806, 883, 956).
PollPendingAbortedUnwind ==
    /\ outcome = "live" /\ ~completed /\ ~immediateErr /\ pending = "SingleIndexed"
    /\ outcome' = "aborted_unwound"
    /\ UNCHANGED <<buildStep, hasResults, pending, immediateErr, completed>>

\* Future dropped by caller.
DropFuture ==
    /\ outcome \in {"live", "ready_ok", "ready_err", "aborted_unwound"}
    /\ outcome' = "dropped"
    /\ pending' = "Empty"
    /\ hasResults' = FALSE
    /\ immediateErr' = FALSE
    /\ UNCHANGED <<buildStep, completed>>

Terminated ==
    /\ outcome = "dropped"
    /\ UNCHANGED vars

Next ==
    \/ BuildCachedHit
    \/ BuildMiss
    \/ BuildCachedError
    \/ PollImmediateErr
    \/ PollEmptyOk
    \/ PollPendingOk
    \/ PollPendingErr
    \/ PollPendingAbortedUnwind
    \/ DropFuture
    \/ Terminated

Spec == Init /\ [][Next]_vars

\* ---- Invariants ----

TypeOK ==
    /\ buildStep \in 0..2
    /\ hasResults \in BOOLEAN
    /\ pending \in {"Empty", "SingleIndexed"}
    /\ immediateErr \in BOOLEAN
    /\ completed \in BOOLEAN
    /\ outcome \in {"building", "live", "ready_ok", "ready_err", "aborted_unwound", "dropped"}

\* Rule 1: A constructed future holding an immediate error must not also retain
\* pending batches or cached result values.
ImmediateErrorExclusive ==
    (outcome = "live" /\ immediateErr) => (pending = "Empty" /\ ~hasResults)

\* Rule 2: After an aborted() poll unwinds, the future must already be marked
\* completed and have released pending batches and cached results.
AbortedUnwindMarksCompleted ==
    outcome = "aborted_unwound" => (completed /\ pending = "Empty" /\ ~hasResults)

\* Rule 3: Completed implies no pending batches, no results, no immediate error.
CompletedIsClean ==
    completed => (pending = "Empty" /\ ~hasResults /\ ~immediateErr)

\* ---- Probes ----
ProbeReadyOk == ~(outcome = "ready_ok")
ProbeReadyErr == ~(outcome = "ready_err")
ProbeAborted == ~(outcome = "aborted_unwound")
=============================================================================
