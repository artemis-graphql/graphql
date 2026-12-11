------------------------ MODULE BatchWaitersSharedParkAsIs ------------------------
\* As-is model (commit e747933, before the Part 1 panic-safety fix) of one
\* queued `Batch` (src/slot.rs) with shared deduplicated waiter entries
\* (`WaiterEntry { id, chunk_idx, count, waker }`) and park-time chunk
\* computation (`max_batch_size = 2`, so chunk != slot).
\*
\* Kept as evidence for the two unwind bugs in `Waiter::park` (slot.rs:639-658):
\*   1. BW-3 (`CountMatchesHolders`, `ParkedWaiterPresent`, `EveryFutureFinishes`):
\*      when re-parking on a shared entry (`count > 1`) with a new waker or chunk,
\*      `existing.count -= 1` runs BEFORE `insert_waiter` (slot.rs:653-657). If
\*      `insert_waiter` unwinds (`Waker::clone` panics or `alloc_id` overflows),
\*      the future still holds the old id whose count was already decremented.
\*      Its subsequent drop calls `unregister(old_id)` and decrements a second
\*      time, deleting the entry a sibling future still relies on so the sibling
\*      is never woken.
\*   2. `EntryChunkMatchesRegSlot`: when refreshing an unshared entry in place
\*      (`count == 1`), `existing.chunk_idx = chunk_idx` runs BEFORE
\*      `existing.waker.clone_from(waker)` (slot.rs:649-650). If `clone_from`
\*      unwinds, `existing.chunk_idx` was already overwritten to the new chunk
\*      while `SlotWaiter::slot` still holds the old slot.
\*
\* Batch layout: 3 slots across 2 chunks (`max_batch_size = 2`):
\*   slot 1 -> chunk 0
\*   slot 2 -> chunk 0
\*   slot 3 -> chunk 1
\* Two futures:
\*   "one"  - LoadFuture on slot 1 (chunk 0)
\*   "many" - LoadManyFuture on slots {2, 3} (chunk 0 then chunk 1)
\*
\* Rerun:
\*   npx --yes tla@0.0.15 -continue crates/artemis-dataloader/spec/asis/BatchWaitersSharedParkAsIs.tla
EXTENDS Naturals, FiniteSets

Futures  == {"one", "many"}
Slots    == {1, 2, 3}
Slot0    == 0
Chunks   == {0, 1}
Tasks    == {"t1", "t2"}
Ids      == {1, 2, 3}
NoId     == 0
Outcomes == {"ok", "err"}

NoEntry == [live |-> FALSE, chunk |-> 0, count |-> 0, task |-> "t1"]

ChunkOf(s) == IF s <= 2 THEN 0 ELSE 1

VARIABLES
    owner,     \* "queued" | "inflight" | "settled" | "aborted" | "dropped"
    mode,      \* "none" | "fast" | "chunked"
    fast,      \* "none" | "ok" | "err" | "aborted"
    chunk,     \* [c \in Chunks -> "none" | "ok" | "err" | "aborted"]
    hw,        \* Batch::has_waiters
    entries,   \* [id \in Ids -> [live, chunk, count, task]]
    lock,      \* "none" | f \in Futures | "pub"
    dpc,       \* "idle" | "check" | "take"
    wr,        \* subset of Chunks to wake
    pc,        \* [f \in Futures -> "run" | "lockwait" | "locked" | "parked" | "unwound" | "done" | "dropped"]
    wid,       \* [f \in Futures -> Ids \cup {NoId}]
    task,      \* [f \in Futures -> Tasks]
    notified,  \* [f \in Futures -> BOOLEAN]
    remaining, \* [f \in Futures -> SUBSET Slots]
    result,    \* [f \in Futures -> "none" | "ok" | "err" | "aborted"]
    regSlot    \* [f \in Futures -> Slots \cup {Slot0}]

vars == <<owner, mode, fast, chunk, hw, entries, lock, dpc, wr, pc, wid, task,
          notified, remaining, result, regSlot>>

Init ==
    /\ owner = "queued"
    /\ mode = "none"
    /\ fast = "none"
    /\ chunk = [c \in Chunks |-> "none"]
    /\ hw = FALSE
    /\ entries = [id \in Ids |-> NoEntry]
    /\ lock = "none"
    /\ dpc = "idle"
    /\ wr = {}
    /\ pc = [f \in Futures |-> "run"]
    /\ wid = [f \in Futures |-> NoId]
    /\ task = [f \in Futures |-> "t1"]
    /\ notified = [f \in Futures |-> FALSE]
    /\ remaining = [f \in Futures |-> IF f = "one" THEN {1} ELSE {2, 3}]
    /\ result = [f \in Futures |-> "none"]
    /\ regSlot = [f \in Futures |-> Slot0]

ReadableChunk(c) == fast # "none" \/ (mode = "chunked" /\ chunk[c] # "none")
Readable(s)      == ReadableChunk(ChunkOf(s))
OutcomeOf(s)     == IF fast # "none" THEN fast ELSE chunk[ChunkOf(s)]
AllPublished     == \A c \in Chunks : ReadableChunk(c)
Min(S)           == CHOOSE x \in S : \A y \in S : x <= y

ActiveIds        == {id \in Ids : entries[id].live}
UsedIds          == ActiveIds \cup {wid[f] : f \in Futures}
FreeIds          == Ids \ UsedIds
AllocId          == Min(FreeIds)
MatchIds(c, t)   == {id \in ActiveIds : entries[id].chunk = c /\ entries[id].task = t}

DecEntry(ents, id) ==
    IF id = NoId \/ ~ents[id].live THEN ents
    ELSE IF ents[id].count <= 1 THEN [ents EXCEPT ![id] = NoEntry]
    ELSE [ents EXCEPT ![id].count = ents[id].count - 1]

\* ---- The explicit machines (src/lifecycle.rs) ----

BatchNext(p, e) ==
    CASE p = "Queued"   /\ e = "Dispatch"           -> "InFlight"
      [] p = "Queued"   /\ e = "LoaderDropped"      -> "Settled"
      [] p = "Queued"                               -> "Queued"
      [] p = "InFlight" /\ e \in {"Settle", "Cancel"} -> "Settled"
      [] p = "InFlight"                             -> "InFlight"
      [] p = "Settled"                              -> "Settled"
BatchFx(p, e) ==
    IF (p = "Queued" /\ e = "LoaderDropped") \/ (p = "InFlight" /\ e = "Cancel")
      THEN "Abort" ELSE "Nothing"

WaiterNext(p, e) == IF e = "Park" THEN "Registered" ELSE "Unregistered"
WaiterFx(p, e) ==
    CASE e = "Park"                                    -> "Register"
      [] p = "Registered" /\ e \in {"Finish", "Drop"}   -> "Unregister"
      [] p = "RegisteredOnPublished" /\ e = "Drop"      -> "Unregister"
      [] OTHER                                         -> "Nothing"

WaiterPhase(f) ==
    IF wid[f] = NoId THEN "Unregistered"
    ELSE IF Readable(regSlot[f]) THEN "RegisteredOnPublished"
    ELSE "Registered"

OwnerPhase ==
    CASE owner = "queued"   -> "Queued"
      [] owner = "inflight" -> "InFlight"
      [] OTHER              -> "Settled"

---------------------------------------------------------------------------
\* ---- The dispatch task ----

Dispatch ==
    /\ owner = "queued"
    /\ BatchNext(OwnerPhase, "Dispatch") = "InFlight"
    /\ owner' = "inflight"
    /\ UNCHANGED <<mode, fast, chunk, hw, entries, lock, dpc, wr, pc, wid, task,
                   notified, remaining, result, regSlot>>

PublishFast(o) ==
    /\ owner = "inflight" /\ mode = "none" /\ dpc = "idle"
    /\ mode' = "fast" /\ fast' = o
    /\ dpc' = "check" /\ wr' = Chunks
    /\ UNCHANGED <<owner, chunk, hw, entries, lock, pc, wid, task, notified, remaining, result, regSlot>>

InitChunks ==
    /\ owner = "inflight" /\ mode = "none" /\ dpc = "idle"
    /\ mode' = "chunked"
    /\ UNCHANGED <<owner, fast, chunk, hw, entries, lock, dpc, wr, pc, wid, task,
                   notified, remaining, result, regSlot>>

PublishChunk(c, o) ==
    /\ owner = "inflight" /\ mode = "chunked" /\ chunk[c] = "none" /\ dpc = "idle"
    /\ chunk' = [chunk EXCEPT ![c] = o]
    /\ dpc' = "check" /\ wr' = {c}
    /\ UNCHANGED <<owner, mode, fast, hw, entries, lock, pc, wid, task, notified, remaining, result, regSlot>>

CheckHw ==
    /\ dpc = "check"
    /\ dpc' = IF hw THEN "take" ELSE "idle"
    /\ wr' = IF hw THEN wr ELSE {}
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, entries, lock, pc, wid, task,
                   notified, remaining, result, regSlot>>

Finished(f) == pc[f] \in {"done", "dropped"}

TakeWaiters ==
    /\ dpc = "take" /\ lock = "none"
    /\ LET taken == {id \in ActiveIds : entries[id].chunk \in wr}
           wokenTasks == {entries[id].task : id \in taken}
       IN /\ entries' = [id \in Ids |-> IF id \in taken THEN NoEntry ELSE entries[id]]
          /\ notified' = [f \in Futures |->
                            IF Finished(f) THEN FALSE
                            ELSE notified[f] \/ task[f] \in wokenTasks]
    /\ dpc' = "idle" /\ wr' = {}
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, pc, wid, task, remaining, result, regSlot>>

Settle ==
    /\ owner = "inflight" /\ dpc = "idle" /\ AllPublished
    /\ BatchNext(OwnerPhase, "Settle") = "Settled"
    /\ BatchFx(OwnerPhase, "Settle") = "Nothing"
    /\ owner' = "settled"
    /\ UNCHANGED <<mode, fast, chunk, hw, entries, lock, dpc, wr, pc, wid, task,
                   notified, remaining, result, regSlot>>

Abort ==
    /\ IF mode = "chunked"
         THEN /\ chunk' = [c \in Chunks |-> IF chunk[c] = "none" THEN "aborted" ELSE chunk[c]]
              /\ UNCHANGED <<mode, fast>>
         ELSE /\ mode' = "fast" /\ fast' = "aborted"
              /\ UNCHANGED chunk
    /\ dpc' = "check" /\ wr' = Chunks

Cancel ==
    /\ owner = "inflight" /\ dpc = "idle" /\ ~AllPublished
    /\ BatchNext(OwnerPhase, "Cancel") = "Settled"
    /\ owner' = "aborted"
    /\ IF BatchFx(OwnerPhase, "Cancel") = "Abort"
         THEN Abort
         ELSE UNCHANGED <<mode, fast, chunk, dpc, wr>>
    /\ UNCHANGED <<hw, entries, lock, pc, wid, task, notified, remaining, result, regSlot>>

LoaderDropped ==
    /\ owner = "queued"
    /\ BatchNext(OwnerPhase, "LoaderDropped") = "Settled"
    /\ owner' = "dropped"
    /\ IF BatchFx(OwnerPhase, "LoaderDropped") = "Abort"
         THEN Abort
         ELSE UNCHANGED <<mode, fast, chunk, dpc, wr>>
    /\ UNCHANGED <<hw, entries, lock, pc, wid, task, notified, remaining, result, regSlot>>

---------------------------------------------------------------------------
\* ---- The futures (src/slot.rs as-is at e747933) ----

NeedsLock(f, ev) == WaiterFx(WaiterPhase(f), ev) = "Unregister" /\ fast = "none"

SettleWaiter(f, ev) ==
    /\ wid' = [wid EXCEPT ![f] = NoId]
    /\ IF NeedsLock(f, ev)
         THEN entries' = DecEntry(entries, wid[f])
         ELSE UNCHANGED entries

Complete(f, r) ==
    /\ pc' = [pc EXCEPT ![f] = "done"]
    /\ result' = [result EXCEPT ![f] = r]
    /\ task' = [task EXCEPT ![f] = "t1"]
    /\ SettleWaiter(f, "Finish")

Bad(f)     == {s \in remaining[f] : Readable(s) /\ OutcomeOf(s) # "ok"}
Drained(f) == remaining[f] \ {s \in remaining[f] : Readable(s)}

CanFinish(f) ==
    \/ fast # "none"
    \/ mode = "chunked" /\ (Bad(f) # {} \/ Drained(f) = {})

FinishResult(f) ==
    IF fast # "none" THEN fast
    ELSE IF Bad(f) # {} THEN OutcomeOf(Min(Bad(f)))
    ELSE "ok"

\* Poll starts on task t (executor may migrate future between tasks between polls).
PollFast(f, t) ==
    /\ pc[f] = "run"
    /\ notified' = [notified EXCEPT ![f] = FALSE]
    /\ IF CanFinish(f)
         THEN /\ t = "t1"
              /\ ~NeedsLock(f, "Finish") \/ lock = "none"
              /\ Complete(f, FinishResult(f))
              /\ UNCHANGED <<remaining, regSlot>>
         ELSE /\ pc' = [pc EXCEPT ![f] = "lockwait"]
              /\ task' = [task EXCEPT ![f] = t]
              /\ remaining' = IF mode = "chunked"
                                THEN [remaining EXCEPT ![f] = Drained(f)]
                                ELSE remaining
              /\ UNCHANGED <<wid, result, entries, regSlot>>
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, dpc, wr>>

\* batch.state.lock() then mark_has_waiters_locked (slot.rs:266-271).
LockAndMark(f) ==
    /\ pc[f] = "lockwait" /\ lock = "none"
    /\ lock' = f /\ hw' = TRUE
    /\ pc' = [pc EXCEPT ![f] = "locked"]
    /\ UNCHANGED <<owner, mode, fast, chunk, entries, dpc, wr, wid, task,
                   notified, remaining, result, regSlot>>

\* Normal (non-unwinding) Waiter::park inside Recheck(f).
Recheck(f) ==
    /\ pc[f] = "locked"
    /\ lock' = "none"
    /\ IF CanFinish(f)
         THEN /\ Complete(f, FinishResult(f))
              /\ UNCHANGED <<remaining, regSlot>>
         ELSE LET left == IF mode = "chunked" THEN Drained(f) ELSE remaining[f]
                  slot == Min(left)
                  c    == ChunkOf(slot)
                  t    == task[f]
                  cur  == wid[f]
              IN /\ remaining' = [remaining EXCEPT ![f] = left]
                 /\ WaiterFx(WaiterPhase(f), "Park") = "Register"
                 /\ WaiterNext(WaiterPhase(f), "Park") = "Registered"
                 /\ regSlot' = [regSlot EXCEPT ![f] = slot]
                 /\ pc' = [pc EXCEPT ![f] = "parked"]
                 /\ UNCHANGED <<result, task>>
                 /\ IF cur # NoId /\ entries[cur].live /\ entries[cur].chunk = c /\ entries[cur].task = t
                      THEN /\ UNCHANGED <<entries, wid>>
                    ELSE IF cur # NoId /\ entries[cur].live /\ entries[cur].count = 1
                      THEN /\ entries' = [entries EXCEPT ![cur].chunk = c, ![cur].task = t]
                           /\ UNCHANGED wid
                    ELSE LET dec == IF cur # NoId /\ entries[cur].live
                                      THEN DecEntry(entries, cur)
                                      ELSE entries
                             matches == {id \in Ids : dec[id].live /\ dec[id].chunk = c /\ dec[id].task = t}
                         IN IF matches # {}
                              THEN LET mid == Min(matches)
                                   IN /\ entries' = [dec EXCEPT ![mid].count = dec[mid].count + 1]
                                      /\ wid' = [wid EXCEPT ![f] = mid]
                              ELSE LET nid == AllocId
                                   IN /\ FreeIds # {}
                                      /\ entries' = [dec EXCEPT ![nid] = [live |-> TRUE, chunk |-> c, count |-> 1, task |-> t]]
                                      /\ wid' = [wid EXCEPT ![f] = nid]
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, dpc, wr, notified>>

\* Environment action: Waker::clone or alloc_id unwinds inside Waiter::park
\* (slot.rs:648-657 as-is at e747933).
ParkUnwind(f) ==
    /\ pc[f] = "locked"
    /\ ~CanFinish(f)
    /\ LET left == IF mode = "chunked" THEN Drained(f) ELSE remaining[f]
           slot == Min(left)
           c    == ChunkOf(slot)
           t    == task[f]
           cur  == wid[f]
       IN /\ lock' = "none"
          /\ remaining' = [remaining EXCEPT ![f] = left]
          /\ pc' = [pc EXCEPT ![f] = "unwound"]
          /\ UNCHANGED <<wid, regSlot, result, task>>
          /\ IF cur # NoId /\ entries[cur].live /\ entries[cur].chunk = c /\ entries[cur].task = t
               THEN FALSE \* early return, cannot unwind
             ELSE IF cur # NoId /\ entries[cur].live /\ entries[cur].count = 1
               THEN \* slot.rs:649-650: chunk_idx overwritten BEFORE clone_from unwinds!
                    /\ entries[cur].task # t
                    /\ entries' = [entries EXCEPT ![cur].chunk = c]
             ELSE IF cur # NoId /\ entries[cur].live /\ entries[cur].count > 1
               THEN \* slot.rs:653-656: existing.count -= 1 BEFORE insert_waiter unwinds!
                    /\ MatchIds(c, t) = {}
                    /\ entries' = DecEntry(entries, cur)
             ELSE \* unregistered or stale id: insert_waiter allocates & unwinds
                  /\ MatchIds(c, t) = {}
                  /\ UNCHANGED entries
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, dpc, wr, notified>>

Unpark(f) ==
    /\ pc[f] = "parked" /\ notified[f]
    /\ pc' = [pc EXCEPT ![f] = "run"]
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, entries, lock, dpc, wr, wid, task,
                   notified, remaining, result, regSlot>>

SpuriousPoll(f) ==
    /\ pc[f] = "parked" /\ ~notified[f]
    /\ pc' = [pc EXCEPT ![f] = "run"]
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, entries, lock, dpc, wr, wid, task,
                   notified, remaining, result, regSlot>>

DropFuture(f) ==
    /\ pc[f] \in {"run", "parked"} /\ lock = "none"
    /\ pc' = [pc EXCEPT ![f] = "dropped"]
    /\ task' = [task EXCEPT ![f] = "t1"]
    /\ notified' = [notified EXCEPT ![f] = FALSE]
    /\ SettleWaiter(f, "Drop")
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, dpc, wr, remaining, result, regSlot>>

\* Stack unwinding after ParkUnwind drops the future and runs Waiter::settle(Drop).
DropUnwound(f) ==
    /\ pc[f] = "unwound" /\ lock = "none"
    /\ pc' = [pc EXCEPT ![f] = "dropped"]
    /\ task' = [task EXCEPT ![f] = "t1"]
    /\ notified' = [notified EXCEPT ![f] = FALSE]
    /\ SettleWaiter(f, "Drop")
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, dpc, wr, remaining, result, regSlot>>

Terminal ==
    /\ \A f \in Futures : Finished(f)
    /\ dpc = "idle"
    /\ owner \in {"settled", "aborted", "dropped"}

Done == Terminal /\ UNCHANGED vars

DispatchStep ==
    \/ Dispatch \/ InitChunks \/ Settle \/ CheckHw \/ TakeWaiters
    \/ \E o \in Outcomes : PublishFast(o) \/ \E c \in Chunks : PublishChunk(c, o)

Next ==
    \/ DispatchStep \/ Cancel \/ LoaderDropped \/ Done
    \/ \E f \in Futures :
        (\E t \in Tasks : PollFast(f, t))
        \/ LockAndMark(f) \/ Recheck(f) \/ ParkUnwind(f)
        \/ Unpark(f) \/ SpuriousPoll(f) \/ DropFuture(f) \/ DropUnwound(f)

Fairness ==
    /\ SF_vars(DispatchStep)
    /\ \A f \in Futures :
         WF_vars((\E t \in Tasks : PollFast(f, t)) \/ LockAndMark(f) \/ Recheck(f) \/ Unpark(f) \/ DropUnwound(f))

Spec == Init /\ [][Next]_vars /\ Fairness

---------------------------------------------------------------------------
\* ---- Properties ----

TypeOK ==
    /\ owner \in {"queued", "inflight", "settled", "aborted", "dropped"}
    /\ mode \in {"none", "fast", "chunked"}
    /\ fast \in {"none", "ok", "err", "aborted"}
    /\ chunk \in [Chunks -> {"none", "ok", "err", "aborted"}]
    /\ lock \in Futures \cup {"none", "pub"}
    /\ pc \in [Futures -> {"run", "lockwait", "locked", "parked", "unwound", "done", "dropped"}]
    /\ wid \in [Futures -> Ids \cup {NoId}]
    /\ task \in [Futures -> Tasks]

LiveHolders(id) == {f \in Futures : ~Finished(f) /\ wid[f] = id}

CountMatchesHolders ==
    \A id \in ActiveIds :
        /\ entries[id].count >= 1
        /\ IF ~ReadableChunk(entries[id].chunk)
             THEN entries[id].count = Cardinality(LiveHolders(id))
             ELSE entries[id].count >= Cardinality(LiveHolders(id))

EntryChunkMatchesRegSlot ==
    \A f \in Futures :
        (~Finished(f) /\ wid[f] \in ActiveIds) =>
            entries[wid[f]].chunk = ChunkOf(regSlot[f])

NoWakerRetainedAfterFinish ==
    \A id \in ActiveIds :
        ~ReadableChunk(entries[id].chunk) => LiveHolders(id) # {}

ParkedWaiterPresent ==
    \A f \in Futures :
        (pc[f] = "parked" /\ ~Readable(regSlot[f])) =>
            /\ wid[f] \in ActiveIds
            /\ entries[wid[f]].chunk = ChunkOf(regSlot[f])
            /\ entries[wid[f]].task = task[f]

FinishedIsUnregistered == \A f \in Futures : Finished(f) => wid[f] = NoId

OneOutcome == mode = "fast" => \A c \in Chunks : chunk[c] = "none"

EveryFutureFinishes == \A f \in Futures : <>Finished(f)
=============================================================================
