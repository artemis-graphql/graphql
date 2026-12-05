------------------------------- MODULE Entities -------------------------------
\* Model of one `Query._entities` call after making the slot lifecycle
\* explicit (the as-is model that found the bug is asis/EntitiesAsIs.tla).
\*
\* src/entity.rs, EntitiesResolver::resolve:
\*   routing     each representation is routed synchronously; a routing
\*               failure fails its slot at once (error at its index)
\*   awaiting    one future per entity type, joined by JoinAll, whose state
\*               is explicit: Polling { slots: [Pending | Ready], remaining }
\*               then Done
\*   settled     `Slots`, the only writer of the response list, settles every
\*               batched slot exactly once through one table,
\*               settle(EntityKind, SlotEvent) -> SlotOutcome (= SlotTable),
\*               after BatchEntity::classify turns the batch result into a
\*               SlotEvent. A returned __typename must be a possible type of
\*               the representation's type, or the slot fails.
\*
\* Pinned to the code by entity::tests::settle_agrees_with_the_model (all 16
\* (EntityKind, SlotEvent) pairs) and entity::tests::classify_items.
EXTENDS Naturals, FiniteSets

CONSTANTS Slots

RepTypes == {"A", "I", "Bad"}
BatchTypes == {"A", "I"}
UnionMembers == {"A", "C", "X"}
Kind(t) == IF t = "A" THEN "Object" ELSE "Interface"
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

\* BatchEntity::classify: what a returned item is, relative to the batch type.
ItemEvent(it) ==
    CASE it = "null"       -> "Null"
      [] it = "err"        -> "ItemError"
      [] it = "nonObject"  -> "NotAnObject"
      [] it = "noTypename" -> "NoTypename"
      [] it = "own"        -> "PossibleType"
      [] it = "foreign"    -> "ImpossibleType"

\* settle(kind, event)
SlotTable(k, ev) ==
    CASE ev = "PossibleType"                        -> "Entity"
      [] ev = "NoTypename" /\ k = "Object"          -> "EntityFillTypename"
      [] ev = "Null"                                -> "NotFound"
      [] OTHER                                      -> "Failed"

\* The value a slot is filled with, per outcome.
Fill(t, it, outcome) ==
    CASE outcome = "Entity"             -> IF it = "own" THEN (IF t = "A" THEN "A" ELSE "C") ELSE "X"
      [] outcome = "EntityFillTypename" -> t
      [] OTHER                          -> "null"

\* Once JoinAll is Done, Slots settles every batched slot by index.
Settle ==
    /\ phase = "awaiting" /\ remaining = 0
    /\ LET event(s) == LET t == reps[s] IN
                       CASE shape[t] = "err"        -> "BatchFailed"
                         [] shape[t] = "wrongCount" -> "WrongCount"
                         [] OTHER                   -> ItemEvent(items[t][s])
           outcome(s) == SlotTable(Kind(reps[s]), event(s))
       IN /\ out' = [s \in Slots |->
                       IF routed[s] /= "batched" THEN out[s]
                       ELSE Fill(reps[s], items[reps[s]][s], outcome(s))]
          /\ errs' = [s \in Slots |->
                       IF routed[s] = "batched" /\ outcome(s) = "Failed"
                         THEN errs[s] + 1 ELSE errs[s]]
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
ProbeImpossibleTypeRejected ==
    ~(Settled /\ \E s \in Slots : routed[s] = "batched" /\ shape[reps[s]] = "ok"
                 /\ items[reps[s]][s] = "foreign" /\ errs[s] = 1)
ProbeFilledTypename == ~(Settled /\ \E s \in Slots : routed[s] = "batched" /\ shape[reps[s]] = "ok"
                 /\ items[reps[s]][s] = "noTypename" /\ out[s] = "A")
ProbeSettled == ~Settled
=============================================================================
