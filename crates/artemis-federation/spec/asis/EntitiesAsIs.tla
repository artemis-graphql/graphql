----------------------------- MODULE EntitiesAsIs -----------------------------
\* As-is model of one `Query._entities` call (EntitiesResolver::resolve in
\* src/entity.rs), before the slot lifecycle was made explicit (the fixed
\* model is ../Entities.tla).
\*
\* Lifecycle of one call:
\*   routing     entity.rs:318-342  each representation is checked (_Any,
\*               known entity, resolvable, resolver registered) and either
\*               appended to its type's batch or failed with an error at its
\*               index, synchronously
\*   awaiting    entity.rs:352-364  one resolver future per type, joined by
\*               JoinAll (entity.rs:455-501): two parallel Option vectors and a
\*               `remaining` counter; batches complete in any order
\*   settled     entity.rs:365-391  each batch result is slotted back by index
\*               through finish_entity (entity.rs:435-453); `out[i]` starts as
\*               Null, so "pending", "not found" and "failed" are the same
\*               value and only the ErrorSink tells them apart
\*
\* The resolvers are hostile: a batch may fail as a whole, return the wrong
\* number of results, or return per item: null, an error, a non-object, an
\* object without __typename, an object of the right type, or an object of
\* another entity type (a member of _Entity that the representation's type
\* is not).
\*
\* Types: "A" is an object entity, "I" an entity interface whose only
\* implementation is the object entity "C", and "X" another object entity.
\* "Bad" stands for every representation that fails routing (invalid _Any,
\* unknown type, @key(resolvable: false), no resolver): they share one path.
EXTENDS Naturals, FiniteSets

CONSTANTS Slots

RepTypes == {"A", "I", "Bad"}
BatchTypes == {"A", "I"}
UnionMembers == {"A", "C", "X"}
Possible(t) == IF t = "A" THEN {"A"} ELSE IF t = "I" THEN {"C"} ELSE {}
Shapes == {"ok", "err", "wrongCount"}
Items == {"null", "err", "nonObject", "noTypename", "own", "foreign"}
NoItems == [s \in Slots |-> "null"]

VARIABLES reps, phase, pos, routed, join, remaining, shape, items, out, errs

vars == <<reps, phase, pos, routed, join, remaining, shape, items, out, errs>>

TypeOK ==
    /\ reps \in [Slots -> RepTypes]
    /\ phase \in {"routing", "awaiting", "settled"}
    /\ routed \in [Slots -> {"pending", "batched", "rejected"}]
    /\ join \in [BatchTypes -> {"none", "pending", "ready"}]
    /\ remaining \in 0..2
    /\ shape \in [BatchTypes -> Shapes]
    /\ items \in [BatchTypes -> [Slots -> Items]]
    /\ out \in [Slots -> {"pending", "null"} \cup UnionMembers]
    /\ errs \in [Slots -> 0..3]

Init ==
    /\ reps \in [Slots -> RepTypes]
    /\ phase = "routing" /\ pos = 1
    /\ routed = [s \in Slots |-> "pending"]
    /\ join = [t \in BatchTypes |-> "none"] /\ remaining = 0
    /\ shape = [t \in BatchTypes |-> "ok"] /\ items = [t \in BatchTypes |-> NoItems]
    /\ out = [s \in Slots |-> "pending"]          \* vec![Value::Null; n], read as "not yet"
    /\ errs = [s \in Slots |-> 0]

\* entity.rs:318-342, one representation per step.
Route ==
    /\ phase = "routing" /\ pos \in Slots
    /\ IF reps[pos] = "Bad"
         THEN /\ routed' = [routed EXCEPT ![pos] = "rejected"]
              /\ errs' = [errs EXCEPT ![pos] = @ + 1]         \* add_error_at
              /\ out' = [out EXCEPT ![pos] = "null"]
         ELSE /\ routed' = [routed EXCEPT ![pos] = "batched"]
              /\ UNCHANGED <<errs, out>>
    /\ pos' = pos + 1
    /\ UNCHANGED <<reps, phase, join, remaining, shape, items>>

\* entity.rs:343-364: start one future per batch (none: return the list now).
Dispatch ==
    /\ phase = "routing" /\ pos \notin Slots
    /\ LET used == {t \in BatchTypes : \E s \in Slots : routed[s] = "batched" /\ reps[s] = t}
       IN /\ join' = [t \in BatchTypes |-> IF t \in used THEN "pending" ELSE "none"]
          /\ remaining' = Cardinality(used)
    /\ phase' = "awaiting"
    /\ UNCHANGED <<reps, pos, routed, shape, items, out, errs>>

\* JoinAll::poll (entity.rs:479-489): any pending batch may finish next, with
\* any result the resolver chooses.
Complete(t) ==
    /\ phase = "awaiting" /\ join[t] = "pending"
    /\ \E sh \in Shapes, f \in [Slots -> Items] :
         /\ \A s \in Slots : (reps[s] /= t \/ routed[s] /= "batched") => f[s] = "null"
         /\ shape' = [shape EXCEPT ![t] = sh]
         /\ items' = [items EXCEPT ![t] = IF sh = "ok" THEN f ELSE NoItems]
    /\ join' = [join EXCEPT ![t] = "ready"]
    /\ remaining' = remaining - 1
    /\ UNCHANGED <<reps, phase, pos, routed, out, errs>>

\* finish_entity (entity.rs:435-453) applied to `value.and_then(..)`.
ItemOut(t, it) ==
    CASE it = "null"       -> "null"
      [] it = "noTypename" -> IF t = "I" THEN "error" ELSE t    \* fills __typename
      [] it = "own"        -> IF t = "A" THEN "A" ELSE "C"
      [] it = "foreign"    -> "X"                               \* kept as returned
      [] OTHER             -> "error"                           \* err, nonObject

\* entity.rs:364-392: once JoinAll is ready, slot every batch back by index.
Settle ==
    /\ phase = "awaiting" /\ remaining = 0
    /\ LET slotOut(s) ==
             LET t == reps[s] IN
             IF routed[s] /= "batched" THEN "keep"
             ELSE IF shape[t] /= "ok" THEN "error"              \* entity.rs:375-390
             ELSE ItemOut(t, items[t][s])
       IN /\ out' = [s \in Slots |->
                       CASE slotOut(s) = "keep"  -> out[s]
                         [] slotOut(s) = "error" -> "null"
                         [] OTHER                -> slotOut(s)]
          /\ errs' = [s \in Slots |-> IF slotOut(s) = "error" THEN errs[s] + 1 ELSE errs[s]]
    /\ phase' = "settled"
    /\ UNCHANGED <<reps, pos, routed, join, remaining, shape, items>>

Terminated == phase = "settled" /\ UNCHANGED vars

Next == Route \/ Dispatch \/ (\E t \in BatchTypes : Complete(t)) \/ Settle \/ Terminated

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Route) /\ WF_vars(Dispatch) /\ WF_vars(Settle)
        /\ \A t \in BatchTypes : WF_vars(Complete(t))

-----------------------------------------------------------------------------
Settled == phase = "settled"

\* Every slot ends as exactly one of: an entity, null (not found), or null
\* with exactly one error.
AtMostOneErrorPerSlot == \A s \in Slots : errs[s] <= 1
ErrorMeansNull == \A s \in Slots : errs[s] > 0 => out[s] = "null"
EverySlotSettled == Settled => \A s \in Slots : out[s] /= "pending"
\* A representation of type T resolves to an object of a possible type of T
\* (T itself for an object entity, an implementation for an interface).
ResultTypeMatches ==
    Settled => \A s \in Slots : out[s] \in {"null"} \cup Possible(reps[s])
\* Slots are settled only after JoinAll has every batch result.
SettledAfterJoin == Settled => \A t \in BatchTypes : join[t] /= "pending"
\* JoinAll's counter agrees with its slots.
RemainingCountsPending ==
    phase = "awaiting" => remaining = Cardinality({t \in BatchTypes : join[t] = "pending"})

Finishes == <>Settled

ProbeOneBatchFailsOtherSucceeds ==
    ~(Settled /\ \E s1, s2 \in Slots :
        reps[s1] = "A" /\ reps[s2] = "I" /\ out[s1] = "A" /\ errs[s2] = 1)
ProbeInterfaceEntity == ~(Settled /\ \E s \in Slots : out[s] = "C")
ProbeNotFound == ~(Settled /\ \E s \in Slots : routed[s] = "batched" /\ out[s] = "null" /\ errs[s] = 0)
ProbeRejected == ~(Settled /\ \E s \in Slots : routed[s] = "rejected")
ProbeTwoBatchesInFlight == ~(phase = "awaiting" /\ remaining = 2)
ProbeSettled == ~Settled
=============================================================================
