-------------------------- MODULE BatchWaitersAsIs --------------------------
\* As-is model (before the fix) of one queued `Batch` (src/slot.rs) from the
\* moment it is the loader's pending batch until every future waiting on it is
\* finished, kept as evidence for the two bugs it finds.
\*
\* Three implicit machines meet here:
\*   - the batch's owner: LoaderState::pending_batch (queued), DispatchGuard
\*     with `armed = true` (in flight), `armed = false` (settled);
\*   - the batch's outcome: `fast_outcome` / `chunked` OnceLocks, the per-chunk
\*     OnceLocks, `has_waiters` and the `waiters` Vec under `state`;
\*   - each future's registration: `waiter_id: Option<NonZeroU32>` plus the
\*     Completed / Pending variant it lives in.
\*
\* The batch has two slots. When dispatched chunked, each slot is its own chunk
\* (max_batch_size = 1). Two futures wait on it:
\*   "one"  - LoadFuture on slot 1                     (slot.rs:335)
\*   "many" - LoadManyFuture, SingleIndexed, slots 1+2 (slot.rs:709, 874)
\* LoadManyOrderedFuture's SingleIndexed path (slot.rs:1101, 1228) has the
\* same registration code as "many" and is not modeled separately.
\*
\* Memory model: sequentially consistent. That is what the paired SeqCst fences
\* in mark_has_waiters / has_waiters_after_publish (slot.rs:124-135) buy.
\*
\* file:line references are to commit d5afd1d (before the fix).
\*
\* Rerun:  npx --yes tla@0.0.11 -continue crates/artemis-dataloader/spec/asis/BatchWaitersAsIs.tla
EXTENDS Naturals, FiniteSets

Futures == {"one", "many"}
Slots   == {1, 2}
Slot0   == 0                \* "no entry" in `waiters`
Outcomes == {"ok", "err"}   \* what BatchLoader::load can return per call

VARIABLES
    owner,     \* "queued" | "inflight" | "settled" | "aborted" | "dropped"
    mode,      \* "none" | "fast" | "chunked": which OnceLock was initialised
    fast,      \* fast_outcome: "none" | "ok" | "err" | "aborted"
    chunk,     \* per-slot chunk OnceLock: "none" | "ok" | "err" | "aborted"
    hw,        \* Batch::has_waiters
    waiters,   \* per future: slot of its entry in BatchInner::waiters, or 0
    lock,      \* holder of Batch::state: "none" | a future | "pub"
    dpc,       \* publishing step of the dispatch task: "idle" | "check" | "take"
    wr,        \* slots whose waiters the current publish wakes
    pc,        \* per future: "run" | "lockwait" | "locked" | "parked" | "done" | "dropped"
    wid,       \* per future: waiter_id.is_some()
    notified,  \* per future: its Waker was woken since its last poll began
    remaining, \* per future: slots it still needs
    result     \* per future: "none" | "ok" | "err" | "aborted"

vars == <<owner, mode, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
          notified, remaining, result>>

Init ==
    /\ owner = "queued"
    /\ mode = "none"
    /\ fast = "none"
    /\ chunk = [s \in Slots |-> "none"]
    /\ hw = FALSE
    /\ waiters = [f \in Futures |-> Slot0]
    /\ lock = "none"
    /\ dpc = "idle"
    /\ wr = {}
    /\ pc = [f \in Futures |-> "run"]
    /\ wid = [f \in Futures |-> FALSE]
    /\ notified = [f \in Futures |-> FALSE]
    /\ remaining = [f \in Futures |-> IF f = "one" THEN {1} ELSE Slots]
    /\ result = [f \in Futures |-> "none"]

\* Batch::try_read_fast (slot.rs:86) for one slot.
Readable(s) == fast # "none" \/ (mode = "chunked" /\ chunk[s] # "none")
OutcomeOf(s) == IF fast # "none" THEN fast ELSE chunk[s]
AllPublished == \A s \in Slots : Readable(s)
Min(S) == CHOOSE s \in S : \A t \in S : s <= t

---------------------------------------------------------------------------
\* ---- The dispatch task (loader.rs:757-841, 1513-1679) ----

\* dispatch(): takes pending_batch, arms the DispatchGuard (loader.rs:761-805).
Dispatch ==
    /\ owner = "queued"
    /\ owner' = "inflight"
    /\ UNCHANGED <<mode, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
                   notified, remaining, result>>

\* resolve_all_ok / resolve_all_err -> set_fast_outcome (slot.rs:137):
\* OnceLock::set, then the fence + has_waiters read happen in CheckHw.
PublishFast(o) ==
    /\ owner = "inflight" /\ mode = "none" /\ dpc = "idle"
    /\ mode' = "fast" /\ fast' = o
    /\ dpc' = "check" /\ wr' = Slots
    /\ UNCHANGED <<owner, chunk, hw, waiters, lock, pc, wid, notified, remaining, result>>

\* Batch::init_chunks (slot.rs:157), on the first Pending/Err chunk.
InitChunks ==
    /\ owner = "inflight" /\ mode = "none" /\ dpc = "idle"
    /\ mode' = "chunked"
    /\ UNCHANGED <<owner, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
                   notified, remaining, result>>

\* resolve_chunk_ok / resolve_chunk_err -> set_chunk_outcome (slot.rs:187).
PublishChunk(s, o) ==
    /\ owner = "inflight" /\ mode = "chunked" /\ chunk[s] = "none" /\ dpc = "idle"
    /\ chunk' = [chunk EXCEPT ![s] = o]
    /\ dpc' = "check" /\ wr' = {s}
    /\ UNCHANGED <<owner, mode, fast, hw, waiters, lock, pc, wid, notified, remaining, result>>

\* has_waiters_after_publish (slot.rs:132).
CheckHw ==
    /\ dpc = "check"
    /\ dpc' = IF hw THEN "take" ELSE "idle"
    /\ wr' = IF hw THEN wr ELSE {}
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, waiters, lock, pc, wid, notified, remaining, result>>

\* Lock, take (fast/abort) or extract_range_waiters (chunk), unlock, wake.
TakeWaiters ==
    /\ dpc = "take" /\ lock = "none"
    /\ waiters' = [f \in Futures |-> IF waiters[f] \in wr THEN Slot0 ELSE waiters[f]]
    /\ notified' = [f \in Futures |-> notified[f] \/ waiters[f] \in wr]
    /\ dpc' = "idle" /\ wr' = {}
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, pc, wid, remaining, result>>

\* dispatch() returns: `guard.armed = false` (loader.rs:839).
Settle ==
    /\ owner = "inflight" /\ dpc = "idle" /\ AllPublished
    /\ owner' = "settled"
    /\ UNCHANGED <<mode, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
                   notified, remaining, result>>

\* The dispatch future is dropped (or BatchLoader::load panics) while armed:
\* DispatchGuard::drop -> abort_unresolved (loader.rs:1857, slot.rs:216).
Cancel ==
    /\ owner = "inflight" /\ dpc = "idle" /\ ~AllPublished
    /\ owner' = "aborted"
    /\ IF mode = "chunked"
         THEN /\ chunk' = [s \in Slots |-> IF chunk[s] = "none" THEN "aborted" ELSE chunk[s]]
              /\ UNCHANGED <<mode, fast>>
         ELSE /\ mode' = "fast" /\ fast' = "aborted"
              /\ UNCHANGED chunk
    /\ dpc' = "check" /\ wr' = Slots
    /\ UNCHANGED <<hw, waiters, lock, pc, wid, notified, remaining, result>>

\* Every DataLoader clone is dropped while the batch is still queued
\* (request teardown, LoaderRegistry::register replacing a loader).
\* As-is: LoaderInner has no Drop impl; the Arc<Batch> held by pending_batch
\* is just released. Nothing publishes and nothing wakes.
LoaderDropped ==
    /\ owner = "queued"
    /\ owner' = "dropped"
    /\ UNCHANGED <<mode, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
                   notified, remaining, result>>

---------------------------------------------------------------------------
\* ---- The futures (slot.rs) ----

\* Completing a future, as written: LoadFuture sets inner = Completed
\* (slot.rs:350, 364); LoadManyFuture sets `*waiter_id = None` (slot.rs:884).
\* Neither removes a registered entry.
Complete(f, r) ==
    /\ pc' = [pc EXCEPT ![f] = "done"]
    /\ result' = [result EXCEPT ![f] = r]
    /\ wid' = [wid EXCEPT ![f] = FALSE]

\* What a poll sees for f, lock-free part. For "many" this is drain_ready
\* (slot.rs:721): resolved entries are removed, the first Err returns early.
Bad(f) == {s \in remaining[f] : Readable(s) /\ OutcomeOf(s) # "ok"}
Drained(f) == remaining[f] \ {s \in remaining[f] : Readable(s)}

\* Evaluate f's slots. Returns via Complete or leaves `pc` to the caller.
\* "one": try_read_fast (slot.rs:349/362). "many": fast_outcome first
\* (slot.rs:879/760), then drain_ready when chunked (slot.rs:746/766).
CanFinish(f) ==
    \/ fast # "none"
    \/ mode = "chunked" /\ (Bad(f) # {} \/ Drained(f) = {})
FinishResult(f) ==
    IF fast # "none" THEN fast
    ELSE IF Bad(f) # {} THEN OutcomeOf(Min(Bad(f)))
    ELSE "ok"

\* Start of poll(): the lock-free fast path.
PollFast(f) ==
    /\ pc[f] = "run"
    /\ notified' = [notified EXCEPT ![f] = FALSE]
    /\ IF CanFinish(f)
         THEN /\ Complete(f, FinishResult(f))
              /\ UNCHANGED <<remaining>>
         ELSE /\ pc' = [pc EXCEPT ![f] = "lockwait"]
              /\ remaining' = IF mode = "chunked"
                                THEN [remaining EXCEPT ![f] = Drained(f)]
                                ELSE remaining
              /\ UNCHANGED <<wid, result>>
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, waiters, lock, dpc, wr>>

\* `batch.state.lock()` then mark_has_waiters (slot.rs:354-360 / 754-758).
LockAndMark(f) ==
    /\ pc[f] = "lockwait" /\ lock = "none"
    /\ lock' = f /\ hw' = TRUE
    /\ pc' = [pc EXCEPT ![f] = "locked"]
    /\ UNCHANGED <<owner, mode, fast, chunk, waiters, dpc, wr, wid, notified, remaining, result>>

\* Re-check under the lock, then register_waiter (slot.rs:378) on the first
\* slot still missing, or finish. Releases the lock either way.
Recheck(f) ==
    /\ pc[f] = "locked"
    /\ lock' = "none"
    /\ IF CanFinish(f)
         THEN /\ Complete(f, FinishResult(f))
              /\ UNCHANGED <<waiters, remaining>>
         ELSE LET left == IF mode = "chunked" THEN Drained(f) ELSE remaining[f] IN
              /\ remaining' = [remaining EXCEPT ![f] = left]
              \* register_waiter: refresh the entry if it is still there,
              \* else push a new one; either way it now points at Min(left).
              /\ waiters' = [waiters EXCEPT ![f] = Min(left)]
              /\ wid' = [wid EXCEPT ![f] = TRUE]
              /\ pc' = [pc EXCEPT ![f] = "parked"]
              /\ UNCHANGED result
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, dpc, wr, notified>>

\* The executor polls a woken task again.
Unpark(f) ==
    /\ pc[f] = "parked" /\ notified[f]
    /\ pc' = [pc EXCEPT ![f] = "run"]
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, waiters, lock, dpc, wr, wid,
                   notified, remaining, result>>

\* A poll nobody asked for (join combinators poll every child).
SpuriousPoll(f) ==
    /\ pc[f] = "parked" /\ ~notified[f]
    /\ pc' = [pc EXCEPT ![f] = "run"]
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, waiters, lock, dpc, wr, wid,
                   notified, remaining, result>>

\* The caller drops a future it no longer wants, between polls.
\* Drop for LoadFuture / LoadManyFuture -> Batch::unregister (slot.rs:241,
\* 402, 537): skipped when fast_outcome is set, else lock + remove.
DropFuture(f) ==
    /\ pc[f] \in {"run", "parked"} /\ lock = "none"
    /\ pc' = [pc EXCEPT ![f] = "dropped"]
    /\ waiters' = IF wid[f] /\ fast = "none"
                    THEN [waiters EXCEPT ![f] = Slot0] ELSE waiters
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, dpc, wr, wid, notified, remaining, result>>

Finished(f) == pc[f] \in {"done", "dropped"}
Terminal ==
    /\ \A f \in Futures : Finished(f)
    /\ dpc = "idle"
    /\ owner \in {"settled", "aborted", "dropped"}

\* A finished state is allowed to stutter.
Done == Terminal /\ UNCHANGED vars

DispatchStep ==
    \/ Dispatch \/ InitChunks \/ Settle \/ CheckHw \/ TakeWaiters
    \/ \E o \in Outcomes : PublishFast(o) \/ \E s \in Slots : PublishChunk(s, o)

Next ==
    \/ DispatchStep \/ Cancel \/ LoaderDropped \/ Done
    \/ \E f \in Futures :
        PollFast(f) \/ LockAndMark(f) \/ Recheck(f) \/ Unpark(f)
        \/ SpuriousPoll(f) \/ DropFuture(f)

\* The world guarantees: the executor eventually dispatches a queued batch,
\* a loader call eventually returns, and a woken task is polled again.
\* It does not guarantee a cancel, a loader drop, a spurious poll or a
\* future drop.
Fairness ==
    \* Strong: TakeWaiters needs the mutex, which a future can keep re-taking
    \* (spurious polls); a real mutex is eventually acquired.
    /\ SF_vars(DispatchStep)
    /\ \A f \in Futures :
         WF_vars(PollFast(f) \/ LockAndMark(f) \/ Recheck(f) \/ Unpark(f))

Spec == Init /\ [][Next]_vars /\ Fairness

---------------------------------------------------------------------------
\* ---- Properties ----

TypeOK ==
    /\ owner \in {"queued", "inflight", "settled", "aborted", "dropped"}
    /\ mode \in {"none", "fast", "chunked"}
    /\ fast \in {"none", "ok", "err", "aborted"}
    /\ chunk \in [Slots -> {"none", "ok", "err", "aborted"}]
    /\ waiters \in [Futures -> Slots \cup {Slot0}]
    /\ lock \in Futures \cup {"none", "pub"}
    /\ pc \in [Futures -> {"run", "lockwait", "locked", "parked", "done", "dropped"}]

\* A future that has finished holds no entry in `waiters` for a slot that is
\* still unpublished: such an entry keeps the task's Waker alive (and wakes a
\* finished task later) until that chunk resolves. An entry on a published
\* slot is the publisher's to take.
NoWakerRetainedAfterFinish ==
    \A f \in Futures :
        Finished(f) /\ waiters[f] # Slot0 => Readable(waiters[f])

\* Never two outcomes for one slot.
OneOutcome == mode = "fast" => \A s \in Slots : chunk[s] = "none"

\* What a future returns is what was published for its slots.
ResultIsPublished ==
    /\ pc["one"] = "done" => Readable(1) /\ result["one"] = OutcomeOf(1)
    /\ pc["many"] = "done" =>
         IF result["many"] = "ok"
           THEN \A s \in Slots : Readable(s) /\ OutcomeOf(s) = "ok"
           ELSE \E s \in Slots : Readable(s) /\ OutcomeOf(s) = result["many"]

\* Every future eventually finishes: resolved, failed, aborted (panics on
\* poll, as for a cancelled dispatch) or dropped by its caller. A future that
\* hangs forever with no one left to wake it is the bug this rules out.
EveryFutureFinishes == \A f \in Futures : <>Finished(f)

\* ---- Probes (each must be reported violated: proves reachability) ----
ProbeParked          == \A f \in Futures : pc[f] # "parked"
ProbeManyReRegistered == ~(pc["many"] = "parked" /\ waiters["many"] = 2)
ProbeChunkedDone     == ~(mode = "chunked" /\ owner = "settled" /\ pc["many"] = "done")
ProbeFastDone        == ~(mode = "fast" /\ owner = "settled" /\ pc["one"] = "done")
ProbeAbortedSeen     == ~(result["one"] = "aborted")
ProbeEarlyErr        == ~(pc["many"] = "done" /\ result["many"] = "err" /\ ~AllPublished)
ProbeLoaderDropped   == owner # "dropped"
ProbeDroppedFuture   == \A f \in Futures : pc[f] # "dropped"
=============================================================================
