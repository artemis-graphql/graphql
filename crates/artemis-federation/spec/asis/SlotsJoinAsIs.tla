---------------------------- MODULE SlotsJoinAsIs ----------------------------
\* As-is model of two internal state machines in `crates/artemis-federation/src/entity.rs`:
\*
\* 1. `Slots` (entity.rs:794-888): one type constructed via either
\*    `Slots::new(len, ctx)` (pre-filled Nulls, random-access `settle_item`) or
\*    `Slots::with_capacity(cap, ctx)` (len 0, append-only `push_item`).
\*    Neither `push_item` nor `settle_item` guards against mode mismatch or
\*    index misalignment (`idx != list.len()`).
\*
\* 2. `JoinBatches` (entity.rs:1335-1387): takes `(slots, remaining)` where
\*    `remaining` is computed externally instead of derived from `slots`.
\*    A too-small `remaining` underflows or returns `Poll::Ready` with a
\*    `Pending` slot (`unreachable!` at entity.rs:1245); a too-large `remaining`
\*    stalls in `Poll::Pending` forever.
EXTENDS Naturals, FiniteSets

CONSTANTS N

Indices == 0..(N - 1)
BatchIds == {1, 2}

VARIABLES
    \* Slots state (entity.rs:794-888)
    slotMode,       \* "uninit" | "indexed" | "append"
    listLen,        \* 0..(N + 1)
    slotOobPanic,   \* BOOLEAN: settle_item with idx >= listLen
    slotCorrupt,    \* BOOLEAN: push_item grew past N or idx /= pushed pos
    \* JoinBatches state (entity.rs:1335-1387)
    joinState,      \* "uninit" | "polling" | "done" | "underflow" | "unfinished_ready"
    joinSlot,       \* [BatchIds -> {"pending", "ready"}]
    remaining       \* 0..2

vars == <<slotMode, listLen, slotOobPanic, slotCorrupt, joinState, joinSlot, remaining>>

PendingCount == Cardinality({b \in BatchIds : joinSlot[b] = "pending"})

TypeOK ==
    /\ slotMode \in {"uninit", "indexed", "append"}
    /\ listLen \in 0..(N + 1)
    /\ slotOobPanic \in BOOLEAN
    /\ slotCorrupt \in BOOLEAN
    /\ joinState \in {"uninit", "polling", "done", "underflow", "unfinished_ready"}
    /\ joinSlot \in [BatchIds -> {"pending", "ready"}]
    /\ remaining \in 0..2

Init ==
    /\ slotMode = "uninit"
    /\ listLen = 0
    /\ slotOobPanic = FALSE
    /\ slotCorrupt = FALSE
    /\ joinState = "uninit"
    /\ joinSlot = [b \in BatchIds |-> "ready"]
    /\ remaining = 0

\* Slots::new(N, ctx) (entity.rs:800-805)
SlotsNew ==
    /\ slotMode = "uninit"
    /\ slotMode' = "indexed"
    /\ listLen' = N
    /\ UNCHANGED <<slotOobPanic, slotCorrupt, joinState, joinSlot, remaining>>

\* Slots::with_capacity(N, ctx) (entity.rs:807-812)
SlotsWithCapacity ==
    /\ slotMode = "uninit"
    /\ slotMode' = "append"
    /\ listLen' = 0
    /\ UNCHANGED <<slotOobPanic, slotCorrupt, joinState, joinSlot, remaining>>

\* Slots::settle_item(idx, ...) (entity.rs:850-884): calls list.set(idx, ...)
SlotsSettleItem(idx) ==
    /\ slotMode \in {"indexed", "append"}
    /\ ~slotOobPanic /\ ~slotCorrupt
    /\ IF idx >= listLen THEN
         slotOobPanic' = TRUE /\ UNCHANGED listLen
       ELSE
         UNCHANGED <<slotOobPanic, listLen>>
    /\ UNCHANGED <<slotMode, slotCorrupt, joinState, joinSlot, remaining>>

\* Slots::push_item(idx, ...) (entity.rs:814-848): calls list.push_parts(...) and fail(idx, ...)
SlotsPushItem(idx) ==
    /\ slotMode \in {"indexed", "append"}
    /\ ~slotOobPanic /\ ~slotCorrupt
    /\ listLen <= N
    /\ IF listLen >= N \/ idx /= listLen THEN
         /\ slotCorrupt' = TRUE
         /\ listLen' = IF listLen < N + 1 THEN listLen + 1 ELSE listLen
       ELSE
         /\ listLen' = listLen + 1
         /\ UNCHANGED slotCorrupt
    /\ UNCHANGED <<slotMode, slotOobPanic, joinState, joinSlot, remaining>>

\* JoinBatches::new(slots, remaining) (entity.rs:1354-1358):
\* caller can pass any `remaining` in 0..2 regardless of actual Pending slots.
JoinNew ==
    /\ joinState = "uninit"
    /\ \E s \in [BatchIds -> {"pending", "ready"}], rem \in 0..2 :
         /\ joinSlot' = s
         /\ remaining' = rem
    /\ joinState' = "polling"
    /\ UNCHANGED <<slotMode, listLen, slotOobPanic, slotCorrupt>>

\* JoinBatches::poll (entity.rs:1366-1386): one pending slot becomes ready
JoinPollOne(b) ==
    /\ joinState = "polling"
    /\ joinSlot[b] = "pending"
    /\ IF remaining = 0 THEN
         /\ joinState' = "underflow"
         /\ UNCHANGED <<joinSlot, remaining>>
       ELSE
         /\ joinSlot' = [joinSlot EXCEPT ![b] = "ready"]
         /\ remaining' = remaining - 1
         /\ UNCHANGED joinState
    /\ UNCHANGED <<slotMode, listLen, slotOobPanic, slotCorrupt>>

\* JoinBatches::poll check `if *remaining > 0 { return Poll::Pending; }` (entity.rs:1378-1385)
JoinFinish ==
    /\ joinState = "polling"
    /\ remaining = 0
    /\ IF PendingCount > 0 THEN
         \* Returns Poll::Ready with a JoinSlot::Pending still inside -> unreachable! at entity.rs:1245
         joinState' = "unfinished_ready"
       ELSE
         joinState' = "done"
    /\ UNCHANGED <<slotMode, listLen, slotOobPanic, slotCorrupt, joinSlot, remaining>>

Terminated ==
    /\ slotMode /= "uninit"
    /\ joinState \in {"done", "underflow", "unfinished_ready"}
    /\ UNCHANGED vars

Next ==
    \/ SlotsNew
    \/ SlotsWithCapacity
    \/ (\E idx \in Indices : SlotsSettleItem(idx))
    \/ (\E idx \in Indices : SlotsPushItem(idx))
    \/ JoinNew
    \/ (\E b \in BatchIds : JoinPollOne(b))
    \/ JoinFinish
    \/ Terminated

Spec == Init /\ [][Next]_vars
        /\ WF_vars(JoinFinish)
        /\ \A b \in BatchIds : WF_vars(JoinPollOne(b))

-----------------------------------------------------------------------------
NoSlotOobPanic == ~slotOobPanic
NoSlotCorrupt == ~slotCorrupt
NoJoinUnderflow == joinState /= "underflow"
NoUnfinishedReady == joinState /= "unfinished_ready"
JoinNoStall == ~(joinState = "polling" /\ PendingCount = 0 /\ remaining > 0)

ProbeSlotsIndexed == ~(slotMode = "indexed" /\ listLen = N)
ProbeSlotsAppendFull == ~(slotMode = "append" /\ listLen = N /\ ~slotCorrupt)
ProbeJoinDone == ~(joinState = "done")
=============================================================================
