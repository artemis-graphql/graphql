------------------------ MODULE EntitiesDispatchAsIs ------------------------
\* As-is model of `EntityResolver` sync/async dispatch in
\* `crates/artemis-federation/src/entity.rs` (lines 144-187, 1048-1251).
\*
\* `EntityResolver` exposes three independent optional sync methods alongside
\* the required async `resolve_entities`:
\*   - `is_sync_per_item(&self) -> bool`         (entity.rs:155, default false)
\*   - `resolve_entity_sync(...) -> Result<..>`  (entity.rs:167, default Err)
\*   - `resolve_entities_sync(...) -> Result<..>`(entity.rs:181, default Err)
\*
\* That gives 8 capability combinations per resolver. Two batches ("A", "B")
\* and up to 2 representations (each "A", "B", or "Bad") suffice to exercise
\* `Batches::Empty`, `Batches::One` (`resolve_one_batch`, entity.rs:1064-1146),
\* and `Batches::Many` (`resolve_many_batches`, entity.rs:1148-1251).
EXTENDS Naturals, FiniteSets

CONSTANTS Slots

RepTypes == {"A", "B", "Bad"}
BatchTypes == {"A", "B"}
Paths == {"none", "entity_sync", "batch_sync", "async"}

VARIABLES
    \* Resolver capability flags (entity.rs:155, 167, 181), fixed per run
    syncPerItem,     \* [BatchTypes -> BOOLEAN]
    entitySyncOk,    \* [BatchTypes -> BOOLEAN]
    batchSyncOk,     \* [BatchTypes -> BOOLEAN]
    \* Request inputs
    reps,            \* [Slots -> RepTypes]
    \* Execution state
    phase,           \* "init" | "awaiting" | "settled" | "panicked"
    dispatchPath,    \* [BatchTypes -> Paths]
    join,            \* [BatchTypes -> {"none", "pending", "ready"}]
    remaining        \* 0..2

vars == <<syncPerItem, entitySyncOk, batchSyncOk, reps, phase, dispatchPath, join, remaining>>

Used == {t \in BatchTypes : \E s \in Slots : reps[s] = t}

TypeOK ==
    /\ syncPerItem \in [BatchTypes -> BOOLEAN]
    /\ entitySyncOk \in [BatchTypes -> BOOLEAN]
    /\ batchSyncOk \in [BatchTypes -> BOOLEAN]
    /\ reps \in [Slots -> RepTypes]
    /\ phase \in {"init", "awaiting", "settled", "panicked"}
    /\ dispatchPath \in [BatchTypes -> Paths]
    /\ join \in [BatchTypes -> {"none", "pending", "ready"}]
    /\ remaining \in 0..2

Init ==
    /\ syncPerItem \in [BatchTypes -> BOOLEAN]
    /\ entitySyncOk \in [BatchTypes -> BOOLEAN]
    /\ batchSyncOk \in [BatchTypes -> BOOLEAN]
    /\ reps \in [Slots -> RepTypes]
    /\ phase = "init"
    /\ dispatchPath = [t \in BatchTypes |-> "none"]
    /\ join = [t \in BatchTypes |-> "none"]
    /\ remaining = 0

\* Batches::Empty (entity.rs:1055-1058)
DispatchEmpty ==
    /\ phase = "init"
    /\ Used = {}
    /\ phase' = "settled"
    /\ UNCHANGED <<syncPerItem, entitySyncOk, batchSyncOk, reps, dispatchPath, join, remaining>>

\* Batches::One -> resolve_one_batch (entity.rs:1064-1146)
DispatchOne ==
    /\ phase = "init"
    /\ Cardinality(Used) = 1
    /\ LET t == CHOOSE x \in Used : TRUE IN
       IF syncPerItem[t] THEN
         \* entity.rs:1077-1124: calls resolve_entity_sync(...).expect(...)
         IF entitySyncOk[t] THEN
           /\ dispatchPath' = [dispatchPath EXCEPT ![t] = "entity_sync"]
           /\ join' = [join EXCEPT ![t] = "ready"]
           /\ remaining' = 0
           /\ phase' = "settled"
         ELSE
           \* entity.rs:1089, 1103, 1118: panic!
           /\ phase' = "panicked"
           /\ UNCHANGED <<dispatchPath, join, remaining>>
       ELSE IF batchSyncOk[t] THEN
         \* entity.rs:1128-1133
         /\ dispatchPath' = [dispatchPath EXCEPT ![t] = "batch_sync"]
         /\ join' = [join EXCEPT ![t] = "ready"]
         /\ remaining' = 0
         /\ phase' = "settled"
       ELSE
         \* entity.rs:1134-1144 (JoinOne)
         /\ dispatchPath' = [dispatchPath EXCEPT ![t] = "async"]
         /\ join' = [join EXCEPT ![t] = "pending"]
         /\ remaining' = 1
         /\ phase' = "awaiting"
    /\ UNCHANGED <<syncPerItem, entitySyncOk, batchSyncOk, reps>>

\* Batches::Many -> resolve_many_batches (entity.rs:1148-1251)
DispatchMany ==
    /\ phase = "init"
    /\ Cardinality(Used) > 1
    /\ IF \A t \in Used : syncPerItem[t] THEN
         \* entity.rs:1159-1200: all-sync-per-item fast path
         IF \A t \in Used : entitySyncOk[t] THEN
           /\ dispatchPath' = [t \in BatchTypes |-> IF t \in Used THEN "entity_sync" ELSE "none"]
           /\ join' = [t \in BatchTypes |-> IF t \in Used THEN "ready" ELSE "none"]
           /\ remaining' = 0
           /\ phase' = "settled"
         ELSE
           \* entity.rs:1179, 1193: .expect("is_sync_per_item resolver must return Ok")
           /\ phase' = "panicked"
           /\ UNCHANGED <<dispatchPath, join, remaining>>
       ELSE
         \* entity.rs:1202-1237: mixed path bypasses resolve_entity_sync completely!
         LET newPath == [t \in BatchTypes |->
                           IF t \notin Used THEN "none"
                           ELSE IF batchSyncOk[t] THEN "batch_sync"
                           ELSE "async"]
             newJoin == [t \in BatchTypes |->
                           IF t \notin Used THEN "none"
                           ELSE IF batchSyncOk[t] THEN "ready"
                           ELSE "pending"]
             rem == Cardinality({t \in Used : ~batchSyncOk[t]})
         IN /\ dispatchPath' = newPath
            /\ join' = newJoin
            /\ remaining' = rem
            /\ phase' = IF rem = 0 THEN "settled" ELSE "awaiting"
    /\ UNCHANGED <<syncPerItem, entitySyncOk, batchSyncOk, reps>>

Complete(t) ==
    /\ phase = "awaiting" /\ join[t] = "pending"
    /\ join' = [join EXCEPT ![t] = "ready"]
    /\ remaining' = remaining - 1
    /\ UNCHANGED <<syncPerItem, entitySyncOk, batchSyncOk, reps, phase, dispatchPath>>

Settle ==
    /\ phase = "awaiting" /\ remaining = 0
    /\ phase' = "settled"
    /\ UNCHANGED <<syncPerItem, entitySyncOk, batchSyncOk, reps, dispatchPath, join, remaining>>

Terminated == phase \in {"settled", "panicked"} /\ UNCHANGED vars

Next ==
    \/ DispatchEmpty
    \/ DispatchOne
    \/ DispatchMany
    \/ (\E t \in BatchTypes : Complete(t))
    \/ Settle
    \/ Terminated

Spec == Init /\ [][Next]_vars
        /\ WF_vars(DispatchEmpty) /\ WF_vars(DispatchOne) /\ WF_vars(DispatchMany)
        /\ WF_vars(Settle) /\ \A t \in BatchTypes : WF_vars(Complete(t))

-----------------------------------------------------------------------------
\* Intended rules:
\* 1. No combination of EntityResolver method implementations panics at dispatch.
NoDispatchPanic == phase /= "panicked"

\* 2. A resolver advertising `is_sync_per_item = true` whose `resolve_entity_sync`
\*    succeeds must consistently dispatch via `entity_sync`, even when another
\*    entity type in the same request is async.
SyncPerItemConsistent ==
    phase \in {"awaiting", "settled"} =>
        \A t \in Used :
            (syncPerItem[t] /\ entitySyncOk[t]) => dispatchPath[t] = "entity_sync"

\* 3. `remaining` counts pending batches.
RemainingMatchesPending ==
    phase = "awaiting" => remaining = Cardinality({t \in BatchTypes : join[t] = "pending"})

\* Probes
ProbeMixedAsyncAndSync ==
    ~(phase = "awaiting" /\ \E t1, t2 \in Used : join[t1] = "ready" /\ join[t2] = "pending")
ProbeAllSyncMany ==
    ~(phase = "settled" /\ Cardinality(Used) = 2 /\ \A t \in Used : dispatchPath[t] = "entity_sync")
ProbeOneAsync ==
    ~(phase = "awaiting" /\ Cardinality(Used) = 1 /\ remaining = 1)
ProbeEmpty ==
    ~(phase = "settled" /\ Used = {})
=============================================================================
