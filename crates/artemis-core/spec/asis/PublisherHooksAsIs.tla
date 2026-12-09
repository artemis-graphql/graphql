------------------------ MODULE PublisherHooksAsIs ------------------------
\* As-is model of the incremental publisher (`src/incremental/publisher.rs`,
\* `src/incremental/lifecycle.rs`) coupled with `OwnedRequestHooks`
\* (`src/incremental/mod.rs:464-526`, `src/instrumentation.rs:2179-2277`).
\*
\* State variables copy the code as written:
\*   - `phase`            (`Shared.phase`, publisher.rs:985)
\*   - `payload`          (`Shared.payload`, publisher.rs:984)
\*   - `publisherPresent` (`IncrementalStream.publisher.is_some()`, publisher.rs:1056)
\*   - `yieldPending`     (`YieldOnce(false)` suspended inside `emit_with`, publisher.rs:1032)
\*   - `hookClosed`       (`OwnedRequestHooks.closed`, instrumentation.rs:2187)
\*
\* In the as-is code, both terminal paths (`InitialComplete` at publisher.rs:866
\* and `LastPayload` at publisher.rs:942) call `out.emit_with(event, payload).await`,
\* which transitions `phase` to `Draining`, stores `payload`, and suspends on
\* `YieldOnce(false)` BEFORE `out.transition(Taken)` and BEFORE
\* `owned_hooks.finish(None)` (`incremental/mod.rs:524`).
\*
\* A consumer that stops on `hasNext: false` (or `payload.is_last()`) and drops
\* `ResponseStream` without polling one extra time for `None` drops the still-live
\* `publisher` future, causing `OwnedRequestHooks::drop` to fire
\* `on_request_cancelled` instead of `on_request_end` and `IncrementalStream::drop`
\* to transition `Draining --Cancel--> Cancelled`.
EXTENDS Naturals

Modes == {"InitialComplete", "MultiPayload"}

\* As-is `publisher_transition` (`src/incremental/lifecycle.rs:95-110`).
PT(p, e) ==
    CASE p = "Initial" /\ e = "InitialWithPending" -> "Outstanding"
      [] p = "Outstanding" /\ e = "Payload" -> "Outstanding"
      [] p = "Initial" /\ e = "InitialComplete" -> "Draining"
      [] p = "Outstanding" /\ e = "LastPayload" -> "Draining"
      [] p = "Draining" /\ e = "Taken" -> "Completed"
      [] p \in {"Initial", "Outstanding", "Draining"} /\ e = "Cancel" -> "Cancelled"
      [] p \in {"Initial", "Outstanding", "Draining"} /\ e = "Panic" -> "Failed"
      [] p \in {"Completed", "Cancelled", "Failed"} /\ e = "Cancel" -> p
      [] OTHER -> "invalid"

VARIABLES
    mode,             \* "InitialComplete" | "MultiPayload"
    phase,            \* Shared.phase (`PublisherPhase`)
    payload,          \* Shared.payload: "None" | "HasNext" | "Last"
    publisherPresent, \* IncrementalStream.publisher.is_some()
    yieldPending,     \* YieldOnce suspended awaiting next poll
    pubPc,            \* "Init" | "AfterInitHasNext" | "Loop" | "AfterPayload" | "AfterLast" | "Done" | "Dead"
    hookClosed,       \* OwnedRequestHooks.closed
    hookOutcome,      \* "Open" | "Ended" | "Cancelled" | "EndPanicked"
    hookCloses,       \* 0..2: number of times hooks were closed
    streamState,      \* "Ready" | "Pending" | "GotHasNext" | "GotLast" | "EndedNone" | "Dropped" | "Panicked"
    sentCount,        \* 0..3: payloads delivered to consumer
    sawLast,          \* BOOLEAN: consumer has received the terminal payload (`is_last()`)
    extraPolls        \* 0..1: bound on post-terminal fused polls

vars == <<
    mode, phase, payload, publisherPresent, yieldPending, pubPc,
    hookClosed, hookOutcome, hookCloses, streamState, sentCount, sawLast, extraPolls
>>

TypeOK ==
    /\ mode \in Modes
    /\ phase \in {"Initial", "Outstanding", "Draining", "Completed", "Cancelled", "Failed", "invalid"}
    /\ payload \in {"None", "HasNext", "Last"}
    /\ publisherPresent \in BOOLEAN
    /\ yieldPending \in BOOLEAN
    /\ pubPc \in {"Init", "AfterInitHasNext", "Loop", "AfterPayload", "AfterLast", "Done", "Dead"}
    /\ hookClosed \in BOOLEAN
    /\ hookOutcome \in {"Open", "Ended", "Cancelled", "EndPanicked"}
    /\ hookCloses \in 0..2
    /\ streamState \in {"Ready", "Pending", "GotHasNext", "GotLast", "EndedNone", "Dropped", "Panicked"}
    /\ sentCount \in 0..3
    /\ sawLast \in BOOLEAN
    /\ extraPolls \in 0..1

Init ==
    /\ mode \in Modes
    /\ phase = "Initial"
    /\ payload = "None"
    /\ publisherPresent = TRUE
    /\ yieldPending = FALSE
    /\ pubPc = "Init"
    /\ hookClosed = FALSE
    /\ hookOutcome = "Open"
    /\ hookCloses = 0
    /\ streamState = "Ready"
    /\ sentCount = 0
    /\ sawLast = FALSE
    /\ extraPolls = 0

\* ---------------------------------------------------------------------------
\* Consumer polls while initial work is still pending (publisher.rs:858-862).
PollInitialPending ==
    /\ streamState \in {"Ready", "Pending"}
    /\ pubPc = "Init"
    /\ publisherPresent
    /\ streamState' = "Pending"
    /\ UNCHANGED <<mode, phase, payload, publisherPresent, yieldPending, pubPc,
                   hookClosed, hookOutcome, hookCloses, sentCount, sawLast, extraPolls>>

\* `run_initial` finishes with `!graph.has_next()` (publisher.rs:865-867):
\* `emit_with(InitialComplete)` transitions `Initial -> Draining`, stores
\* `payload`, suspends on `YieldOnce(false)`; `IncrementalStream::poll_next`
\* (publisher.rs:1084-1086) takes `payload` and returns `Poll::Ready(Some(last))`
\* while `publisher` is still `Some` and `owned_hooks.closed` is still `FALSE`.
PollInitialComplete ==
    /\ mode = "InitialComplete"
    /\ streamState \in {"Ready", "Pending"}
    /\ pubPc = "Init"
    /\ publisherPresent
    /\ phase' = PT(phase, "InitialComplete")
    /\ payload' = "None"
    /\ yieldPending' = TRUE
    /\ pubPc' = "AfterLast"
    /\ streamState' = "GotLast"
    /\ sentCount' = sentCount + 1
    /\ sawLast' = TRUE
    /\ UNCHANGED <<mode, publisherPresent, hookClosed, hookOutcome, hookCloses, extraPolls>>

\* `run_initial` finishes with `graph.has_next()` (publisher.rs:871-873):
\* `emit_with(InitialWithPending)` transitions `Initial -> Outstanding`,
\* suspends on `YieldOnce(false)`; consumer receives `Some(initial)` (`hasNext: true`).
PollInitialWithPending ==
    /\ mode = "MultiPayload"
    /\ streamState \in {"Ready", "Pending"}
    /\ pubPc = "Init"
    /\ publisherPresent
    /\ phase' = PT(phase, "InitialWithPending")
    /\ payload' = "None"
    /\ yieldPending' = TRUE
    /\ pubPc' = "AfterInitHasNext"
    /\ streamState' = "GotHasNext"
    /\ sentCount' = sentCount + 1
    /\ UNCHANGED <<mode, publisherPresent, hookClosed, hookOutcome, hookCloses, sawLast, extraPolls>>

\* Consumer polls after receiving a `hasNext: true` payload: `YieldOnce(true)`
\* resumes into the loop, and running units are pending (publisher.rs:960-967).
PollLoopPending ==
    /\ streamState \in {"GotHasNext", "Pending"}
    /\ pubPc \in {"AfterInitHasNext", "AfterPayload", "Loop"}
    /\ publisherPresent
    /\ yieldPending' = FALSE
    /\ pubPc' = "Loop"
    /\ streamState' = "Pending"
    /\ UNCHANGED <<mode, phase, payload, publisherPresent, hookClosed, hookOutcome,
                   hookCloses, sentCount, sawLast, extraPolls>>

\* Loop emits an intermediate payload (`hasNext: true`, publisher.rs:937-946).
\* Bounded to at most 1 intermediate subsequent payload (`sentCount < 2`).
PollEmitSubsequent ==
    /\ streamState \in {"GotHasNext", "Pending"}
    /\ pubPc \in {"AfterInitHasNext", "AfterPayload", "Loop"}
    /\ publisherPresent
    /\ sentCount < 2
    /\ phase' = PT(phase, "Payload")
    /\ payload' = "None"
    /\ yieldPending' = TRUE
    /\ pubPc' = "AfterPayload"
    /\ streamState' = "GotHasNext"
    /\ sentCount' = sentCount + 1
    /\ UNCHANGED <<mode, publisherPresent, hookClosed, hookOutcome, hookCloses, sawLast, extraPolls>>

\* Loop emits the final payload (`hasNext: false`, publisher.rs:940-946):
\* `emit_with(LastPayload)` transitions `Outstanding -> Draining`, suspends on
\* `YieldOnce(false)`; `IncrementalStream::poll_next` takes `payload` and
\* returns `Poll::Ready(Some(last))` while `publisher` is still `Some` and
\* `owned_hooks.closed` is still `FALSE`.
PollEmitLast ==
    /\ streamState \in {"GotHasNext", "Pending"}
    /\ pubPc \in {"AfterInitHasNext", "AfterPayload", "Loop"}
    /\ publisherPresent
    /\ phase' = PT(phase, "LastPayload")
    /\ payload' = "None"
    /\ yieldPending' = TRUE
    /\ pubPc' = "AfterLast"
    /\ streamState' = "GotLast"
    /\ sentCount' = sentCount + 1
    /\ sawLast' = TRUE
    /\ UNCHANGED <<mode, publisherPresent, hookClosed, hookOutcome, hookCloses, extraPolls>>

\* Consumer polls ONE EXTRA TIME after `GotLast`: `YieldOnce(true)` resumes,
\* `out.transition(Taken)` (publisher.rs:868/948) moves `Draining -> Completed`,
\* `publish` returns, `owned_hooks.finish(None)` runs (`incremental/mod.rs:524`).
PollDrainAfterLastOk ==
    /\ streamState = "GotLast"
    /\ pubPc = "AfterLast"
    /\ publisherPresent
    /\ yieldPending
    /\ phase' = PT(phase, "Taken")
    /\ yieldPending' = FALSE
    /\ pubPc' = "Done"
    /\ publisherPresent' = FALSE
    /\ hookClosed' = TRUE
    /\ hookOutcome' = "Ended"
    /\ hookCloses' = hookCloses + 1
    /\ streamState' = "EndedNone"
    /\ UNCHANGED <<mode, payload, sentCount, sawLast, extraPolls>>

\* Same extra poll after `GotLast`, but an `on_request_end` hook panics:
\* `out.transition(Taken)` ALREADY moved `phase` to `Completed` before
\* `owned_hooks.finish(None)` ran! `close_hooks` closes hooks (`hookClosed = TRUE`)
\* and resumes panic; `IncrementalStream::drop` sees `PT("Completed", "Panic") = "invalid"`
\* and skips updating `phase` (publisher.rs:1104), leaving `phase = "Completed"`.
PollDrainAfterLastHookPanic ==
    /\ streamState = "GotLast"
    /\ pubPc = "AfterLast"
    /\ publisherPresent
    /\ yieldPending
    /\ LET phAfterTaken == PT(phase, "Taken")
           phAfterDrop  == IF PT(phAfterTaken, "Panic") = "invalid"
                           THEN phAfterTaken
                           ELSE PT(phAfterTaken, "Panic")
       IN phase' = phAfterDrop
    /\ yieldPending' = FALSE
    /\ pubPc' = "Dead"
    /\ publisherPresent' = FALSE
    /\ hookClosed' = TRUE
    /\ hookOutcome' = "EndPanicked"
    /\ hookCloses' = hookCloses + 1
    /\ streamState' = "Panicked"
    /\ UNCHANGED <<mode, payload, sentCount, sawLast, extraPolls>>

\* A resolver or item stream panics during `publish` (initial or loop):
\* `ResponseStream::poll_next` drops `IncrementalStream` while unwinding
\* (`std::thread::panicking() == true`, publisher.rs:1097-1106).
PollPanicInPublish ==
    /\ streamState \in {"Ready", "Pending", "GotHasNext"}
    /\ pubPc \in {"Init", "AfterInitHasNext", "AfterPayload", "Loop"}
    /\ publisherPresent
    /\ publisherPresent' = FALSE
    /\ yieldPending' = FALSE
    /\ pubPc' = "Dead"
    /\ hookClosed' = TRUE
    /\ hookOutcome' = IF hookClosed THEN hookOutcome ELSE "Cancelled"
    /\ hookCloses' = IF hookClosed THEN hookCloses ELSE hookCloses + 1
    /\ phase' = IF PT(phase, "Panic") = "invalid" THEN phase ELSE PT(phase, "Panic")
    /\ streamState' = "Panicked"
    /\ UNCHANGED <<mode, payload, sentCount, sawLast, extraPolls>>

\* Consumer drops (or calls `close()` on) `ResponseStream` at any point
\* (including before first poll, while pending, after `hasNext: true`, OR
\* right after `GotLast` without polling again for `None`!).
\* `IncrementalStream::drop` (publisher.rs:1092-1107).
ConsumerDrop ==
    /\ streamState \notin {"Dropped", "Panicked"}
    /\ publisherPresent' = FALSE
    /\ yieldPending' = FALSE
    /\ pubPc' = "Dead"
    /\ IF publisherPresent /\ ~hookClosed
       THEN /\ hookClosed' = TRUE
            /\ hookOutcome' = "Cancelled"
            /\ hookCloses' = hookCloses + 1
       ELSE UNCHANGED <<hookClosed, hookOutcome, hookCloses>>
    /\ phase' = IF PT(phase, "Cancel") = "invalid" THEN phase ELSE PT(phase, "Cancel")
    /\ streamState' = "Dropped"
    /\ UNCHANGED <<mode, payload, sentCount, sawLast, extraPolls>>

\* Fused poll after `EndedNone` or `Panicked`.
PollFused ==
    /\ streamState \in {"EndedNone", "Panicked"}
    /\ extraPolls < 1
    /\ extraPolls' = extraPolls + 1
    /\ UNCHANGED <<mode, phase, payload, publisherPresent, yieldPending, pubPc,
                   hookClosed, hookOutcome, hookCloses, streamState, sentCount, sawLast>>

Terminated ==
    /\ streamState \in {"Dropped", "Panicked", "EndedNone"}
    /\ UNCHANGED vars

Next ==
    \/ PollInitialPending
    \/ PollInitialComplete
    \/ PollInitialWithPending
    \/ PollLoopPending
    \/ PollEmitSubsequent
    \/ PollEmitLast
    \/ PollDrainAfterLastOk
    \/ PollDrainAfterLastHookPanic
    \/ PollPanicInPublish
    \/ ConsumerDrop
    \/ PollFused
    \/ Terminated

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Intended invariants.

NoInvalidTransition == phase /= "invalid"

AtMostOneHookClose == hookCloses <= 1

\* Once the consumer has received the terminal payload (`InitialComplete` or
\* `LastPayload`, i.e., `is_last()` / `hasNext: false`) without a hook panic,
\* the request completed normally: `on_request_cancelled` must NEVER fire,
\* `on_request_end` must already have run, and `phase` must be `Completed`.
NoCancelAfterLastPayload ==
    sawLast => hookOutcome /= "Cancelled"

HooksEndedWhenLastReceived ==
    (sawLast /\ hookOutcome /= "EndPanicked") => (hookOutcome = "Ended" /\ hookClosed)

CompletedPhaseAfterLastPayload ==
    (sawLast /\ hookOutcome /= "EndPanicked") => phase = "Completed"

\* Dropping before receiving the terminal payload MUST cancel hooks and phase.
EarlyDropCancels ==
    (streamState = "Dropped" /\ ~sawLast) => (hookOutcome = "Cancelled" /\ phase = "Cancelled")

\* Any panic (resolver or `on_request_end`) leaves `phase = Failed` and hooks closed.
PanicEndsFailed ==
    streamState = "Panicked" => (phase = "Failed" /\ hookClosed /\ ~publisherPresent)

\* Terminal stream states own no live publisher, no buffered payload, and closed hooks.
TerminalClean ==
    streamState \in {"EndedNone", "Dropped", "Panicked"}
        => (hookClosed /\ ~publisherPresent /\ payload = "None")

\* Probes (must all be REACHABLE).
ProbeInitialCompleteDrop ==
    ~(mode = "InitialComplete" /\ streamState = "Dropped" /\ sawLast)
ProbeLastPayloadDrop ==
    ~(mode = "MultiPayload" /\ streamState = "Dropped" /\ sawLast)
ProbeInitialCompletePolledNone ==
    ~(mode = "InitialComplete" /\ streamState = "EndedNone")
ProbeLastPayloadPolledNone ==
    ~(mode = "MultiPayload" /\ streamState = "EndedNone")
ProbeDropBeforeFirstPoll ==
    ~(streamState = "Dropped" /\ sentCount = 0)
ProbeDropMidStream ==
    ~(streamState = "Dropped" /\ ~sawLast /\ sentCount > 0)
ProbePanicInPublish ==
    ~(streamState = "Panicked" /\ hookOutcome = "Cancelled")
ProbePanicInRequestEnd ==
    ~(streamState = "Panicked" /\ hookOutcome = "EndPanicked")
=============================================================================
