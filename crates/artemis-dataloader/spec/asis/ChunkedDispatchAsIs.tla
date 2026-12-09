------------------------ MODULE ChunkedDispatchAsIs ------------------------
\* As-is model of `dispatch_chunked` / `run_chunk_group` / `poll_group_slots`
\* (crates/artemis-dataloader/src/loader.rs:1719-2072) together with
\* `DispatchGuard::drop` (loader.rs:2279-2293) and `Batch::{init_chunks,
\* resolve_all_ok, resolve_chunk_*, abort_unresolved}` (slot.rs:77-254).
\*
\* Models two chunk groups (abstracting CHUNK_GROUP_SIZE = 4 to 2 chunks in
\* group 0 and 3 chunks in group 1 so every intra-group and cross-group
\* interaction fits in a small state space):
\*   Group 0: chunks 1, 2
\*   Group 1: chunks 3, 4, 5
\*
\* Faithful to the as-is code:
\*   - `chunksInit` (`chunks_initialized: bool`, loader.rs:1972) lives in
\*     `dispatch_chunked` and is passed BY VALUE to `run_chunk_group` as
\*     `directToChunks` (`mut direct_to_chunks: bool`, loader.rs:1868, 1990).
\*   - `poll_group_slots` flips only its local `directToChunks`, calls
\*     `batch.init_chunks` (loader.rs:1759, 1789), and flushes only the
\*     current group's `maps[..offset]` — leaving `unified` (group 0) unflushed
\*     until `run_chunk_group` returns to `dispatch_chunked`.
\*   - On return to `dispatch_chunked`, `chunksInit` is still FALSE, so
\*     `dispatch_chunked` calls `batch.init_chunks` a second time
\*     (loader.rs:2012, 2026) before calling `flush_unified_prefix`.
\*   - If a later chunk in group 1 panics inside `poll_group_slots`, the stack
\*     unwinds directly to `DispatchGuard::drop` -> `batch.abort_unresolved()`,
\*     dropping `unified` unflushed while group 1's earlier chunk is already
\*     published in `batch.chunked`.
\*
\* Rerun:
\*   node .../scripts/check.mjs crates/artemis-dataloader/spec/asis/ChunkedDispatchAsIs.tla
EXTENDS Naturals, FiniteSets

Chunks == 1..5
Group0 == {1, 2}
Group1 == {3, 4, 5}
GroupOf(c) == IF c \in Group0 THEN 0 ELSE 1
GroupStart(g) == IF g = 0 THEN 1 ELSE 3
GroupEnd(g)   == IF g = 0 THEN 2 ELSE 5
GroupChunks(g) == IF g = 0 THEN Group0 ELSE Group1

VARIABLES
    \* dispatch_chunked locals (loader.rs:1966-1973)
    phase,          \* "launching" | "in_group" | "group_returned" | "polling_pending" | "settled" | "aborted"
    curGroup,       \* 0 | 1: group currently being launched during first poll
    chunksInit,     \* dispatch_chunked's local `chunks_initialized: bool` (loader.rs:1972)
    unified,        \* set of chunks currently buffered in `unified` (loader.rs:1973)
    pendingGroups,  \* subset of {0, 1} stored in `pending_groups` (loader.rs:1967)
    lastReturn,     \* "none" | "AllOk" | "ChunkedDone" | "Pending"

    \* run_chunk_group / poll_group_slots locals (loader.rs:1730-1868)
    directToChunks, \* per-group local `direct_to_chunks: bool` passed by value (loader.rs:1868, 1990)
    curChunk,       \* next chunk offset inside `poll_group_slots` (1..6)
    groupMaps,      \* chunks buffered in `maps[..offset]` during this poll (loader.rs:1739)
    slotPending,    \* chunks whose future returned Poll::Pending and still need a later poll
    succeeded,      \* model-only ghost set: chunks whose future already returned Ready(Ok)

    \* Batch shared state (slot.rs:24-37)
    fastOutcome,    \* "none" | "ok" | "aborted"
    chunkedInit,    \* batch.chunked.get().is_some()
    initChunkCalls, \* count of batch.init_chunks(...) calls (allocations)
    chunkOut        \* [c \in Chunks |-> "none" | "ok" | "err" | "aborted"]

vars == <<phase, curGroup, chunksInit, unified, pendingGroups, lastReturn,
          directToChunks, curChunk, groupMaps, slotPending, succeeded,
          fastOutcome, chunkedInit, initChunkCalls, chunkOut>>

Init ==
    /\ phase = "launching"
    /\ curGroup = 0
    /\ chunksInit = FALSE
    /\ unified = {}
    /\ pendingGroups = {}
    /\ lastReturn = "none"
    /\ directToChunks = [g \in {0, 1} |-> FALSE]
    /\ curChunk = 1
    /\ groupMaps = {}
    /\ slotPending = {}
    /\ succeeded = {}
    /\ fastOutcome = "none"
    /\ chunkedInit = FALSE
    /\ initChunkCalls = 0
    /\ chunkOut = [c \in Chunks |-> "none"]

\* ---- Actions ----

\* dispatch_chunked starts group `curGroup`, copying `chunksInit` BY VALUE into
\* `run_chunk_group(..., chunks_initialized)` (loader.rs:1978-1992).
StartGroup ==
    /\ phase = "launching"
    /\ curGroup \in {0, 1}
    /\ phase' = "in_group"
    /\ directToChunks' = [directToChunks EXCEPT ![curGroup] = chunksInit]
    /\ curChunk' = GroupStart(curGroup)
    /\ groupMaps' = {}
    /\ lastReturn' = "none"
    /\ UNCHANGED <<curGroup, chunksInit, unified, pendingGroups, slotPending,
                   succeeded, fastOutcome, chunkedInit, initChunkCalls, chunkOut>>

\* poll_group_slots: slot returns Poll::Ready(Ok(map)) while !direct_to_chunks
\* (loader.rs:1751-1754). Buffered in `maps[offset]`, not published yet.
PollSlotOkUnified ==
    /\ phase = "in_group"
    /\ curChunk <= GroupEnd(curGroup)
    /\ ~directToChunks[curGroup]
    /\ groupMaps' = groupMaps \cup {curChunk}
    /\ succeeded' = succeeded \cup {curChunk}
    /\ curChunk' = curChunk + 1
    /\ UNCHANGED <<phase, curGroup, chunksInit, unified, pendingGroups, lastReturn,
                   directToChunks, slotPending, fastOutcome, chunkedInit, initChunkCalls, chunkOut>>

\* poll_group_slots: slot returns Poll::Ready(Ok(map)) while direct_to_chunks
\* (loader.rs:1755-1785). Published directly to batch.chunked[curChunk].
PollSlotOkChunked ==
    /\ phase = "in_group"
    /\ curChunk <= GroupEnd(curGroup)
    /\ directToChunks[curGroup]
    /\ succeeded' = succeeded \cup {curChunk}
    /\ chunkOut' = [chunkOut EXCEPT ![curChunk] = "ok"]
    /\ curChunk' = curChunk + 1
    /\ UNCHANGED <<phase, curGroup, chunksInit, unified, pendingGroups, lastReturn,
                   directToChunks, groupMaps, slotPending, fastOutcome, chunkedInit, initChunkCalls>>

\* poll_group_slots: slot returns Poll::Ready(Err(e)) while !direct_to_chunks
\* (loader.rs:1755-1785). Flips ONLY local directToChunks, calls init_chunks,
\* flushes groupMaps, publishes Err for curChunk. Leaves `unified` UNFLUSHED
\* and caller's `chunksInit` FALSE!
PollSlotErrFromUnified ==
    /\ phase = "in_group"
    /\ curChunk <= GroupEnd(curGroup)
    /\ ~directToChunks[curGroup]
    /\ directToChunks' = [directToChunks EXCEPT ![curGroup] = TRUE]
    /\ chunkedInit' = TRUE
    /\ initChunkCalls' = initChunkCalls + 1
    /\ chunkOut' = [c \in Chunks |->
                       IF c \in groupMaps THEN "ok"
                       ELSE IF c = curChunk THEN "err"
                       ELSE chunkOut[c]]
    /\ groupMaps' = {}
    /\ curChunk' = curChunk + 1
    /\ UNCHANGED <<phase, curGroup, chunksInit, unified, pendingGroups, lastReturn,
                   slotPending, succeeded, fastOutcome>>

\* poll_group_slots: slot returns Poll::Ready(Err(e)) while direct_to_chunks
\* (loader.rs:1755-1785).
PollSlotErrChunked ==
    /\ phase = "in_group"
    /\ curChunk <= GroupEnd(curGroup)
    /\ directToChunks[curGroup]
    /\ chunkOut' = [chunkOut EXCEPT ![curChunk] = "err"]
    /\ curChunk' = curChunk + 1
    /\ UNCHANGED <<phase, curGroup, chunksInit, unified, pendingGroups, lastReturn,
                   directToChunks, groupMaps, slotPending, succeeded, fastOutcome,
                   chunkedInit, initChunkCalls>>

\* poll_group_slots: slot returns Poll::Pending while !direct_to_chunks
\* (loader.rs:1786-1804). Flips ONLY local directToChunks, calls init_chunks,
\* flushes groupMaps. Leaves `unified` UNFLUSHED and caller's `chunksInit` FALSE!
PollSlotPendingFromUnified ==
    /\ phase = "in_group"
    /\ curChunk <= GroupEnd(curGroup)
    /\ ~directToChunks[curGroup]
    /\ directToChunks' = [directToChunks EXCEPT ![curGroup] = TRUE]
    /\ chunkedInit' = TRUE
    /\ initChunkCalls' = initChunkCalls + 1
    /\ chunkOut' = [c \in Chunks |->
                       IF c \in groupMaps THEN "ok"
                       ELSE chunkOut[c]]
    /\ groupMaps' = {}
    /\ slotPending' = slotPending \cup {curChunk}
    /\ curChunk' = curChunk + 1
    /\ UNCHANGED <<phase, curGroup, chunksInit, unified, pendingGroups, lastReturn,
                   succeeded, fastOutcome>>

\* poll_group_slots: slot returns Poll::Pending while direct_to_chunks
\* (loader.rs:1786-1804).
PollSlotPendingChunked ==
    /\ phase = "in_group"
    /\ curChunk <= GroupEnd(curGroup)
    /\ directToChunks[curGroup]
    /\ slotPending' = slotPending \cup {curChunk}
    /\ curChunk' = curChunk + 1
    /\ UNCHANGED <<phase, curGroup, chunksInit, unified, pendingGroups, lastReturn,
                   directToChunks, groupMaps, succeeded, fastOutcome,
                   chunkedInit, initChunkCalls, chunkOut>>

\* A chunk future panics inside `fut.as_mut().poll(cx)` (loader.rs:1750).
\* Stack unwinds straight to DispatchGuard::drop -> batch.abort_unresolved()
\* (loader.rs:2283-2292, slot.rs:231-254), dropping `unified` and `groupMaps`!
PollSlotPanic ==
    /\ phase = "in_group"
    /\ curChunk <= GroupEnd(curGroup)
    /\ phase' = "aborted"
    /\ unified' = {}
    /\ groupMaps' = {}
    /\ slotPending' = {}
    /\ pendingGroups' = {}
    /\ IF chunkedInit
       THEN /\ chunkOut' = [c \in Chunks |-> IF chunkOut[c] = "none" THEN "aborted" ELSE chunkOut[c]]
            /\ UNCHANGED fastOutcome
       ELSE /\ fastOutcome' = "aborted"
            /\ UNCHANGED chunkOut
    /\ UNCHANGED <<curGroup, chunksInit, lastReturn, directToChunks, curChunk,
                   succeeded, chunkedInit, initChunkCalls>>

\* End of poll_group_slots loop (loader.rs:1808-1814): returns outcome to dispatch_chunked.
FinishGroupFirstPoll ==
    /\ phase = "in_group"
    /\ curChunk > GroupEnd(curGroup)
    /\ phase' = "group_returned"
    /\ lastReturn' = IF (slotPending \cap GroupChunks(curGroup)) # {} THEN "Pending"
                     ELSE IF ~directToChunks[curGroup] THEN "AllOk"
                     ELSE "ChunkedDone"
    /\ UNCHANGED <<curGroup, chunksInit, unified, pendingGroups, directToChunks,
                   curChunk, groupMaps, slotPending, succeeded, fastOutcome,
                   chunkedInit, initChunkCalls, chunkOut>>

\* dispatch_chunked handles `Poll::Ready(GroupOutcome::AllOk)` when !chunks_initialized
\* (loader.rs:1993-2008). Scatters groupMaps into `unified`.
HandleGroupAllOk ==
    /\ phase = "group_returned"
    /\ lastReturn = "AllOk"
    /\ ~chunksInit
    /\ unified' = unified \cup groupMaps
    /\ groupMaps' = {}
    /\ lastReturn' = "none"
    /\ IF curGroup = 0
       THEN /\ curGroup' = 1
            /\ phase' = "launching"
            /\ UNCHANGED fastOutcome
       ELSE \* All groups finished synchronously in unified mode (loader.rs:2043-2047)
            /\ fastOutcome' = "ok"
            /\ phase' = "settled"
            /\ UNCHANGED curGroup
    /\ UNCHANGED <<chunksInit, pendingGroups, directToChunks, curChunk,
                   slotPending, succeeded, chunkedInit, initChunkCalls, chunkOut>>

\* dispatch_chunked handles `Poll::Ready(ChunkedDone)` (loader.rs:2009-2023).
\* BUG: when !chunksInit, calls batch.init_chunks a SECOND time before flush_unified_prefix!
HandleGroupChunkedDone ==
    /\ phase = "group_returned"
    /\ lastReturn = "ChunkedDone"
    /\ lastReturn' = "none"
    /\ IF ~chunksInit
       THEN /\ chunksInit' = TRUE
            /\ chunkedInit' = TRUE
            /\ initChunkCalls' = initChunkCalls + 1
            /\ chunkOut' = [c \in Chunks |-> IF c \in unified THEN "ok" ELSE chunkOut[c]]
            /\ unified' = {}
       ELSE UNCHANGED <<chunksInit, chunkedInit, initChunkCalls, chunkOut, unified>>
    /\ IF curGroup = 0
       THEN /\ curGroup' = 1
            /\ phase' = "launching"
       ELSE /\ phase' = IF pendingGroups = {} THEN "settled" ELSE "polling_pending"
            /\ UNCHANGED curGroup
    /\ UNCHANGED <<pendingGroups, directToChunks, curChunk, groupMaps,
                   slotPending, succeeded, fastOutcome>>

\* dispatch_chunked handles `Poll::Pending` (loader.rs:2024-2039).
\* BUG: when !chunksInit, calls batch.init_chunks a SECOND time before flush_unified_prefix!
HandleGroupPending ==
    /\ phase = "group_returned"
    /\ lastReturn = "Pending"
    /\ lastReturn' = "none"
    /\ pendingGroups' = pendingGroups \cup {curGroup}
    /\ IF ~chunksInit
       THEN /\ chunksInit' = TRUE
            /\ chunkedInit' = TRUE
            /\ initChunkCalls' = initChunkCalls + 1
            /\ chunkOut' = [c \in Chunks |-> IF c \in unified THEN "ok" ELSE chunkOut[c]]
            /\ unified' = {}
       ELSE UNCHANGED <<chunksInit, chunkedInit, initChunkCalls, chunkOut, unified>>
    /\ IF curGroup = 0
       THEN /\ curGroup' = 1
            /\ phase' = "launching"
       ELSE /\ phase' = "polling_pending"
            /\ UNCHANGED curGroup
    /\ UNCHANGED <<directToChunks, curChunk, groupMaps, slotPending,
                   succeeded, fastOutcome>>

\* Subsequent poll resolves one pending chunk (Ok or Err) (loader.rs:2056-2069).
ResolvePendingChunk(c, out) ==
    /\ phase = "polling_pending"
    /\ c \in slotPending
    /\ out \in {"ok", "err"}
    /\ slotPending' = slotPending \ {c}
    /\ chunkOut' = [chunkOut EXCEPT ![c] = out]
    /\ succeeded' = IF out = "ok" THEN succeeded \cup {c} ELSE succeeded
    /\ pendingGroups' = {g \in pendingGroups : (slotPending' \cap GroupChunks(g)) # {}}
    /\ phase' = IF slotPending' = {} THEN "settled" ELSE "polling_pending"
    /\ UNCHANGED <<curGroup, chunksInit, unified, lastReturn, directToChunks,
                   curChunk, groupMaps, fastOutcome, chunkedInit, initChunkCalls>>

\* dispatch() future is cancelled/dropped or a pending chunk panics while awaiting.
CancelOrPanicPending ==
    /\ phase = "polling_pending"
    /\ phase' = "aborted"
    /\ slotPending' = {}
    /\ pendingGroups' = {}
    /\ chunkOut' = [c \in Chunks |-> IF chunkOut[c] = "none" THEN "aborted" ELSE chunkOut[c]]
    /\ UNCHANGED <<curGroup, chunksInit, unified, lastReturn, directToChunks,
                   curChunk, groupMaps, succeeded, fastOutcome, chunkedInit, initChunkCalls>>

Terminated ==
    /\ phase \in {"settled", "aborted"}
    /\ UNCHANGED vars

Next ==
    \/ StartGroup
    \/ PollSlotOkUnified
    \/ PollSlotOkChunked
    \/ PollSlotErrFromUnified
    \/ PollSlotErrChunked
    \/ PollSlotPendingFromUnified
    \/ PollSlotPendingChunked
    \/ PollSlotPanic
    \/ FinishGroupFirstPoll
    \/ HandleGroupAllOk
    \/ HandleGroupChunkedDone
    \/ HandleGroupPending
    \/ \E c \in Chunks, out \in {"ok", "err"} : ResolvePendingChunk(c, out)
    \/ CancelOrPanicPending
    \/ Terminated

Spec == Init /\ [][Next]_vars

\* ---- Invariants ----

TypeOK ==
    /\ phase \in {"launching", "in_group", "group_returned", "polling_pending", "settled", "aborted"}
    /\ curGroup \in {0, 1}
    /\ chunksInit \in BOOLEAN
    /\ unified \subseteq Chunks
    /\ pendingGroups \subseteq {0, 1}
    /\ lastReturn \in {"none", "AllOk", "ChunkedDone", "Pending"}
    /\ directToChunks \in [{0, 1} -> BOOLEAN]
    /\ curChunk \in 1..6
    /\ groupMaps \subseteq Chunks
    /\ slotPending \subseteq Chunks
    /\ succeeded \subseteq Chunks
    /\ fastOutcome \in {"none", "ok", "aborted"}
    /\ chunkedInit \in BOOLEAN
    /\ initChunkCalls \in 0..3
    /\ chunkOut \in [Chunks -> {"none", "ok", "err", "aborted"}]

\* Rule 1: `batch.init_chunks` must be called at most once per batch.
InitChunksAtMostOnce ==
    initChunkCalls <= 1

\* Rule 2: Whenever any chunk in group 1 is published with a real outcome (ok
\* or err), any buffered prefix from group 0 (`unified`) must already have been
\* flushed to `chunkOut` (never left behind in `unified`).
PrefixFlushedBeforeLaterChunkPublished ==
    (\E c \in Group1 : chunkOut[c] \in {"ok", "err"}) =>
        (unified = {} /\ \A p \in Group0 : p \in succeeded => chunkOut[p] = "ok")

\* Rule 3: If any chunk in group 1 already resolved (ok or err) in chunked mode,
\* no already-succeeded chunk in group 0 may end up aborted.
NoSucceededPrefixAbortedAfterLaterChunkPublished ==
    (phase = "aborted" /\ \E c \in Group1 : chunkOut[c] \in {"ok", "err"})
        => (\A p \in Group0 : p \in succeeded => chunkOut[p] = "ok")

\* Rule 4: Never initialize both fast_outcome and chunked on the same batch.
SingleOutcomeMode ==
    ~(fastOutcome # "none" /\ chunkedInit)

\* Rule 5: When settled normally, every chunk has a published outcome.
AllChunksPublishedOnSettle ==
    phase = "settled" =>
        (fastOutcome = "ok" \/ (chunkedInit /\ \A c \in Chunks : chunkOut[c] \in {"ok", "err"}))

\* Rule 6: When aborted, every chunk is readable (no waiter hangs).
AllChunksSettledOnAbort ==
    phase = "aborted" =>
        (fastOutcome = "aborted" \/ (chunkedInit /\ \A c \in Chunks : chunkOut[c] # "none"))

\* ---- Probes ----
ProbeSettledUnified == ~(phase = "settled" /\ fastOutcome = "ok")
ProbeSettledChunked == ~(phase = "settled" /\ chunkedInit)
ProbeAbortedChunked == ~(phase = "aborted" /\ chunkedInit)
=============================================================================
