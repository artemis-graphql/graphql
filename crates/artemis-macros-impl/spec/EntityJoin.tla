----------------------------- MODULE EntityJoin -----------------------------
\* `ServerBuilder::entity_fn_async` (crates/artemis-server/src/entity.rs,
\* `EntityAsyncFn` + `JoinAll`), the runtime half of `#[entity]` on an
\* `async fn`. Unchanged by this pass: the model found no bug.
\*
\* `resolve_entities` calls the function once per representation, in
\* order, building every future before the batch future is polled; each
\* slot is `Pending(fut)`, then `Ready(output)`, then `Taken` when the batch
\* completes. Each future here may await one key of this request's
\* dataloader (enqueued on its first poll, resolved by a dispatch wave) and
\* finishes `ok` or `err` (its own lookup failing). The executor
\* (`artemis-core`'s DispatchDriver, model-checked in its own spec) polls
\* the batch, and when the batch is pending with keys queued runs one
\* dispatch wave; any future may also be woken by something else. The
\* request may be dropped at any point.
EXTENDS Integers, Sequences, FiniteSets

N == 3
Idx == 1..N

VARIABLES
    loads,      \* loads[i]: future i awaits a dataloader key
    fails,      \* fails[i]: future i's lookup fails
    slot,       \* "pending", "ready", "taken"
    polled,     \* polled[i]: future i polled at least once (its key enqueued)
    queued,     \* keys enqueued and not yet dispatched
    waves,      \* dispatch waves run
    out,        \* the batch result, <<>> until complete
    dropped

vars == <<loads, fails, slot, polled, queued, waves, out, dropped>>

Init ==
    /\ loads \in [Idx -> BOOLEAN] /\ fails \in [Idx -> BOOLEAN]
    /\ slot = [i \in Idx |-> "pending"] /\ polled = [i \in Idx |-> FALSE]
    /\ queued = {} /\ waves = 0 /\ out = <<>> /\ dropped = FALSE

\* future i can complete on this poll: it awaits nothing, or its key was
\* enqueued and then dispatched.
CanFinish(i) == ~loads[i] \/ (polled[i] /\ i \notin queued /\ waves > 0)

Result(i) == IF fails[i] THEN <<"err", i>> ELSE <<"ok", i>>

\* `JoinAll::poll`: poll every Pending slot (never a Ready one), then
\* complete in slot order once none is pending.
Poll ==
    /\ ~dropped /\ out = <<>>
    /\ LET ready == {i \in Idx : slot[i] = "pending" /\ CanFinish(i)}
           first == {i \in Idx : slot[i] = "pending" /\ ~polled[i] /\ loads[i]}
           slot2 == [i \in Idx |-> IF i \in ready THEN "ready" ELSE slot[i]]
       IN /\ polled' = [i \in Idx |-> polled[i] \/ slot[i] = "pending"]
          /\ queued' = queued \cup first
          /\ IF \A i \in Idx : slot2[i] = "ready"
             THEN /\ out' = [i \in Idx |-> Result(i)]
                  /\ slot' = [i \in Idx |-> "taken"]
             ELSE /\ slot' = slot2 /\ UNCHANGED out
    /\ UNCHANGED <<loads, fails, waves, dropped>>

\* The executor's dispatch: the batch is pending with keys queued.
Dispatch ==
    /\ ~dropped /\ out = <<>> /\ queued /= {}
    /\ queued' = {} /\ waves' = waves + 1
    /\ UNCHANGED <<loads, fails, slot, polled, out, dropped>>

\* The request (and with it the batch future and its slots) is dropped.
Drop ==
    /\ ~dropped /\ out = <<>>
    /\ dropped' = TRUE
    /\ UNCHANGED <<loads, fails, slot, polled, queued, waves, out>>

Done == out /= <<>> \/ dropped
Finished == Done /\ UNCHANGED vars

Next == Poll \/ Dispatch \/ Drop \/ Finished
Spec == Init /\ [][Next]_vars /\ WF_vars(Poll) /\ WF_vars(Dispatch)

-----------------------------------------------------------------------------
TypeOK ==
    /\ slot \in [Idx -> {"pending", "ready", "taken"}]
    /\ queued \subseteq Idx /\ waves \in 0..N

\* Results come back in representation order, each its own (one lookup
\* failing fails only its own entity).
InOrder == out /= <<>> => \A i \in Idx : out[i] = Result(i)
\* Every first poll happens in one pass, so all keys of a batch share one
\* dispatch wave.
OneWave == waves <= 1
\* A complete batch has taken every slot.
CompleteTakesAll == out /= <<>> => \A i \in Idx : slot[i] = "taken"

Completes == <>Done

ProbeMixed == ~(out /= <<>> /\ fails[1] /\ ~fails[2] /\ loads[1] /\ ~loads[3])
ProbeWave == ~(out /= <<>> /\ waves = 1)
ProbeDroppedMidWave == ~(dropped /\ queued /= {})
ProbePartlyReady == ~(\E i, j \in Idx : slot[i] = "ready" /\ slot[j] = "pending")
=============================================================================
