--------------------- MODULE RequestInstrumentationsAsIs ---------------------
\* As-is model of `ExecutionRequest`'s dual instrumentation storage
\* (`pub instrumentations: Vec<Arc<dyn Instrumentation>>` and private
\* `shared_instrumentations: Option<Arc<[Arc<dyn Instrumentation>]>>` in
\* src/executor.rs:81-84) together with `PhaseMasks` bit-index alignment across
\* the four entry paths (`execute`, `execute_document`, `subscribe`,
\* `execute_incremental`) and `start_request_mut` / `start_request_ref`
\* (src/instrumentation.rs:2149-2290).
\*
\* Every guard and write is copied verbatim from the code today:
\*   - `with_instrumentation`          src/executor.rs:338-344
\*   - `with_shared_instrumentations`  src/executor.rs:348-365
\*   - direct push to `pub instrumentations` (any external caller)
\*   - `effective_instrumentations`    src/executor.rs:373-381
\*   - `take_owned_instrumentations`   src/executor.rs:383-394
\*   - `restore_owned_instrumentations` src/executor.rs:396-401
\*   - `start_request_mut`             src/instrumentation.rs:2149-2225
\*   - `start_request_ref`             src/instrumentation.rs:2230-2290
\*   - `subscribe_instrumented`        src/subscription.rs:1472-1778
\*   - `execute_incremental`           src/incremental/mod.rs:146-472
EXTENDS Naturals, Sequences, FiniteSets

\* Three distinct hook identities so we can observe:
\*   - shared + direct-push split (2 hooks)
\*   - subsequent builder call after split (3rd hook, order inversion)
\* Bound: each hook is attached at most once, with distinct phase profiles:
\*   "S" = shared validation hook (phases {"V"}, e.g. MaxDepth / MaxComplexity)
\*   "O" = owned request+execute hook (phases {"R", "E"}) or execute-only ("E")
\*   "X" = extra hook attached via builder after split (phases {"V"})
Hooks   == {"S", "O", "X"}
Entries == {"execute", "execute_document", "subscribe_inc", "subscribe_sub", "incremental"}
Phases  == {"R", "V", "E"}

\* Representative phase profile for "O": either {"R", "E"} (triggers start_request_mut)
\* or {"E"} (skips start_request_mut, still enters subscribe/incremental take_owned)
\* or {"V"} (parse/validate only).
OProfiles == {{"R", "E"}, {"E"}, {"V"}}

VARIABLES
    oPhases,           \* phase set declared by hook "O"
    oAction,           \* "Continue" | "Skip" when "O" runs on_request_start
    owned,             \* ExecutionRequest.instrumentations (Seq(Hooks))
    shared,            \* ExecutionRequest.shared_instrumentations (<<>> = None)
    expected,          \* ghost: logical hook list in registration order
    pc,                \* "building" | "masked" | "started" | "done" | "unwound"
    entry,             \* chosen entry path once building finishes
    \* PhaseMasks bitsets (1-based indices into the slice seen at entry)
    reqMask,
    valMask,
    execMask,
    \* RequestStates active bitset (1-based indices)
    activeBits,
    started,           \* started count from start_request_mut / start_request_ref
    passedStarted,     \* started passed to OwnedRequestHooks / RequestHooks
    hasActiveReq,      \* has_active_request flag after filter_by_states
    \* Observed hook invocations
    ranReqStart,       \* set of hooks whose on_request_start ran
    ranVal,            \* set of hooks whose validate hook ran
    ranExec,           \* set of hooks whose execute hook ran
    wrongSlotReqStart, \* on_request_start called on a hook without "R"
    wrongSlotPhase,    \* validate or execute called on a hook without that phase
    orderCorrupted     \* builder merge scrambled registration order

vars == <<oPhases, oAction, owned, shared, expected, pc, entry,
          reqMask, valMask, execMask, activeBits, started, passedStarted,
          hasActiveReq, ranReqStart, ranVal, ranExec,
          wrongSlotReqStart, wrongSlotPhase, orderCorrupted>>

HookPhases(h) ==
    CASE h = "S" -> {"V"}
      [] h = "O" -> oPhases
      [] h = "X" -> {"V"}

HookSet(s) == {s[i] : i \in 1..Len(s)}
Indices(s) == 1..Len(s)

\* executor.rs:373-381 `effective_instrumentations(&self)`
Effective(ow, sh) ==
    IF Len(ow) > 0 THEN ow
    ELSE IF Len(sh) > 0 THEN sh
    ELSE <<>>

\* executor.rs:383-394 `take_owned_instrumentations(&mut self)`
TakeMerged(ow, sh) ==
    IF Len(sh) > 0 THEN
        IF Len(ow) = 0 THEN sh
        ELSE sh \o ow
    ELSE ow

\* PhaseMasks::from_slice (instrumentation.rs:156-217)
MaskFor(s, p) == {i \in 1..Len(s) : p \in HookPhases(s[i])}

TypeOK ==
    /\ oPhases \in OProfiles
    /\ oAction \in {"Continue", "Skip"}
    /\ owned \in Seq(Hooks)
    /\ shared \in Seq(Hooks)
    /\ expected \in Seq(Hooks)
    /\ pc \in {"building", "masked", "started", "done", "unwound"}
    /\ entry \in {"none"} \cup Entries
    /\ reqMask \subseteq 1..3
    /\ valMask \subseteq 1..3
    /\ execMask \subseteq 1..3
    /\ activeBits \subseteq 1..3
    /\ started \in 0..3
    /\ passedStarted \in 0..3
    /\ hasActiveReq \in BOOLEAN
    /\ ranReqStart \subseteq Hooks
    /\ ranVal \subseteq Hooks
    /\ ranExec \subseteq Hooks
    /\ wrongSlotReqStart \in BOOLEAN
    /\ wrongSlotPhase \in BOOLEAN
    /\ orderCorrupted \in BOOLEAN

Init ==
    /\ oPhases \in OProfiles
    /\ oAction \in {"Continue", "Skip"}
    /\ owned = <<>>
    /\ shared = <<>>
    /\ expected = <<>>
    /\ pc = "building"
    /\ entry = "none"
    /\ reqMask = {}
    /\ valMask = {}
    /\ execMask = {}
    /\ activeBits = {}
    /\ started = 0
    /\ passedStarted = 0
    /\ hasActiveReq = FALSE
    /\ ranReqStart = {}
    /\ ranVal = {}
    /\ ranExec = {}
    /\ wrongSlotReqStart = FALSE
    /\ wrongSlotPhase = FALSE
    /\ orderCorrupted = FALSE

\* executor.rs:348-365 `with_shared_instrumentations`
\* Modelled for attaching "S" or "X" (when not yet attached).
WithShared(h) ==
    /\ pc = "building"
    /\ h \in {"S", "X"}
    /\ h \notin HookSet(expected)
    /\ expected' = Append(expected, h)
    /\ IF Len(owned) = 0 /\ Len(shared) = 0
       THEN /\ shared' = <<h>>
            /\ owned' = <<>>
            /\ UNCHANGED orderCorrupted
       ELSE /\ owned' = owned \o shared \o <<h>>
            /\ shared' = <<>>
            /\ orderCorrupted' = (orderCorrupted \/ (owned' # expected'))
    /\ UNCHANGED <<oPhases, oAction, pc, entry, reqMask, valMask, execMask,
                   activeBits, started, passedStarted, hasActiveReq,
                   ranReqStart, ranVal, ranExec, wrongSlotReqStart, wrongSlotPhase>>

\* executor.rs:338-344 `with_instrumentation`
\* NOTE: extends `self.instrumentations` with `shared` AFTER existing `owned`!
WithInstrumentation(h) ==
    /\ pc = "building"
    /\ h \in {"O", "X"}
    /\ h \notin HookSet(expected)
    /\ expected' = Append(expected, h)
    /\ IF Len(shared) > 0
       THEN /\ owned' = owned \o shared \o <<h>>
            /\ shared' = <<>>
            /\ orderCorrupted' = (orderCorrupted \/ (owned' # expected'))
       ELSE /\ owned' = Append(owned, h)
            /\ shared' = shared
            /\ UNCHANGED orderCorrupted
    /\ UNCHANGED <<oPhases, oAction, pc, entry, reqMask, valMask, execMask,
                   activeBits, started, passedStarted, hasActiveReq,
                   ranReqStart, ranVal, ranExec, wrongSlotReqStart, wrongSlotPhase>>

\* Direct mutation of `pub instrumentations` by caller (e.g. `req.instrumentations.push(h)`).
DirectPushOwned(h) ==
    /\ pc = "building"
    /\ h \in {"O"}
    /\ h \notin HookSet(expected)
    /\ expected' = Append(expected, h)
    /\ owned' = Append(owned, h)
    /\ UNCHANGED <<oPhases, oAction, shared, pc, entry, reqMask, valMask, execMask,
                   activeBits, started, passedStarted, hasActiveReq,
                   ranReqStart, ranVal, ranExec, wrongSlotReqStart, wrongSlotPhase,
                   orderCorrupted>>

\* Entry point computes `PhaseMasks::from_slice(request.effective_instrumentations())`
\* (executor.rs:1768, executor.rs:2020, subscription.rs:1327, incremental/mod.rs:151).
EnterRequest(e) ==
    /\ pc = "building"
    /\ e \in Entries
    /\ Len(expected) > 0
    /\ LET eff == Effective(owned, shared) IN
       /\ entry' = e
       /\ reqMask' = MaskFor(eff, "R")
       /\ valMask' = MaskFor(eff, "V")
       /\ execMask' = MaskFor(eff, "E")
       /\ pc' = "masked"
    /\ UNCHANGED <<oPhases, oAction, owned, shared, expected, activeBits,
                   started, passedStarted, hasActiveReq, ranReqStart, ranVal,
                   ranExec, wrongSlotReqStart, wrongSlotPhase, orderCorrupted>>

\* Request start phase:
\*   - If `reqMask # {}` on owned-request entries: `start_request_mut` calls
\*     `take_owned_instrumentations()` (MERGING shared \o owned!), iterates
\*     1..Len(taken) using the OLD `reqMask`, and restores into `owned`/`shared`.
\*   - If `reqMask # {}` on `execute_document`: `start_request_ref` reads
\*     `effective_instrumentations()` without merging.
\*   - If `reqMask = {}`: skips start_request; all slots stay active.
StartRequest ==
    /\ pc = "masked"
    /\ IF reqMask = {}
       THEN /\ activeBits' = 1..3
            /\ started' = 0
            /\ hasActiveReq' = FALSE
            /\ ranReqStart' = {}
            /\ wrongSlotReqStart' = FALSE
            /\ pc' = "started"
            /\ UNCHANGED <<owned, shared, reqMask, valMask, execMask>>
       ELSE IF entry = "execute_document"
       THEN \* start_request_ref (instrumentation.rs:2235)
            LET sl == Effective(owned, shared)
                ran == {sl[i] : i \in (1..Len(sl) \cap reqMask)}
                wrong == \E i \in (1..Len(sl) \cap reqMask) : "R" \notin HookPhases(sl[i])
                act == {i \in 1..Len(sl) :
                           (i \notin reqMask) \/ ~(sl[i] = "O" /\ oAction = "Skip")}
                newReqMask == reqMask \cap act
            IN /\ ranReqStart' = ran
               /\ wrongSlotReqStart' = wrong
               /\ activeBits' = act
               /\ started' = Len(sl)
               /\ reqMask' = newReqMask
               /\ valMask' = valMask \cap act
               /\ execMask' = execMask \cap act
               /\ hasActiveReq' = (newReqMask # {})
               /\ pc' = "started"
               /\ UNCHANGED <<owned, shared>>
       ELSE \* start_request_mut (instrumentation.rs:2157-2223)
            LET taken == TakeMerged(owned, shared)
                ran == {taken[i] : i \in (1..Len(taken) \cap reqMask)}
                wrong == \E i \in (1..Len(taken) \cap reqMask) : "R" \notin HookPhases(taken[i])
                \* Note: slot i runs on_request_start iff i \in reqMask; if taken[i] = "O"
                \* and oAction = "Skip", slot i is NOT marked active.
                act == {i \in 1..Len(taken) :
                           (i \notin reqMask) \/ ~(taken[i] = "O" /\ oAction = "Skip")}
                \* restore_owned_instrumentations puts merged Vec into `owned`, or Shared into `shared`
                newOwned == IF Len(shared) > 0 /\ Len(owned) = 0 THEN <<>> ELSE taken
                newShared == IF Len(shared) > 0 /\ Len(owned) = 0 THEN shared ELSE <<>>
                \* filter_by_states (instrumentation.rs:223-259) masks OLD bitsets by `act`
                newReqMask == reqMask \cap act
            IN /\ ranReqStart' = ran
               /\ wrongSlotReqStart' = wrong
               /\ activeBits' = act
               /\ started' = Len(taken)
               /\ owned' = newOwned
               /\ shared' = newShared
               /\ reqMask' = newReqMask
               /\ valMask' = valMask \cap act
               /\ execMask' = execMask \cap act
               /\ hasActiveReq' = (newReqMask # {})
               /\ pc' = "started"
    /\ UNCHANGED <<oPhases, oAction, expected, entry, passedStarted,
                   ranVal, ranExec, wrongSlotPhase, orderCorrupted>>

\* Panic inside `on_request_start` during `start_request_mut` (instrumentation.rs:2157-2223):
\* `take_owned_instrumentations` already moved storage out; unwind skips
\* `restore_owned_instrumentations`, leaving `request` empty!
StartRequestPanic ==
    /\ pc = "masked"
    /\ reqMask # {}
    /\ entry # "execute_document"
    /\ owned' = <<>>
    /\ shared' = <<>>
    /\ pc' = "unwound"
    /\ UNCHANGED <<oPhases, oAction, expected, entry, reqMask, valMask, execMask,
                   activeBits, started, passedStarted, hasActiveReq,
                   ranReqStart, ranVal, ranExec, wrongSlotReqStart, wrongSlotPhase,
                   orderCorrupted>>

\* Validation & execution phases:
\*   - Validate uses `effective_instrumentations()` with `valMask`
\*   - Execute uses:
\*       * `execute` / `execute_document`: `effective_instrumentations()` with `execMask`
\*       * `subscribe_sub` (subscription.rs:1723): `take_owned_instrumentations()` with `execMask`!
\*       * `subscribe_inc` (subscription.rs:1706 -> incremental/mod.rs:449):
\*           `take_owned_instrumentations()` with `execMask` AND raw `started`!
\*       * `incremental` (incremental/mod.rs:396,449):
\*           `take_owned_instrumentations()` with `execMask`, `IF hasActiveReq THEN started ELSE 0`!
RunPhases ==
    /\ pc = "started"
    /\ LET valSl == Effective(owned, shared)
           execSl == IF entry \in {"subscribe_sub", "subscribe_inc", "incremental"}
                     THEN TakeMerged(owned, shared)
                     ELSE Effective(owned, shared)
           valIdxs == 1..Len(valSl) \cap valMask
           execIdxs == 1..Len(execSl) \cap execMask
           wrongV == \E i \in valIdxs : "V" \notin HookPhases(valSl[i])
           wrongE == \E i \in execIdxs : "E" \notin HookPhases(execSl[i])
           pStarted == IF entry = "subscribe_inc" THEN started
                       ELSE IF hasActiveReq THEN started
                       ELSE 0
       IN /\ ranVal' = {valSl[i] : i \in valIdxs}
          /\ ranExec' = {execSl[i] : i \in execIdxs}
          /\ wrongSlotPhase' = (wrongV \/ wrongE)
          /\ passedStarted' = pStarted
          /\ pc' = "done"
    /\ UNCHANGED <<oPhases, oAction, owned, shared, expected, entry,
                   reqMask, valMask, execMask, activeBits, started,
                   hasActiveReq, ranReqStart, wrongSlotReqStart, orderCorrupted>>

Done == pc \in {"done", "unwound"} /\ UNCHANGED vars

Next ==
    \/ \E h \in Hooks : WithShared(h) \/ WithInstrumentation(h) \/ DirectPushOwned(h)
    \/ \E e \in Entries : EnterRequest(e)
    \/ StartRequest
    \/ StartRequestPanic
    \/ RunPhases
    \/ Done

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Expected active hooks after request start: a hook is skipped only if it
\* declared "R" and returned "Skip" (only "O" can Skip here).
ExpectedActive(h) ==
    h \in HookSet(expected) /\ ~("R" \in HookPhases(h) /\ h = "O" /\ oAction = "Skip")

\* Bug 1: No hook in `expected` is silently dropped from REQUEST, VALIDATE, or EXECUTE.
NoDroppedHooks ==
    pc = "done" =>
        /\ \A h \in HookSet(expected) : ("R" \in HookPhases(h)) => (h \in ranReqStart)
        /\ \A h \in HookSet(expected) :
             (ExpectedActive(h) /\ "V" \in HookPhases(h)) => (h \in ranVal)
        /\ \A h \in HookSet(expected) :
             (ExpectedActive(h) /\ "E" \in HookPhases(h)) => (h \in ranExec)

\* Bug 2: No hook is ever invoked for a phase it did not declare (shifted bitmask).
NoWrongSlotInvocation ==
    ~wrongSlotReqStart /\ ~wrongSlotPhase

\* Bug 2b: Builder merges preserve registration order `[shared..., owned...]`.
CanonicalOrderPreserved == ~orderCorrupted

\* Bug 3: `subscription.rs:1706` never passes non-zero `started` when `!hasActiveReq`.
NoStaleStartedWhenInactive ==
    (pc = "done" /\ ~hasActiveReq) => passedStarted = 0

\* Bug 4: Panic during `start_request_mut` does not strip instrumentations from request.
StoragePreservedOnUnwind ==
    pc = "unwound" => TakeMerged(owned, shared) = expected

\* Probes (expected to be reached)
ProbeSplitExecute      == ~(pc = "done" /\ entry = "execute" /\ "S" \in HookSet(expected) /\ "O" \in HookSet(expected))
ProbeSplitDoc          == ~(pc = "done" /\ entry = "execute_document" /\ "S" \in HookSet(expected) /\ "O" \in HookSet(expected))
ProbeSplitSubscribe    == ~(pc = "done" /\ entry = "subscribe_sub" /\ "S" \in HookSet(expected) /\ "O" \in HookSet(expected))
ProbeSplitIncremental  == ~(pc = "done" /\ entry = "incremental" /\ "S" \in HookSet(expected) /\ "O" \in HookSet(expected))
ProbeUnwound           == pc # "unwound"
=============================================================================
