-------------------- MODULE StreamBatchHandoffAsIs --------------------
\* As-is model of `run_stream_batch_instrumented` handoff across
\* `run_execute_chain` `.await` in `crates/artemis-core/src/incremental/exec.rs`
\* (lines 1569-1632).
\*
\* State variables mirror the two separate `Mutex<Option<_>>` slots as written:
\*   - `recordIn`:  "Some" | "None"    (`exec.rs:1578`, starts "Some")
\*   - `outSlot`:   "None" | "More" | "Exhausted" | "Failed" (`exec.rs:1580`, starts "None")
\*   - `outRecords`: BOOLEAN           (whether `done.records` is non-empty in `out_slot`)
\*
\* Environment models every path through `run_execute_chain` (`instrumentation.rs:2654-2719`)
\* and `NextExecute::run` (`instrumentation.rs:1782-1838`):
\*   - `wrap_execute` returns `ExecuteControl::Continue` (runs base body directly)
\*   - `wrap_execute` returns `ExecuteControl::Respond` (short-circuits before calling `next`)
\*   - `wrap_execute` returns `ExecuteControl::Future` that:
\*       * short-circuits without calling `next.run(ctx)`, OR
\*       * calls `next.run(ctx)` and drops the inner future before polling it, OR
\*       * polls `next.run(ctx)` past `record_in.take()` (`exec.rs:1591`) into
\*         `run_stream_batch_body(unit, rec).await` (`exec.rs:1593`), where the body
\*         suspends (async `ItemStream` OR async child resolver on `Sync`/`SyncScoped`/`Async`),
\*         and then cancels/drops the inner future (or catches an unwind) and returns
\*         a fallback `ExecutionResponse`, OR
\*       * polls `next.run(ctx)` to completion (`exec.rs:1594-1597`), optionally
\*         suspends in post-processing, and returns `ExecutionResponse`.
\*   - Outer `run_stream_batch_instrumented` future may be dropped at any `.await`
\*     point (consumer drops response stream or publisher cancels the task).
\*
\* Ghost ownership variable `recordOwner` tracks the single `StreamRecord`
\* (and its `StreamSource` / `ItemStream`):
\*   "SlotIn" | "Body" | "SlotOut" | "Publisher" | "Dropped"
EXTENDS FiniteSets

SourceKinds == {"Empty", "Sync", "SyncScoped", "Async"}

\* Whether `run_stream_batch_body` can suspend at `.await` before finishing:
\*   - `Async` can suspend on `next_item(&mut stream).await` (`exec.rs:1644`) or
\*     async child resolvers (`exec.rs:1690-1767`).
\*   - `Sync` and `SyncScoped` can suspend on async child resolvers (`exec.rs:1690-1767`).
\*   - `Empty` has `raw.is_empty()` and does not suspend.
CanSuspend(sk) == sk \in {"Sync", "SyncScoped", "Async"}

\* Valid `BatchEnd` outcomes produced by `run_stream_batch_body` for `sk`.
BodyEndsFor(sk) ==
    IF sk = "Empty" THEN {"Exhausted"}
    ELSE IF sk \in {"Sync", "SyncScoped"} THEN {"Exhausted", "Failed"}
    ELSE {"More", "Exhausted", "Failed"}

VARIABLES
    \* Immutable test-case configuration chosen in Init
    sourceKind,      \* "Empty" | "Sync" | "SyncScoped" | "Async"
    \* AS-IS code state (`exec.rs:1578, 1580`)
    recordIn,        \* "Some" | "None"
    outSlot,         \* "None" | "More" | "Exhausted" | "Failed"
    outRecords,      \* BOOLEAN
    \* Execution / wrapper environment state
    pc,              \* "Enter" | "WrapAsync" | "BodyPending" | "WrapAfterBody"
                     \* | "Collect" | "Done" | "Panicked" | "OuterDropped"
    innerCalled,     \* BOOLEAN (`next.run(ctx)` was called)
    bodyCompleted,   \* BOOLEAN (`run_stream_batch_body` reached `out_slot` write)
    bodyEnd,         \* "None" | "More" | "Exhausted" | "Failed"
    bodyHasRecords,  \* BOOLEAN
    wrapAborted,     \* "None" | "ShortCircuit" | "Cancelled" | "CaughtUnwind"
    \* Delivered output to `publisher.rs::stream_done`
    deliveredEnd,    \* "None" | "More" | "Exhausted" | "Failed"
    deliveredRecords,\* BOOLEAN
    \* Ghost ownership tracker for the single `StreamRecord` / `ItemStream`
    recordOwner      \* "SlotIn" | "Body" | "SlotOut" | "Publisher" | "Dropped"

vars == <<
    sourceKind, recordIn, outSlot, outRecords, pc, innerCalled, bodyCompleted,
    bodyEnd, bodyHasRecords, wrapAborted, deliveredEnd, deliveredRecords,
    recordOwner
>>

TypeOK ==
    /\ sourceKind \in SourceKinds
    /\ recordIn \in {"Some", "None"}
    /\ outSlot \in {"None", "More", "Exhausted", "Failed"}
    /\ outRecords \in BOOLEAN
    /\ pc \in {"Enter", "WrapAsync", "BodyPending", "WrapAfterBody",
               "Collect", "Done", "Panicked", "OuterDropped"}
    /\ innerCalled \in BOOLEAN
    /\ bodyCompleted \in BOOLEAN
    /\ bodyEnd \in {"None", "More", "Exhausted", "Failed"}
    /\ bodyHasRecords \in BOOLEAN
    /\ wrapAborted \in {"None", "ShortCircuit", "Cancelled", "CaughtUnwind"}
    /\ deliveredEnd \in {"None", "More", "Exhausted", "Failed"}
    /\ deliveredRecords \in BOOLEAN
    /\ recordOwner \in {"SlotIn", "Body", "SlotOut", "Publisher", "Dropped"}

Init ==
    /\ sourceKind \in SourceKinds
    /\ recordIn = "Some"
    /\ outSlot = "None"
    /\ outRecords = FALSE
    /\ pc = "Enter"
    /\ innerCalled = FALSE
    /\ bodyCompleted = FALSE
    /\ bodyEnd = "None"
    /\ bodyHasRecords = FALSE
    /\ wrapAborted = "None"
    /\ deliveredEnd = "None"
    /\ deliveredRecords = FALSE
    /\ recordOwner = "SlotIn"

\* ---------------------------------------------------------------------------
\* ACTION 1: `wrap_execute` returns `ExecuteControl::Respond` (sync short-circuit,
\* instrumentation.rs:2692-2695). Never calls `next.run(ctx)`.
\* ---------------------------------------------------------------------------
WrapRespondSync ==
    /\ pc = "Enter"
    /\ pc' = "Collect"
    /\ wrapAborted' = "ShortCircuit"
    /\ UNCHANGED <<
        sourceKind, recordIn, outSlot, outRecords, innerCalled, bodyCompleted,
        bodyEnd, bodyHasRecords, deliveredEnd, deliveredRecords, recordOwner
       >>

\* ---------------------------------------------------------------------------
\* ACTION 2: `wrap_execute` returns `ExecuteControl::Continue` (runs base body
\* directly at instrumentation.rs:2711-2716) or `ExecuteControl::Future`
\* (instrumentation.rs:2696-2700).
\* ---------------------------------------------------------------------------
WrapEnterAsync ==
    /\ pc = "Enter"
    /\ pc' = "WrapAsync"
    /\ UNCHANGED <<
        sourceKind, recordIn, outSlot, outRecords, innerCalled, bodyCompleted,
        bodyEnd, bodyHasRecords, wrapAborted, deliveredEnd, deliveredRecords,
        recordOwner
       >>

\* ---------------------------------------------------------------------------
\* ACTION 3: Async `wrap_execute` short-circuits without polling `next.run(ctx)`
\* (either never calls `next.run(ctx)` or drops the unpolled `BoxFuture`).
\* ---------------------------------------------------------------------------
WrapAsyncShortCircuit ==
    /\ pc = "WrapAsync"
    /\ \E called \in BOOLEAN :
        /\ innerCalled' = called
        /\ pc' = "Collect"
        /\ wrapAborted' = "ShortCircuit"
    /\ UNCHANGED <<
        sourceKind, recordIn, outSlot, outRecords, bodyCompleted, bodyEnd,
        bodyHasRecords, deliveredEnd, deliveredRecords, recordOwner
       >>

\* ---------------------------------------------------------------------------
\* ACTION 4: Base closure first poll takes `record_in` (`exec.rs:1588-1592`) and
\* suspends inside `run_stream_batch_body(unit, rec).await` (`exec.rs:1593`).
\* ---------------------------------------------------------------------------
BodyStartAndSuspend ==
    /\ pc = "WrapAsync"
    /\ CanSuspend(sourceKind)
    /\ recordIn = "Some"
    /\ innerCalled' = TRUE
    /\ recordIn' = "None"
    /\ recordOwner' = "Body"
    /\ pc' = "BodyPending"
    /\ UNCHANGED <<
        sourceKind, outSlot, outRecords, bodyCompleted, bodyEnd, bodyHasRecords,
        wrapAborted, deliveredEnd, deliveredRecords
       >>

\* ---------------------------------------------------------------------------
\* ACTION 5: Base closure runs to completion without suspending (first poll
\* takes `record_in`, completes `run_stream_batch_body`, writes `out_slot` at
\* `exec.rs:1588-1598`).
\* ---------------------------------------------------------------------------
BodyStartAndFinishSync ==
    /\ pc = "WrapAsync"
    /\ recordIn = "Some"
    /\ \E end \in BodyEndsFor(sourceKind), hasRecs \in BOOLEAN :
        /\ (sourceKind = "Empty" => ~hasRecs)
        /\ innerCalled' = TRUE
        /\ recordIn' = "None"
        /\ outSlot' = end
        /\ outRecords' = hasRecs
        /\ bodyCompleted' = TRUE
        /\ bodyEnd' = end
        /\ bodyHasRecords' = hasRecs
        /\ recordOwner' = IF end = "More" THEN "SlotOut" ELSE "Dropped"
        /\ pc' = "WrapAfterBody"
    /\ UNCHANGED <<
        sourceKind, wrapAborted, deliveredEnd, deliveredRecords
       >>

\* ---------------------------------------------------------------------------
\* ACTION 6: Suspended `run_stream_batch_body` completes and writes `out_slot`
\* (`exec.rs:1593-1598`).
\* ---------------------------------------------------------------------------
BodyResumeAndFinish ==
    /\ pc = "BodyPending"
    /\ \E end \in BodyEndsFor(sourceKind), hasRecs \in BOOLEAN :
        /\ outSlot' = end
        /\ outRecords' = hasRecs
        /\ bodyCompleted' = TRUE
        /\ bodyEnd' = end
        /\ bodyHasRecords' = hasRecs
        /\ recordOwner' = IF end = "More" THEN "SlotOut" ELSE "Dropped"
        /\ pc' = "WrapAfterBody"
    /\ UNCHANGED <<
        sourceKind, recordIn, innerCalled, wrapAborted, deliveredEnd,
        deliveredRecords
       >>

\* ---------------------------------------------------------------------------
\* ACTION 7: Async `wrap_execute` cancels/drops the pending inner future
\* (e.g. timeout / `select!`) or catches an unwind from `run_stream_batch_body`,
\* dropping `rec` (and its `ItemStream`) with the inner future, and returns a
\* fallback `ExecutionResponse`.
\* ---------------------------------------------------------------------------
WrapCancelOrCatchPendingBody ==
    /\ pc = "BodyPending"
    /\ \E reason \in {"Cancelled", "CaughtUnwind"} :
        /\ wrapAborted' = reason
        /\ recordOwner' = "Dropped"
        /\ pc' = "Collect"
    /\ UNCHANGED <<
        sourceKind, recordIn, outSlot, outRecords, innerCalled, bodyCompleted,
        bodyEnd, bodyHasRecords, deliveredEnd, deliveredRecords
       >>

\* ---------------------------------------------------------------------------
\* ACTION 8: `wrap_execute` finishes after awaiting the body to completion
\* and returns `ExecutionResponse` to `run_stream_batch_instrumented`.
\* ---------------------------------------------------------------------------
WrapReturnAfterBody ==
    /\ pc = "WrapAfterBody"
    /\ pc' = "Collect"
    /\ UNCHANGED <<
        sourceKind, recordIn, outSlot, outRecords, innerCalled, bodyCompleted,
        bodyEnd, bodyHasRecords, wrapAborted, deliveredEnd, deliveredRecords,
        recordOwner
       >>

\* ---------------------------------------------------------------------------
\* ACTION 9: Post-`await` collector in `run_stream_batch_instrumented`
\* (`exec.rs:1606-1624`):
\*   if let Some(parts) = out_slot.into_inner() { parts }
\*   else {
\*       let rec = record_in.into_inner().expect("stream record still present...");
\*       drop(rec);
\*       (BatchEnd::Exhausted, Vec::new())
\*   }
\* ---------------------------------------------------------------------------
CollectAsIs ==
    /\ pc = "Collect"
    /\ IF outSlot # "None" THEN
         /\ deliveredEnd' = outSlot
         /\ deliveredRecords' = outRecords
         /\ outSlot' = "None"
         /\ outRecords' = FALSE
         /\ recordOwner' = IF outSlot = "More" THEN "Publisher" ELSE "Dropped"
         /\ pc' = "Done"
         /\ UNCHANGED recordIn
       ELSE IF recordIn = "Some" THEN
         /\ recordIn' = "None"
         /\ deliveredEnd' = "Exhausted"
         /\ deliveredRecords' = FALSE
         /\ recordOwner' = "Dropped"
         /\ pc' = "Done"
         /\ UNCHANGED <<outSlot, outRecords>>
       ELSE
         \* `exec.rs:1617`: `.expect("stream record still present after short-circuit")`
         /\ pc' = "Panicked"
         /\ UNCHANGED <<recordIn, outSlot, outRecords, deliveredEnd, deliveredRecords, recordOwner>>
    /\ UNCHANGED <<
        sourceKind, innerCalled, bodyCompleted, bodyEnd, bodyHasRecords,
        wrapAborted
       >>

\* ---------------------------------------------------------------------------
\* ACTION 10: Outer `run_stream_batch_instrumented` future dropped while
\* pending in `run_execute_chain(...).await` (consumer drop / task cancel).
\* ---------------------------------------------------------------------------
OuterFutureDrop ==
    /\ pc \in {"WrapAsync", "BodyPending", "WrapAfterBody"}
    /\ recordIn' = "None"
    /\ outSlot' = "None"
    /\ outRecords' = FALSE
    /\ recordOwner' = "Dropped"
    /\ pc' = "OuterDropped"
    /\ UNCHANGED <<
        sourceKind, innerCalled, bodyCompleted, bodyEnd, bodyHasRecords,
        wrapAborted, deliveredEnd, deliveredRecords
       >>

Terminated ==
    /\ pc \in {"Done", "Panicked", "OuterDropped"}
    /\ UNCHANGED vars

Next ==
    \/ WrapRespondSync
    \/ WrapEnterAsync
    \/ WrapAsyncShortCircuit
    \/ BodyStartAndSuspend
    \/ BodyStartAndFinishSync
    \/ BodyResumeAndFinish
    \/ WrapCancelOrCatchPendingBody
    \/ WrapReturnAfterBody
    \/ CollectAsIs
    \/ OuterFutureDrop
    \/ Terminated

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* INVARIANTS
\* ---------------------------------------------------------------------------

NoPanic ==
    pc # "Panicked"

\* Illegal slot combination `(Some, Some)` never occurs.
NoDualSlotOccupied ==
    ~(recordIn = "Some" /\ outSlot # "None")

\* Single-owner discipline for `StreamRecord` / `ItemStream`.
RecordOwnershipExact ==
    /\ (recordOwner = "SlotIn") <=> (recordIn = "Some")
    /\ (recordOwner = "Body") <=> (pc = "BodyPending")
    /\ (recordOwner = "SlotOut") <=> (outSlot = "More")
    /\ (recordOwner = "Publisher") <=> (pc = "Done" /\ deliveredEnd = "More")
    /\ (pc = "OuterDropped") => (recordOwner = "Dropped")
    /\ (pc = "Done" /\ deliveredEnd \in {"Exhausted", "Failed"}) => (recordOwner = "Dropped")

\* When the body completed and `run_execute_chain` returned, its exact
\* `(end, records)` reach the publisher.
CompletedPreservesEndAndRecords ==
    (pc = "Done" /\ bodyCompleted) =>
        (deliveredEnd = bodyEnd /\ deliveredRecords = bodyHasRecords)

\* When `wrap_execute` aborted (short-circuit, cancel, or caught unwind),
\* the record is dropped and the stream completes as Exhausted with no records.
AbortedEndsExhausted ==
    (pc = "Done" /\ wrapAborted # "None") =>
        (deliveredEnd = "Exhausted" /\ ~deliveredRecords /\ recordOwner = "Dropped")

\* ---------------------------------------------------------------------------
\* PROBES (most-specific to least-specific)
\* ---------------------------------------------------------------------------

ProbeCancelAsyncBody == ~(pc = "Done" /\ wrapAborted = "Cancelled" /\ sourceKind = "Async")
ProbeCancelSyncBody == ~(pc = "Done" /\ wrapAborted = "Cancelled" /\ sourceKind = "Sync")
ProbeCaughtUnwind == ~(pc = "Done" /\ wrapAborted = "CaughtUnwind")
ProbeShortCircuitSync == ~(pc = "Done" /\ wrapAborted = "ShortCircuit" /\ ~innerCalled)
ProbeShortCircuitUnpolled == ~(pc = "Done" /\ wrapAborted = "ShortCircuit" /\ innerCalled)
ProbeCompletedMore == ~(pc = "Done" /\ bodyCompleted /\ deliveredEnd = "More" /\ deliveredRecords)
ProbeCompletedFailed == ~(pc = "Done" /\ bodyCompleted /\ deliveredEnd = "Failed")
ProbeCompletedExhausted == ~(pc = "Done" /\ bodyCompleted /\ deliveredEnd = "Exhausted")
ProbeOuterDropRunning == ~(pc = "OuterDropped" /\ innerCalled /\ ~bodyCompleted)
ProbeOuterDropCompleted == ~(pc = "OuterDropped" /\ bodyCompleted)
ProbeOuterDropPending == ~(pc = "OuterDropped" /\ ~innerCalled)

=============================================================================
