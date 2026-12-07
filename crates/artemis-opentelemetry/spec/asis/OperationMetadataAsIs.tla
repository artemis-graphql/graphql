------------------------ MODULE OperationMetadataAsIs ------------------------
\* As-is model (origin/main 870fa62) of `populate_operation_metadata`
\* (src/instrumentation.rs:255-311): the request span's operation metadata
\* is applied once per request, and every caller (wrap_parse, wrap_validate,
\* wrap_subscribe, wrap_execute) gets the shared `graphql.operation.name`
\* value back for its own span. The "once" is two variables:
\*   op_metadata_set: AtomicBool   (swap(true) elects the initialiser)
\*   op_name: OnceLock<Option<StringValue>>  (set after the election)
\* A caller that loses the election reads `op_name.get()`, which is empty
\* until the winner has set it.
\* Callers run concurrently here. In artemis-core today they do not: one
\* request's parse, validate, subscribe and first execute hooks run in
\* sequence, and deferred executions start after the first wrap_execute
\* returned. So a violation is latent: the types do not rule it out.
EXTENDS Naturals

CONSTANTS Callers

VARIABLES
    flag,     \* op_metadata_set
    name,     \* op_name: "unset" | "set"
    pc,       \* per caller: "idle" | "won" | "lost" | "done"
    got,      \* per caller: "none" | "name" (what it returned)
    applied   \* times the span attributes were written

vars == <<flag, name, pc, got, applied>>

TypeOK ==
    /\ flag \in BOOLEAN /\ name \in {"unset", "set"}
    /\ pc \in [Callers -> {"idle", "won", "lost", "done"}]
    /\ got \in [Callers -> {"none", "name"}]
    /\ applied \in 0..3

Init ==
    /\ flag = FALSE /\ name = "unset" /\ applied = 0
    /\ pc = [c \in Callers |-> "idle"] /\ got = [c \in Callers |-> "none"]

\* l. 262: if state.op_metadata_set.swap(true, AcqRel) { ... }
Swap(c) ==
    /\ pc[c] = "idle"
    /\ flag' = TRUE
    /\ pc' = [pc EXCEPT ![c] = IF flag THEN "lost" ELSE "won"]
    /\ UNCHANGED <<name, got, applied>>

\* l. 263: return state.op_name.get().and_then(Clone::clone)
Read(c) ==
    /\ pc[c] = "lost"
    /\ got' = [got EXCEPT ![c] = IF name = "set" THEN "name" ELSE "none"]
    /\ pc' = [pc EXCEPT ![c] = "done"]
    /\ UNCHANGED <<flag, name, applied>>

\* l. 265-310: compute, state.op_name.set(..), write the span, return it.
Initialise(c) ==
    /\ pc[c] = "won"
    /\ name' = "set"
    /\ applied' = applied + 1
    /\ got' = [got EXCEPT ![c] = "name"]
    /\ pc' = [pc EXCEPT ![c] = "done"]
    /\ UNCHANGED flag

Done == (\A c \in Callers : pc[c] = "done") /\ UNCHANGED vars

Next == Done \/ \E c \in Callers : Swap(c) \/ Read(c) \/ Initialise(c)

Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------
\* Every caller's span gets graphql.operation.name (the operation has one).
EveryCallerGetsName == \A c \in Callers : pc[c] = "done" => got[c] = "name"
\* The request span is written at most once.
AppliedAtMostOnce == applied <= 1

ProbeAllDone == ~(\A c \in Callers : pc[c] = "done")
ProbeLoserWaits == ~(\E c, d \in Callers : pc[c] = "lost" /\ pc[d] = "won")
=============================================================================
