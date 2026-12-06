----------------------------- MODULE BatchWaiters ----------------------------
\* Model of one queued `Batch` (src/slot.rs) from the moment it is the loader's
\* pending batch until every future waiting on it is finished, with the two
\* explicit machines from src/lifecycle.rs that govern it:
\*   - BatchNext / BatchFx: `batch_transition`, the batch owner's lifecycle
\*     (pending_batch -> DispatchGuard in flight -> settled), applied by
\*     `dispatch()`, `DispatchGuard::drop` and `LoaderInner::drop`;
\*   - WaiterNext / WaiterFx: `waiter_transition`, one future's entry in the
\*     batch's waiter list, applied by `Waiter::park` / `Waiter::settle`.
\* Unit tests in src/lifecycle.rs pin both Rust functions to these tables on
\* every pair. Everything else is the environment: the dispatch task
\* publishing outcomes (single or chunked, ok / err), cancellation, the loader
\* being dropped, futures polled, woken, spuriously polled and dropped.
\*
\* The batch has two slots. When dispatched chunked, each slot is its own chunk
\* (max_batch_size = 1). Two futures wait on it:
\*   "one"  - LoadFuture on slot 1
\*   "many" - LoadManyFuture, SingleIndexed, slots 1+2 (LoadManyOrderedFuture's
\*            SingleIndexed path uses the same Waiter calls)
\*
\* Memory model: sequentially consistent. That is what the paired SeqCst fences
\* in mark_has_waiters / has_waiters_after_publish buy.
\* The as-is model is asis/BatchWaitersAsIs.tla.
\*
\* Rerun:  npx --yes tla@0.0.11 -continue crates/artemis-dataloader/spec/BatchWaiters.tla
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
    result,    \* per future: "none" | "ok" | "err" | "aborted"
    regSlot    \* per future: the slot it last parked on (LoadFuture: its own slot;
               \* multi-key futures: SlotWaiter::slot). Meaningful when wid.

vars == <<owner, mode, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
          notified, remaining, result, regSlot>>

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
    /\ regSlot = [f \in Futures |-> Slot0]

\* Batch::try_read_fast (slot.rs:86) for one slot.
Readable(s) == fast # "none" \/ (mode = "chunked" /\ chunk[s] # "none")
OutcomeOf(s) == IF fast # "none" THEN fast ELSE chunk[s]
AllPublished == \A s \in Slots : Readable(s)
Min(S) == CHOOSE s \in S : \A t \in S : s <= t

\* ---- The explicit machines (src/lifecycle.rs) ----

\* batch_transition(phase, event): next phase and effect.
BatchNext(p, e) ==
    CASE p = "Queued"   /\ e = "Dispatch"      -> "InFlight"
      [] p = "Queued"   /\ e = "LoaderDropped" -> "Settled"
      [] p = "Queued"                          -> "Queued"
      [] p = "InFlight" /\ e \in {"Settle", "Cancel"} -> "Settled"
      [] p = "InFlight"                        -> "InFlight"
      [] p = "Settled"                         -> "Settled"
BatchFx(p, e) ==
    IF (p = "Queued" /\ e = "LoaderDropped") \/ (p = "InFlight" /\ e = "Cancel")
      THEN "Abort" ELSE "Nothing"

\* waiter_transition(phase, event): next phase and effect.
WaiterNext(p, e) == IF e = "Park" THEN "Registered" ELSE "Unregistered"
WaiterFx(p, e) ==
    CASE e = "Park"                                    -> "Register"
      [] p = "Registered" /\ e \in {"Finish", "Drop"}   -> "Unregister"
      [] p = "RegisteredOnPublished" /\ e = "Drop"      -> "Unregister"
      [] OTHER                                         -> "Nothing"

\* Waiter::phase(batch, slot): derived from the registration and whether the
\* slot it parked on is published (Batch::is_published, lock-free).
WaiterPhase(f) ==
    IF ~wid[f] THEN "Unregistered"
    ELSE IF Readable(regSlot[f]) THEN "RegisteredOnPublished"
    ELSE "Registered"

\* The owner phase the explicit machine tracks, derived from `owner`.
OwnerPhase ==
    CASE owner = "queued"   -> "Queued"
      [] owner = "inflight" -> "InFlight"
      [] OTHER              -> "Settled"

---------------------------------------------------------------------------
\* ---- The dispatch task (loader.rs:757-841, 1513-1679) ----

\* dispatch(): takes pending_batch, arms the DispatchGuard (loader.rs:761-805).
Dispatch ==
    /\ owner = "queued"
    /\ BatchNext(OwnerPhase, "Dispatch") = "InFlight"
    /\ owner' = "inflight"
    /\ UNCHANGED <<mode, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
                   notified, remaining, result, regSlot>>

\* resolve_all_ok / resolve_all_err -> set_fast_outcome (slot.rs:137):
\* OnceLock::set, then the fence + has_waiters read happen in CheckHw.
PublishFast(o) ==
    /\ owner = "inflight" /\ mode = "none" /\ dpc = "idle"
    /\ mode' = "fast" /\ fast' = o
    /\ dpc' = "check" /\ wr' = Slots
    /\ UNCHANGED <<owner, chunk, hw, waiters, lock, pc, wid, notified, remaining, result, regSlot>>

\* Batch::init_chunks (slot.rs:157), on the first Pending/Err chunk.
InitChunks ==
    /\ owner = "inflight" /\ mode = "none" /\ dpc = "idle"
    /\ mode' = "chunked"
    /\ UNCHANGED <<owner, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
                   notified, remaining, result, regSlot>>

\* resolve_chunk_ok / resolve_chunk_err -> set_chunk_outcome (slot.rs:187).
PublishChunk(s, o) ==
    /\ owner = "inflight" /\ mode = "chunked" /\ chunk[s] = "none" /\ dpc = "idle"
    /\ chunk' = [chunk EXCEPT ![s] = o]
    /\ dpc' = "check" /\ wr' = {s}
    /\ UNCHANGED <<owner, mode, fast, hw, waiters, lock, pc, wid, notified, remaining, result, regSlot>>

\* has_waiters_after_publish (slot.rs:132).
CheckHw ==
    /\ dpc = "check"
    /\ dpc' = IF hw THEN "take" ELSE "idle"
    /\ wr' = IF hw THEN wr ELSE {}
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, waiters, lock, pc, wid, notified, remaining, result, regSlot>>

\* Lock, take (fast/abort) or extract_range_waiters (chunk), unlock, wake.
TakeWaiters ==
    /\ dpc = "take" /\ lock = "none"
    /\ waiters' = [f \in Futures |-> IF waiters[f] \in wr THEN Slot0 ELSE waiters[f]]
    /\ notified' = [f \in Futures |-> notified[f] \/ waiters[f] \in wr]
    /\ dpc' = "idle" /\ wr' = {}
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, pc, wid, remaining, result, regSlot>>

\* dispatch() returns: `guard.armed = false` (loader.rs:839).
Settle ==
    /\ owner = "inflight" /\ dpc = "idle" /\ AllPublished
    /\ BatchNext(OwnerPhase, "Settle") = "Settled"
    /\ BatchFx(OwnerPhase, "Settle") = "Nothing"
    /\ owner' = "settled"
    /\ UNCHANGED <<mode, fast, chunk, hw, waiters, lock, dpc, wr, pc, wid,
                   notified, remaining, result, regSlot>>

\* Batch::abort_unresolved (slot.rs): unresolved chunks, or the whole batch,
\* get the Aborted outcome; then every waiter is woken.
Abort ==
    /\ IF mode = "chunked"
         THEN /\ chunk' = [s \in Slots |-> IF chunk[s] = "none" THEN "aborted" ELSE chunk[s]]
              /\ UNCHANGED <<mode, fast>>
         ELSE /\ mode' = "fast" /\ fast' = "aborted"
              /\ UNCHANGED <<chunk, regSlot>>
    /\ dpc' = "check" /\ wr' = Slots

\* The dispatch future is dropped (or BatchLoader::load panics) while in
\* flight: DispatchGuard::drop applies batch_transition(InFlight, Cancel).
Cancel ==
    /\ owner = "inflight" /\ dpc = "idle" /\ ~AllPublished
    /\ BatchNext(OwnerPhase, "Cancel") = "Settled"
    /\ owner' = "aborted"
    /\ IF BatchFx(OwnerPhase, "Cancel") = "Abort"
         THEN Abort
         ELSE UNCHANGED <<mode, fast, chunk, dpc, wr>>
    /\ UNCHANGED <<hw, waiters, lock, pc, wid, notified, remaining, result, regSlot>>

\* Every DataLoader clone is dropped while the batch is still queued
\* (request teardown, LoaderRegistry::register replacing a loader):
\* LoaderInner::drop applies batch_transition(Queued, LoaderDropped).
LoaderDropped ==
    /\ owner = "queued"
    /\ BatchNext(OwnerPhase, "LoaderDropped") = "Settled"
    /\ owner' = "dropped"
    /\ IF BatchFx(OwnerPhase, "LoaderDropped") = "Abort"
         THEN Abort
         ELSE UNCHANGED <<mode, fast, chunk, dpc, wr>>
    /\ UNCHANGED <<hw, waiters, lock, pc, wid, notified, remaining, result, regSlot>>

---------------------------------------------------------------------------
\* ---- The futures (slot.rs) ----

\* Waiter::settle(ev). Unregister is Batch::unregister: a lock-free no-op
\* once fast_outcome is set, else one critical section on the batch mutex.
NeedsLock(f, ev) == WaiterFx(WaiterPhase(f), ev) = "Unregister" /\ fast = "none"
SettleWaiter(f, ev) ==
    /\ wid' = [wid EXCEPT ![f] = FALSE]
    /\ IF NeedsLock(f, ev)
         THEN waiters' = [waiters EXCEPT ![f] = Slot0]
         ELSE UNCHANGED <<waiters, regSlot>>

\* Ready: LoadFuture sets inner = Completed, the multi-key futures go to
\* Empty / Completed; each first calls Waiter::settle(Finish) with no lock held.
Complete(f, r) ==
    /\ pc' = [pc EXCEPT ![f] = "done"]
    /\ result' = [result EXCEPT ![f] = r]
    /\ SettleWaiter(f, "Finish")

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
         THEN /\ ~NeedsLock(f, "Finish") \/ lock = "none"
              /\ Complete(f, FinishResult(f))
              /\ UNCHANGED <<remaining, regSlot>>
         ELSE /\ pc' = [pc EXCEPT ![f] = "lockwait"]
              /\ remaining' = IF mode = "chunked"
                                THEN [remaining EXCEPT ![f] = Drained(f)]
                                ELSE remaining
              /\ UNCHANGED <<wid, result, waiters>>
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, dpc, wr, regSlot>>

\* `batch.state.lock()` then mark_has_waiters (slot.rs:354-360 / 754-758).
LockAndMark(f) ==
    /\ pc[f] = "lockwait" /\ lock = "none"
    /\ lock' = f /\ hw' = TRUE
    /\ pc' = [pc EXCEPT ![f] = "locked"]
    /\ UNCHANGED <<owner, mode, fast, chunk, waiters, dpc, wr, wid, notified, remaining, result, regSlot>>

\* Re-check under the lock, then register_waiter (slot.rs:378) on the first
\* slot still missing, or finish. Releases the lock either way.
Recheck(f) ==
    /\ pc[f] = "locked"
    /\ lock' = "none"
    /\ IF CanFinish(f)
         THEN /\ Complete(f, FinishResult(f))
              /\ UNCHANGED <<remaining, regSlot>>
         ELSE LET left == IF mode = "chunked" THEN Drained(f) ELSE remaining[f] IN
              /\ remaining' = [remaining EXCEPT ![f] = left]
              \* Waiter::park: refresh the entry if it is still there, else
              \* push a new one; either way it now points at Min(left).
              /\ WaiterFx(WaiterPhase(f), "Park") = "Register"
              /\ WaiterNext(WaiterPhase(f), "Park") = "Registered"
              /\ waiters' = [waiters EXCEPT ![f] = Min(left)]
              /\ regSlot' = [regSlot EXCEPT ![f] = Min(left)]
              /\ wid' = [wid EXCEPT ![f] = TRUE]
              /\ pc' = [pc EXCEPT ![f] = "parked"]
              /\ UNCHANGED result
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, dpc, wr, notified>>

\* The executor polls a woken task again.
Unpark(f) ==
    /\ pc[f] = "parked" /\ notified[f]
    /\ pc' = [pc EXCEPT ![f] = "run"]
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, waiters, lock, dpc, wr, wid,
                   notified, remaining, result, regSlot>>

\* A poll nobody asked for (join combinators poll every child).
SpuriousPoll(f) ==
    /\ pc[f] = "parked" /\ ~notified[f]
    /\ pc' = [pc EXCEPT ![f] = "run"]
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, waiters, lock, dpc, wr, wid,
                   notified, remaining, result, regSlot>>

\* The caller drops a future it no longer wants, between polls:
\* Waiter::settle(Drop).
DropFuture(f) ==
    /\ pc[f] \in {"run", "parked"} /\ lock = "none"
    /\ pc' = [pc EXCEPT ![f] = "dropped"]
    /\ SettleWaiter(f, "Drop")
    /\ UNCHANGED <<owner, mode, fast, chunk, hw, lock, dpc, wr, notified, remaining, result, regSlot>>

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

\* A finished future owns no registration (Waiter::Unregistered).
FinishedIsUnregistered == \A f \in Futures : Finished(f) => ~wid[f]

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
\* BW-1 scenario: a parked load sees the abort after its loader is dropped.
ProbeDroppedLoaderAbortsWaiter == ~(owner = "dropped" /\ result["one"] = "aborted")
\* BW-2 scenario: "many" finished while registered on an unpublished slot.
ProbeFinishedOffUnpublished ==
    ~(pc["many"] = "done" /\ regSlot["many"] # Slot0 /\ ~Readable(regSlot["many"]))
ProbeDroppedFuture   == \A f \in Futures : pc[f] # "dropped"
=============================================================================
