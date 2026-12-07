------------------------- MODULE StreamLocalAsIs -------------------------
\* As-is model of `@stream` list splitting and batch continuation with
\* `LocalContext` in `crates/artemis-core/src/incremental/exec.rs`:
\*   - `complete_list` (exec.rs:2371-2599)
\*   - `StreamSource` & `StreamRecord::source` (exec.rs:146-173)
\*   - `split_resolved_items` (exec.rs:327-347)
\*   - `start_stream_batch` (exec.rs:946-1075)
\*   - `run_stream_batch` / `run_stream_batch_body` (exec.rs:1080-1301)
\*
\* Models the code EXACTLY as written today, including:
\*   - `complete_list` always constructing `StreamSource::SyncScoped` whenever
\*     `per_item` is `Some`, even if the streamed tail is empty, `per_item` is
\*     shorter than `initial_count`, every tail slot is `None`, or slots only
\*     carry non-canonical no-op `LocalContextTree`s (exec.rs:2401-2430);
\*   - `complete_list` returning raw `per_item` as `initial_locals` when not
\*     streaming (`items.len() < initial_count`), even if all-`None`, empty,
\*     longer than `items.len()`, or holding no-op trees (exec.rs:2448);
\*   - `complete_list` (`Resolved::Stream`), `split_resolved_items`,
\*     `start_stream_batch`, and `run_stream_batch_body` retaining non-canonical
\*     no-op `LocalContextTree`s in `initial_locals` / `item_locals`
\*     (exec.rs:338-343, 982, 1166, 2473-2478);
\*   - `StreamRecord::source` as `Option<StreamSource>` paired separately with
\*     `BatchEnd`, plus `Poll::Pending` handoff and `wrap_execute` short-circuit.
\*
\* Bounds:
\*   - List length `itemCount` in 0..2
\*   - `initialCount` in 0..3 (covers 0, < len, == len, > len)
\*   - `perItem` patterns covering None, empty, shorter, equal, longer,
\*     all-None, prefix-only, tail-only, both, and no-op `LocalContextTree`
\*   - Item outcomes: Ok, Bubble (non-null item error), and (for AsyncStream)
\*     SrcErr (source stream error)
\*   - Execution modes: InlineSync, CompiledAsync, Delegated, Spine
EXTENDS Naturals, Sequences, FiniteSets

\* Values in per-item local context slots:
\*   "None" = Option::None
\*   "Noop" = Some(non-canonical empty ExtendMany tree)
\*   "Tag1" / "Tag2" = Some(real per-item LocalContextUpdate)
PerItemSlots == {"None", "Noop", "Tag1", "Tag2"}

\* Effective context value after canonical evaluation: "Noop" behaves as "None".
EvalItemTag(t) == IF t \in {"None", "Noop"} THEN "None" ELSE t

\* Representative per_item shapes covering all length/content edge cases:
\*   - empty <<>>
\*   - shorter than 2: <<"Tag1">>, <<"None">>, <<"Noop">>
\*   - equal to 2: <<"Tag1", "Tag2">>, <<"Tag1", "None">>, <<"None", "Tag2">>,
\*                 <<"None", "None">>, <<"Noop", "Noop">>
\*   - longer than 2 (len 3): <<"Tag1", "None", "Tag2">>, <<"None", "None", "Tag2">>
SyncPerItemShapes == {
    <<>>,
    <<"Tag1">>,
    <<"None">>,
    <<"Noop">>,
    <<"Tag1", "Tag2">>,
    <<"Tag1", "None">>,
    <<"None", "Tag2">>,
    <<"None", "None">>,
    <<"Noop", "Noop">>,
    <<"Tag1", "None", "Tag2">>,
    <<"None", "None", "Tag2">>
}

\* For AsyncStream, per-item locals have exact length `itemCount` (each yielded
\* ResolvedValue carries its own Option<Box<LocalContextTree>>).
AsyncItemLocalsFor(n) ==
    IF n = 0 THEN {<<>>}
    ELSE IF n = 1 THEN {<<"None">>, <<"Tag1">>, <<"Noop">>}
    ELSE {
        <<"None", "None">>,
        <<"Tag1", "None">>,
        <<"None", "Tag2">>,
        <<"Tag1", "Tag2">>,
        <<"Noop", "None">>,
        <<"None", "Noop">>
    }

ItemOutcomesFor(src, n) ==
    IF n = 0 THEN {<<>>}
    ELSE IF n = 1 THEN
        IF src = "AsyncStream"
        THEN {<<"Ok">>, <<"Bubble">>, <<"SrcErr">>}
        ELSE {<<"Ok">>, <<"Bubble">>}
    ELSE
        IF src = "AsyncStream"
        THEN {
            <<"Ok", "Ok">>,
            <<"Bubble", "Ok">>,
            <<"Ok", "Bubble">>,
            <<"SrcErr", "Ok">>,
            <<"Ok", "SrcErr">>
        }
        ELSE {
            <<"Ok", "Ok">>,
            <<"Bubble", "Ok">>,
            <<"Ok", "Bubble">>,
            <<"Bubble", "Bubble">>
        }

Min(a, b) == IF a <= b THEN a ELSE b

\* Whether sequence `s` has any Option::Some slot (including "Noop", matching
\* `Option::is_some` in exec.rs:2424).
AnySomeRaw(s) == \E i \in 1..Len(s) : s[i] # "None"

\* Whether sequence `s` has any real (non-None, non-Noop) update in 1..limit.
AnyRealUpTo(s, limit) ==
    \E i \in 1..Min(Len(s), limit) : EvalItemTag(s[i]) # "None"

\* Suffix of sequence `s` starting at 1-based index `start` (empty if start > Len(s)).
DropPrefix(s, k) ==
    IF k >= Len(s) THEN <<>>
    ELSE SubSeq(s, k + 1, Len(s))

\* Prefix of sequence `s` of length min(Len(s), k).
TakePrefix(s, k) ==
    IF k <= 0 THEN <<>>
    ELSE IF k >= Len(s) THEN s
    ELSE SubSeq(s, 1, k)

\* First 1-based index in `s` whose outcome is "Bubble", or 0 if none.
FirstBubble(outcomes) ==
    IF \E i \in 1..Len(outcomes) : outcomes[i] = "Bubble"
    THEN CHOOSE i \in 1..Len(outcomes) :
        outcomes[i] = "Bubble" /\ \A j \in 1..(i - 1) : outcomes[j] # "Bubble"
    ELSE 0

\* Expected effective list-level context (matching non-streamed `execute`).
ExpectedListCtx(src, upd) ==
    IF src = "AsyncStream" THEN "Parent"
    ELSE IF upd = "SetList" THEN "List"
    ELSE "Parent"

\* Expected effective per-item context at 1-based index `idx`.
ExpectedItemCtx(src, hasPer, per, idx) ==
    IF ~hasPer THEN "None"
    ELSE IF idx <= Len(per) THEN EvalItemTag(per[idx])
    ELSE "None"

VARIABLES
    \* Immutable test-case configuration chosen in Init
    srcKind,          \* "SyncList" | "AsyncStream"
    initialCount,     \* 0..3
    itemCount,        \* 0..2
    itemOutcomes,     \* Seq({"Ok", "Bubble", "SrcErr"}) of len itemCount
    listUpd,          \* "None" | "SetList" | "Noop"
    perItemPresent,   \* BOOLEAN
    perItem,          \* Seq(PerItemSlots)
    execMode,         \* "InlineSync" | "CompiledAsync" | "Delegated" | "Spine"
    \* Runtime state (exec.rs as-is)
    phase,            \* "Start" | "Streaming" | "PendingHandoff" | "Done"
    listLocal,        \* "Parent" | "List"
    initialVals,      \* Seq(1..2): 1-based item indices in initial prefix
    initialLocalsPresent, \* BOOLEAN
    initialLocals,    \* Seq(PerItemSlots)
    streamAnnounced,  \* BOOLEAN
    recordSourceKind, \* "None" | "Sync" | "SyncScoped" | "Async"
    recordSourceVals, \* Seq(1..2) (for Sync/SyncScoped)
    recordSourceLocals, \* Seq(PerItemSlots) (for SyncScoped)
    recordLocal,      \* "Parent" | "List"
    recordNextIndex,  \* 0..2
    batchEnd,         \* "None" | "More" | "Exhausted" | "Failed"
    lastBatchVals,    \* Seq(1..2)
    lastBatchLocalsPresent, \* BOOLEAN
    lastBatchLocals,  \* Seq(PerItemSlots)
    delivered,        \* Seq([idx |-> 1..2, listCtx |-> ..., itemCtx |-> ...])
    failed,           \* BOOLEAN
    shortCircuited,   \* BOOLEAN
    asyncCursor       \* 0..3: number of polls performed on Async ItemStream

vars == <<
    srcKind, initialCount, itemCount, itemOutcomes, listUpd, perItemPresent,
    perItem, execMode, phase, listLocal, initialVals, initialLocalsPresent,
    initialLocals, streamAnnounced, recordSourceKind, recordSourceVals,
    recordSourceLocals, recordLocal, recordNextIndex, batchEnd,
    lastBatchVals, lastBatchLocalsPresent, lastBatchLocals, delivered,
    failed, shortCircuited, asyncCursor
>>

Init ==
    /\ srcKind \in {"SyncList", "AsyncStream"}
    /\ initialCount \in 0..3
    /\ itemCount \in 0..2
    /\ itemOutcomes \in ItemOutcomesFor(srcKind, itemCount)
    /\ listUpd \in (IF srcKind = "SyncList" THEN {"None", "SetList", "Noop"} ELSE {"None"})
    /\ perItemPresent \in (IF srcKind = "SyncList" THEN BOOLEAN ELSE {TRUE})
    /\ perItem \in (
        IF srcKind = "AsyncStream" THEN AsyncItemLocalsFor(itemCount)
        ELSE IF perItemPresent THEN SyncPerItemShapes
        ELSE {<<>>}
       )
    /\ execMode \in {"InlineSync", "CompiledAsync", "Delegated", "Spine"}
    /\ phase = "Start"
    /\ listLocal = "Parent"
    /\ initialVals = <<>>
    /\ initialLocalsPresent = FALSE
    /\ initialLocals = <<>>
    /\ streamAnnounced = FALSE
    /\ recordSourceKind = "None"
    /\ recordSourceVals = <<>>
    /\ recordSourceLocals = <<>>
    /\ recordLocal = "Parent"
    /\ recordNextIndex = 0
    /\ batchEnd = "None"
    /\ lastBatchVals = <<>>
    /\ lastBatchLocalsPresent = FALSE
    /\ lastBatchLocals = <<>>
    /\ delivered = <<>>
    /\ failed = FALSE
    /\ shortCircuited = FALSE
    /\ asyncCursor = 0

\* ---------------------------------------------------------------------------
\* ACTION 1: complete_list for Resolved::Value(Value::List(items))
\* Mirrors exec.rs:2388-2450, 2500-2597
\* ---------------------------------------------------------------------------
CompleteSyncList ==
    /\ phase = "Start"
    /\ srcKind = "SyncList"
    /\ LET allIdxs == [i \in 1..itemCount |-> i]
           nextListLocal == IF listUpd = "SetList" THEN "List" ELSE "Parent"
           willSplit == itemCount >= initialCount
           initIdxs == IF willSplit THEN TakePrefix(allIdxs, initialCount) ELSE allIdxs
           restIdxs == IF willSplit THEN DropPrefix(allIdxs, initialCount) ELSE <<>>
           \* exec.rs:2408-2414: per_item split
           initPerRaw == IF ~perItemPresent THEN <<>>
                         ELSE IF ~willSplit THEN perItem
                         ELSE TakePrefix(perItem, initialCount)
           restPerRaw == IF ~perItemPresent \/ ~willSplit THEN <<>>
                         ELSE DropPrefix(perItem, initialCount)
           \* exec.rs:2423-2424 vs 2448:
           \* When streaming with perItemPresent: checks AnySomeRaw(initPerRaw).
           \* When NOT streaming (exec.rs:2448): keeps raw `per_item` directly!
           initLocPresent == IF ~perItemPresent THEN FALSE
                             ELSE IF willSplit THEN AnySomeRaw(initPerRaw)
                             ELSE TRUE
           initLocs == IF initLocPresent THEN initPerRaw ELSE <<>>
           \* exec.rs:2416-2429: ALWAYS builds SyncScoped whenever perItemPresent!
           restKind == IF ~willSplit THEN "None"
                       ELSE IF perItemPresent THEN "SyncScoped"
                       ELSE "Sync"
           restLocs == IF restKind = "SyncScoped"
                       THEN [i \in 1..Len(restIdxs) |->
                             IF i <= Len(restPerRaw) THEN restPerRaw[i] ELSE "None"]
                       ELSE <<>>
           initOutcomes == [i \in 1..Len(initIdxs) |-> itemOutcomes[initIdxs[i]]]
           bubbleAt == FirstBubble(initOutcomes)
       IN
       /\ listLocal' = nextListLocal
       /\ initialVals' = initIdxs
       /\ initialLocalsPresent' = initLocPresent
       /\ initialLocals' = initLocs
       /\ IF bubbleAt > 0 THEN
            \* exec.rs:2523-2525, 2546, 2578: NullBubble in initial drops rest & records no stream
            /\ phase' = "Done"
            /\ streamAnnounced' = FALSE
            /\ recordSourceKind' = "None"
            /\ recordSourceVals' = <<>>
            /\ recordSourceLocals' = <<>>
            /\ recordLocal' = "Parent"
            /\ recordNextIndex' = 0
            /\ delivered' = <<>>
            /\ failed' = TRUE
          ELSE
            LET initDelivered == [i \in 1..Len(initIdxs) |->
                    [idx |-> initIdxs[i],
                     listCtx |-> nextListLocal,
                     itemCtx |-> IF initLocPresent /\ i <= Len(initLocs)
                                 THEN EvalItemTag(initLocs[i])
                                 ELSE "None"]]
            IN
            /\ delivered' = initDelivered
            /\ failed' = FALSE
            /\ IF willSplit THEN
                 \* exec.rs:2582-2596: record StreamRecord
                 /\ phase' = "Streaming"
                 /\ streamAnnounced' = TRUE
                 /\ recordSourceKind' = restKind
                 /\ recordSourceVals' = restIdxs
                 /\ recordSourceLocals' = restLocs
                 /\ recordLocal' = nextListLocal
                 /\ recordNextIndex' = Len(initDelivered)
               ELSE
                 /\ phase' = "Done"
                 /\ streamAnnounced' = FALSE
                 /\ recordSourceKind' = "None"
                 /\ recordSourceVals' = <<>>
                 /\ recordSourceLocals' = <<>>
                 /\ recordLocal' = "Parent"
                 /\ recordNextIndex' = 0
    /\ UNCHANGED <<
        srcKind, initialCount, itemCount, itemOutcomes, listUpd, perItemPresent,
        perItem, execMode, batchEnd, lastBatchVals, lastBatchLocalsPresent,
        lastBatchLocals, shortCircuited, asyncCursor
       >>

\* ---------------------------------------------------------------------------
\* ACTION 2: complete_list for Resolved::Stream(ItemStream)
\* Mirrors exec.rs:2462-2498, 2500-2597
\* ---------------------------------------------------------------------------
CompleteAsyncList ==
    /\ phase = "Start"
    /\ srcKind = "AsyncStream"
    /\ LET \* Pull up to initialCount items from stream (exec.rs:2467-2491)
           pullLimit == Min(initialCount, itemCount)
           \* Did a SrcErr occur within 1..pullLimit?
           hasSrcErr == \E i \in 1..pullLimit : itemOutcomes[i] = "SrcErr"
           firstSrcErr == IF hasSrcErr
                          THEN CHOOSE i \in 1..pullLimit :
                              itemOutcomes[i] = "SrcErr"
                              /\ \A j \in 1..(i - 1) : itemOutcomes[j] # "SrcErr"
                          ELSE 0
       IN
       IF hasSrcErr THEN
         \* exec.rs:2481-2485: stream error during initial pull -> NullBubble, drop source
         /\ phase' = "Done"
         /\ listLocal' = "Parent"
         /\ initialVals' = <<>>
         /\ initialLocalsPresent' = FALSE
         /\ initialLocals' = <<>>
         /\ streamAnnounced' = FALSE
         /\ recordSourceKind' = "None"
         /\ recordSourceVals' = <<>>
         /\ recordSourceLocals' = <<>>
         /\ recordLocal' = "Parent"
         /\ recordNextIndex' = 0
         /\ delivered' = <<>>
         /\ failed' = TRUE
         /\ asyncCursor' = firstSrcErr
       ELSE
         LET \* If itemCount < initialCount, the loop pulls all itemCount items
             \* AND one extra `None` poll that sets `exhausted = true`!
             exhausted == itemCount < initialCount
             polls == IF exhausted THEN itemCount + 1 ELSE pullLimit
             initIdxs == [i \in 1..pullLimit |-> i]
             initPer == TakePrefix(perItem, pullLimit)
             \* exec.rs:2473-2478: allocates locals if ANY item has Some(tree) (incl. Noop!)
             initLocPresent == AnySomeRaw(initPer)
             initLocs == IF initLocPresent THEN initPer ELSE <<>>
             initOutcomes == [i \in 1..pullLimit |-> itemOutcomes[i]]
             bubbleAt == FirstBubble(initOutcomes)
         IN
         /\ listLocal' = "Parent"
         /\ initialVals' = initIdxs
         /\ initialLocalsPresent' = initLocPresent
         /\ initialLocals' = initLocs
         /\ asyncCursor' = polls
         /\ IF bubbleAt > 0 THEN
              \* Initial item bubbled null -> drop rest, no stream announced
              /\ phase' = "Done"
              /\ streamAnnounced' = FALSE
              /\ recordSourceKind' = "None"
              /\ recordSourceVals' = <<>>
              /\ recordSourceLocals' = <<>>
              /\ recordLocal' = "Parent"
              /\ recordNextIndex' = 0
              /\ delivered' = <<>>
              /\ failed' = TRUE
            ELSE
              LET initDelivered == [i \in 1..pullLimit |->
                      [idx |-> i,
                       listCtx |-> "Parent",
                       itemCtx |-> IF initLocPresent /\ i <= Len(initLocs)
                                   THEN EvalItemTag(initLocs[i])
                                   ELSE "None"]]
              IN
              /\ delivered' = initDelivered
              /\ failed' = FALSE
              /\ IF ~exhausted THEN
                   /\ phase' = "Streaming"
                   /\ streamAnnounced' = TRUE
                   /\ recordSourceKind' = "Async"
                   /\ recordSourceVals' = <<>>
                   /\ recordSourceLocals' = <<>>
                   /\ recordLocal' = "Parent"
                   /\ recordNextIndex' = Len(initDelivered)
                 ELSE
                   /\ phase' = "Done"
                   /\ streamAnnounced' = FALSE
                   /\ recordSourceKind' = "None"
                   /\ recordSourceVals' = <<>>
                   /\ recordSourceLocals' = <<>>
                   /\ recordLocal' = "Parent"
                   /\ recordNextIndex' = 0
    /\ UNCHANGED <<
        srcKind, initialCount, itemCount, itemOutcomes, listUpd, perItemPresent,
        perItem, execMode, batchEnd, lastBatchVals, lastBatchLocalsPresent,
        lastBatchLocals, shortCircuited
       >>

\* ---------------------------------------------------------------------------
\* ACTION 3: start_stream_batch hits Poll::Pending on Async source (exec.rs:963-968)
\* Restores record.source = Some(Async) and hands off to run_stream_batch.
\* ---------------------------------------------------------------------------
InlineAsyncPending ==
    /\ phase = "Streaming"
    /\ execMode = "InlineSync"
    /\ recordSourceKind = "Async"
    /\ phase' = "PendingHandoff"
    /\ UNCHANGED <<
        srcKind, initialCount, itemCount, itemOutcomes, listUpd, perItemPresent,
        perItem, execMode, listLocal, initialVals, initialLocalsPresent,
        initialLocals, streamAnnounced, recordSourceKind, recordSourceVals,
        recordSourceLocals, recordLocal, recordNextIndex, batchEnd,
        lastBatchVals, lastBatchLocalsPresent, lastBatchLocals, delivered,
        failed, shortCircuited, asyncCursor
       >>

\* ---------------------------------------------------------------------------
\* ACTION 4: Batch execution for Sync / SyncScoped source
\* Mirrors start_stream_batch (exec.rs:957-961) & run_stream_batch_body (exec.rs:1150-1154)
\* ---------------------------------------------------------------------------
PollSyncBatch ==
    /\ phase = "Streaming"
    /\ recordSourceKind \in {"Sync", "SyncScoped"}
    /\ LET raw == recordSourceVals
           \* split_resolved_items (exec.rs:327-347): preserves Noop as Some!
           batchLocPresent == (recordSourceKind = "SyncScoped") /\ AnySomeRaw(recordSourceLocals)
           batchLocs == IF batchLocPresent THEN recordSourceLocals ELSE <<>>
           outcomes == [i \in 1..Len(raw) |-> itemOutcomes[raw[i]]]
           bubbleAt == FirstBubble(outcomes)
           keptLen == IF bubbleAt > 0 THEN bubbleAt - 1 ELSE Len(raw)
           kept == [i \in 1..keptLen |->
               [idx |-> raw[i],
                listCtx |-> recordLocal,
                itemCtx |-> IF batchLocPresent /\ i <= Len(batchLocs)
                            THEN EvalItemTag(batchLocs[i])
                            ELSE "None"]]
       IN
       /\ phase' = "Done"
       /\ recordSourceKind' = "None"
       /\ recordSourceVals' = <<>>
       /\ recordSourceLocals' = <<>>
       /\ recordNextIndex' = recordNextIndex + keptLen
       /\ batchEnd' = IF bubbleAt > 0 THEN "Failed" ELSE "Exhausted"
       /\ lastBatchVals' = raw
       /\ lastBatchLocalsPresent' = batchLocPresent
       /\ lastBatchLocals' = batchLocs
       /\ delivered' = delivered \o kept
       /\ failed' = (bubbleAt > 0)
    /\ UNCHANGED <<
        srcKind, initialCount, itemCount, itemOutcomes, listUpd, perItemPresent,
        perItem, execMode, listLocal, initialVals, initialLocalsPresent,
        initialLocals, streamAnnounced, recordLocal, shortCircuited, asyncCursor
       >>

\* ---------------------------------------------------------------------------
\* ACTION 5: Batch execution for Async source (InlineSync or PendingHandoff/Async)
\* Mirrors start_stream_batch (exec.rs:962-985) & run_stream_batch_body (exec.rs:1155-1169)
\* ---------------------------------------------------------------------------
PollAsyncBatch ==
    /\ phase \in {"Streaming", "PendingHandoff"}
    /\ recordSourceKind = "Async"
    /\ LET nextPos == asyncCursor + 1 IN
       IF nextPos > itemCount THEN
         \* Poll::Ready(None) -> Exhausted, source dropped
         /\ phase' = "Done"
         /\ recordSourceKind' = "None"
         /\ batchEnd' = "Exhausted"
         /\ lastBatchVals' = <<>>
         /\ lastBatchLocalsPresent' = FALSE
         /\ lastBatchLocals' = <<>>
         /\ asyncCursor' = nextPos
         /\ UNCHANGED <<recordNextIndex, delivered, failed>>
       ELSE IF itemOutcomes[nextPos] = "SrcErr" THEN
         \* Poll::Ready(Some(Err(err))) -> Failed, source dropped
         /\ phase' = "Done"
         /\ recordSourceKind' = "None"
         /\ batchEnd' = "Failed"
         /\ lastBatchVals' = <<>>
         /\ lastBatchLocalsPresent' = FALSE
         /\ lastBatchLocals' = <<>>
         /\ failed' = TRUE
         /\ asyncCursor' = nextPos
         /\ UNCHANGED <<recordNextIndex, delivered>>
       ELSE
         \* Poll::Ready(Some(Ok(ResolvedValue))) -> exec.rs:977-984 / 1161-1168
         LET itemTag == perItem[nextPos]
             batchLocPresent == itemTag # "None" \* preserves Noop as Some!
             batchLocs == IF batchLocPresent THEN <<itemTag>> ELSE <<>>
             bubbles == itemOutcomes[nextPos] = "Bubble"
         IN
         /\ lastBatchVals' = <<nextPos>>
         /\ lastBatchLocalsPresent' = batchLocPresent
         /\ lastBatchLocals' = batchLocs
         /\ asyncCursor' = nextPos
         /\ IF bubbles THEN
              \* exec.rs:1060-1061 / 1286-1287: Failed, source = None
              /\ phase' = "Done"
              /\ recordSourceKind' = "None"
              /\ batchEnd' = "Failed"
              /\ failed' = TRUE
              /\ UNCHANGED <<recordNextIndex, delivered>>
            ELSE
              LET elem == [idx |-> nextPos,
                           listCtx |-> recordLocal,
                           itemCtx |-> EvalItemTag(itemTag)]
              IN
              /\ phase' = "Streaming"
              /\ recordSourceKind' = "Async"
              /\ recordNextIndex' = recordNextIndex + 1
              /\ batchEnd' = "More"
              /\ delivered' = Append(delivered, elem)
              /\ UNCHANGED failed
    /\ UNCHANGED <<
        srcKind, initialCount, itemCount, itemOutcomes, listUpd, perItemPresent,
        perItem, execMode, listLocal, initialVals, initialLocalsPresent,
        initialLocals, streamAnnounced, recordSourceVals, recordSourceLocals,
        recordLocal, shortCircuited
       >>

\* ---------------------------------------------------------------------------
\* ACTION 6: wrap_execute short-circuit in run_stream_batch (exec.rs:1125-1134)
\* Only possible on non-inline paths (execute_instrumentations non-empty).
\* ---------------------------------------------------------------------------
WrapExecuteShortCircuit ==
    /\ phase = "Streaming"
    /\ execMode # "InlineSync"
    /\ recordSourceKind # "None"
    /\ phase' = "Done"
    /\ recordSourceKind' = "None"
    /\ recordSourceVals' = <<>>
    /\ recordSourceLocals' = <<>>
    /\ batchEnd' = "Exhausted"
    /\ shortCircuited' = TRUE
    /\ UNCHANGED <<
        srcKind, initialCount, itemCount, itemOutcomes, listUpd, perItemPresent,
        perItem, execMode, listLocal, initialVals, initialLocalsPresent,
        initialLocals, streamAnnounced, recordLocal, recordNextIndex,
        lastBatchVals, lastBatchLocalsPresent, lastBatchLocals, delivered,
        failed, asyncCursor
       >>

Terminated ==
    /\ phase = "Done"
    /\ UNCHANGED vars

Next ==
    \/ CompleteSyncList
    \/ CompleteAsyncList
    \/ InlineAsyncPending
    \/ PollSyncBatch
    \/ PollAsyncBatch
    \/ WrapExecuteShortCircuit
    \/ Terminated

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* INVARIANTS
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ phase \in {"Start", "Streaming", "PendingHandoff", "Done"}
    /\ listLocal \in {"Parent", "List"}
    /\ recordLocal \in {"Parent", "List"}
    /\ recordSourceKind \in {"None", "Sync", "SyncScoped", "Async"}
    /\ batchEnd \in {"None", "More", "Exhausted", "Failed"}
    /\ recordNextIndex \in 0..2
    /\ asyncCursor \in 0..3

\* Every delivered item receives the exact same list & item LocalContext as
\* non-streamed `execute`.
DeliveredContextMatchesNonStreamed ==
    \A i \in 1..Len(delivered) :
        /\ delivered[i].listCtx = ExpectedListCtx(srcKind, listUpd)
        /\ delivered[i].itemCtx = ExpectedItemCtx(srcKind, perItemPresent, perItem, delivered[i].idx)

\* Delivered items are strictly 1..Len(delivered) with no gaps or duplicates.
DeliveredInOrderNoGaps ==
    \A i \in 1..Len(delivered) : delivered[i].idx = i

\* StreamRecord::next_index always equals the count of delivered items while
\* streaming or after completion (when not short-circuited).
NextIndexMatchesDelivered ==
    streamAnnounced => recordNextIndex = Len(delivered)

\* Source ownership agrees with BatchEnd (no leaked stream, no More without source).
SourceMatchesBatchEnd ==
    /\ (batchEnd = "More" /\ phase # "Done") => recordSourceKind = "Async"
    /\ (batchEnd \in {"Exhausted", "Failed"}) => recordSourceKind = "None"
    /\ phase = "Done" => recordSourceKind = "None"

\* Canonical initial_locals: Some only when bounded to initialVals and containing
\* at least one real (non-None, non-Noop) LocalContextTree.
CanonicalInitialLocals ==
    initialLocalsPresent =>
        /\ Len(initialLocals) <= Len(initialVals)
        /\ AnyRealUpTo(initialLocals, Len(initialVals))

\* Canonical SyncScoped source: only constructed when the remaining tail is
\* non-empty and at least one tail item carries a real LocalContextTree.
CanonicalSyncSource ==
    recordSourceKind = "SyncScoped" =>
        /\ Len(recordSourceVals) > 0
        /\ AnyRealUpTo(recordSourceLocals, Len(recordSourceVals))

\* Canonical batch item_locals: Some only when at least one item in the batch
\* carries a real (non-None, non-Noop) LocalContextTree.
CanonicalBatchItemLocals ==
    lastBatchLocalsPresent =>
        /\ Len(lastBatchLocals) <= Len(lastBatchVals)
        /\ AnyRealUpTo(lastBatchLocals, Len(lastBatchVals))

\* No lost items on a clean (non-failed, non-short-circuited) completion.
ExactTerminalCount ==
    (phase = "Done" /\ ~failed /\ ~shortCircuited) => Len(delivered) = itemCount

\* ---------------------------------------------------------------------------
\* PROBES (must all be REACHABLE)
\* ---------------------------------------------------------------------------

ProbeSyncSplitWithScoped == ~(phase = "Streaming" /\ recordSourceKind = "SyncScoped")
ProbeSyncSplitPlain == ~(phase = "Streaming" /\ recordSourceKind = "Sync")
ProbeInitialZero == ~(phase = "Done" /\ ~failed /\ ~shortCircuited /\ initialCount = 0 /\ itemCount = 2)
ProbeInitialEqualsLen == ~(phase = "Done" /\ ~failed /\ ~shortCircuited /\ streamAnnounced /\ initialCount = itemCount /\ itemCount = 2)
ProbeInitialExceedsLen == ~(phase = "Done" /\ ~failed /\ ~shortCircuited /\ ~streamAnnounced /\ initialCount > itemCount /\ itemCount = 2)
ProbeShorterPerItem == ~(phase = "Done" /\ ~failed /\ ~shortCircuited /\ srcKind = "SyncList" /\ perItemPresent /\ Len(perItem) = 1 /\ itemCount = 2 /\ streamAnnounced)
ProbeLongerPerItem == ~(phase = "Done" /\ ~failed /\ ~shortCircuited /\ srcKind = "SyncList" /\ perItemPresent /\ Len(perItem) = 3 /\ itemCount = 2 /\ streamAnnounced)
ProbeAsyncMultiBatch == ~(phase = "Done" /\ ~failed /\ ~shortCircuited /\ srcKind = "AsyncStream" /\ itemCount = 2 /\ initialCount = 0)
ProbeInlinePendingHandoff == ~(phase = "PendingHandoff")
ProbeBatchBubbleFailure == ~(phase = "Done" /\ failed /\ batchEnd = "Failed" /\ Len(delivered) = 1)
ProbeAsyncSourceError == ~(phase = "Done" /\ failed /\ srcKind = "AsyncStream" /\ batchEnd = "Failed" /\ Len(lastBatchVals) = 0)
ProbeWrapShortCircuit == ~(phase = "Done" /\ shortCircuited)

=============================================================================
