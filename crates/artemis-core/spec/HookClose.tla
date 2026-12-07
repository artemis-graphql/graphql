------------------------------ MODULE HookClose ------------------------------
\* The close half of the wrapping hooks' pairing guarantee: every
\* instrumentation whose `on_request_start` returned `Continue` (and every one
\* whose `on_execute_start` ran) receives exactly one of `on_*_end` and
\* `on_*_cancelled`.
\*
\* One guard closes `N` open hooks in reverse (onion) order. The guards are
\* `RequestHooks`, `OwnedRequestHooks`, `ExecuteHooksRange`, the
\* subscription's `finish_request` / `cancel_request`, the
\* `RequestAction::Respond` loop of `start_request_mut` / `start_request_ref`,
\* and `RequestStartGuard` (src/instrumentation.rs, src/subscription.rs). They
\* all share `close_transition` and `close_hooks`.
\*
\* The environment is hostile: the request either completes (Finish) or its
\* future / stream is dropped (Cancel) at any point, and any hook call may
\* panic. A panic inside a close hook while the thread is already unwinding
\* aborts the process ("aborted"), so the properties are checked only for runs
\* that did not abort.
\*
\* `Variant` selects which code is modelled:
\*   "Fixed"    - close_transition / close_hooks: each hook is called inside
\*                `catch_unwind`; a panic in an end hook turns the remaining
\*                hooks' closes into cancels; the first payload is resumed
\*                once every hook is closed.
\*   "Borrowed" - RequestHooks before the fix: `finish` loops over
\*                `on_request_end` and forgets itself at the end; a panic
\*                drops the guard, whose `Drop` cancels all `started` hooks,
\*                including the ones already ended.
\*   "Disarmed" - OwnedRequestHooks / ExecuteHooksRange / finish_request /
\*                the Respond loop before the fix: the guard is disarmed
\*                (`closed = true`, `end_index = start`, `started = 0`)
\*                before the loop, so a panic leaves the rest unclosed.
\* In both as-is variants a panic in a cancel hook during a normal `Drop`
\* ends `Drop::drop` and leaves the rest unclosed.
\*
\* Transition(p, ev) is the exact table of `close_transition`, pinned on all
\* 16 (ClosePhase, CloseEvent) pairs by
\* `instrumentation::tests::close_transition_agrees_with_spec_on_every_pair`.
EXTENDS Naturals, Sequences

CONSTANTS N,          \* hooks open when the guard closes
          MaxPanics,  \* hook calls that may panic in one run
          Variant     \* "Fixed" | "Borrowed" | "Disarmed"

Phases  == {"Open", "Ending", "Cancelling", "Closed"}
Events  == {"Finish", "Cancel", "HookPanicked", "Drained"}
Actions == {"EndRest", "CancelRest", "Nothing"}

\* close_transition(phase, event) -> (phase', action). In Ending each hook
\* still open is ended, in Cancelling each is cancelled.
Transition(p, ev) ==
    CASE p = "Open" /\ ev = "Finish"                    -> <<"Ending", "EndRest">>
      [] p = "Open" /\ ev = "Cancel"                    -> <<"Cancelling", "CancelRest">>
      [] p = "Open" /\ ev = "HookPanicked"              -> <<"Open", "Nothing">>
      [] p \in {"Ending", "Cancelling"} /\ ev = "HookPanicked"
                                                       -> <<"Cancelling", "CancelRest">>
      [] p \in {"Open", "Ending", "Cancelling"} /\ ev = "Drained"
                                                       -> <<"Closed", "Nothing">>
      [] p = "Ending" /\ ev \in {"Finish", "Cancel"}     -> <<"Ending", "Nothing">>
      [] p = "Cancelling" /\ ev \in {"Finish", "Cancel"} -> <<"Cancelling", "Nothing">>
      [] p = "Closed"                                   -> <<"Closed", "Nothing">>

VARIABLES
    phase,     \* the guard's ClosePhase
    next,      \* hooks N-1 .. 0 still to be closed are 0..next-1 (pop before call)
    armed,     \* as-is: the guard's Drop still runs (RequestHooks not forgotten)
    closes,    \* per hook: the close calls it received, in order
    panics,    \* hook calls that panicked so far
    unwinding, \* a panic is propagating (as-is: through the guard's frames)
    payload,   \* Fixed: a caught panic waits to be resumed
    status     \* "running" | "returned" | "unwound" | "aborted"

vars == <<phase, next, armed, closes, panics, unwinding, payload, status>>

Hooks == 0..(N - 1)

TypeOK ==
    /\ phase \in Phases
    /\ next \in 0..N
    /\ armed \in BOOLEAN
    /\ closes \in [Hooks -> Seq({"end", "cancel"})]
    /\ panics \in 0..MaxPanics
    /\ unwinding \in BOOLEAN
    /\ payload \in BOOLEAN
    /\ status \in {"running", "returned", "unwound", "aborted"}

Init ==
    /\ phase = "Open"
    /\ next = N
    /\ armed = TRUE
    /\ closes = [h \in Hooks |-> <<>>]
    /\ panics = 0
    /\ unwinding = FALSE
    /\ payload = FALSE
    /\ status = "running"

\* ---------------------------------------------------------------- Fixed ---
\* close_hooks: pop the next open hook, call it under catch_unwind.

FixedBegin(ev) ==
    /\ Variant = "Fixed"
    /\ status = "running" /\ phase = "Open"
    /\ phase' = Transition(phase, ev)[1]
    /\ UNCHANGED <<next, armed, closes, panics, unwinding, payload, status>>

FixedCall(panicked) ==
    /\ Variant = "Fixed"
    /\ status = "running"
    /\ phase \in {"Ending", "Cancelling"}
    /\ next > 0
    /\ panicked => panics < MaxPanics
    /\ closes' = [closes EXCEPT ![next - 1] =
                     Append(@, IF phase = "Ending" THEN "end" ELSE "cancel")]
    /\ next' = next - 1
    /\ IF panicked
         THEN \* a panic while already unwinding aborts (Rust runtime)
              IF unwinding
                THEN /\ status' = "aborted"
                     /\ UNCHANGED <<phase, payload, panics>>
                ELSE /\ phase' = Transition(phase, "HookPanicked")[1]
                     /\ payload' = TRUE
                     /\ panics' = panics + 1
                     /\ UNCHANGED status
         ELSE UNCHANGED <<phase, payload, panics, status>>
    /\ UNCHANGED <<armed, unwinding>>

FixedDrain ==
    /\ Variant = "Fixed"
    /\ status = "running"
    /\ phase \in {"Ending", "Cancelling"}
    /\ next = 0
    /\ phase' = Transition(phase, "Drained")[1]
    /\ status' = IF payload \/ unwinding THEN "unwound" ELSE "returned"
    /\ UNCHANGED <<next, armed, closes, panics, unwinding, payload>>

\* The guard is dropped while the thread unwinds from a panic elsewhere (a
\* resolver): the guard is still Open and cancels everything.
FixedUnwindThrough ==
    /\ Variant = "Fixed"
    /\ status = "running" /\ phase = "Open" /\ ~unwinding
    /\ panics < MaxPanics
    /\ panics' = panics + 1
    /\ unwinding' = TRUE
    /\ phase' = Transition(phase, "Cancel")[1]
    /\ UNCHANGED <<next, armed, closes, payload, status>>

\* --------------------------------------------------------------- As-is ----
\* "Borrowed": finish loops without popping, Drop cancels 0..started.
\* "Disarmed": the guard is disarmed before the loop.

AsIsFinish ==
    /\ Variant # "Fixed"
    /\ status = "running" /\ phase = "Open"
    /\ phase' = "Ending"
    /\ armed' = (Variant = "Borrowed")
    /\ UNCHANGED <<next, closes, panics, unwinding, payload, status>>

AsIsCancel ==
    /\ Variant # "Fixed"
    /\ status = "running" /\ phase = "Open"
    /\ phase' = "Cancelling"
    /\ armed' = FALSE
    /\ UNCHANGED <<next, closes, panics, unwinding, payload, status>>

AsIsUnwindThrough ==
    /\ Variant # "Fixed"
    /\ status = "running" /\ phase = "Open" /\ ~unwinding
    /\ panics < MaxPanics
    /\ panics' = panics + 1
    /\ unwinding' = TRUE
    /\ phase' = "Cancelling"
    /\ armed' = FALSE
    /\ UNCHANGED <<next, closes, payload, status>>

AsIsCall(panicked) ==
    /\ Variant # "Fixed"
    /\ status = "running"
    /\ phase \in {"Ending", "Cancelling"}
    /\ next > 0
    /\ panicked => panics < MaxPanics
    /\ closes' = [closes EXCEPT ![next - 1] =
                     Append(@, IF phase = "Ending" THEN "end" ELSE "cancel")]
    /\ IF ~panicked
         THEN /\ next' = next - 1
              /\ UNCHANGED <<phase, armed, panics, unwinding, status>>
       ELSE IF unwinding
         THEN /\ status' = "aborted"
              /\ next' = next - 1
              /\ UNCHANGED <<phase, armed, panics, unwinding>>
       ELSE IF phase = "Ending" /\ armed
         THEN \* RequestHooks dropped by the unwind: Drop cancels all started
              \* hooks again from the top, including the ones already ended
              /\ phase' = "Cancelling"
              /\ next' = N
              /\ armed' = FALSE
              /\ panics' = panics + 1
              /\ unwinding' = TRUE
              /\ UNCHANGED status
         ELSE \* disarmed guard, or a panic out of Drop::drop: nothing more runs
              /\ status' = "unwound"
              /\ next' = next - 1
              /\ panics' = panics + 1
              /\ UNCHANGED <<phase, armed, unwinding>>
    /\ UNCHANGED payload

AsIsDrain ==
    /\ Variant # "Fixed"
    /\ status = "running"
    /\ phase \in {"Ending", "Cancelling"}
    /\ next = 0
    /\ phase' = "Closed"
    /\ status' = IF unwinding THEN "unwound" ELSE "returned"
    /\ UNCHANGED <<next, armed, closes, panics, unwinding, payload>>

Done == status # "running" /\ UNCHANGED vars

Next ==
    \/ FixedBegin("Finish") \/ FixedBegin("Cancel")
    \/ FixedCall(FALSE) \/ FixedCall(TRUE) \/ FixedDrain \/ FixedUnwindThrough
    \/ AsIsFinish \/ AsIsCancel \/ AsIsUnwindThrough
    \/ AsIsCall(FALSE) \/ AsIsCall(TRUE) \/ AsIsDrain
    \/ Done

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* No hook is closed twice (no `on_request_end` followed by
\* `on_request_cancelled`, no double end).
AtMostOneClose == \A h \in Hooks : Len(closes[h]) <= 1

\* Once the guard is done (returned or unwound, not aborted), every open hook
\* got exactly one close.
ExactlyOneClose ==
    status \in {"returned", "unwound"} => \A h \in Hooks : Len(closes[h]) = 1

\* A guard that returned normally ended every hook (no spurious cancel) when
\* it finished; one that was cancelled cancelled every hook.
NoCancelOnCleanFinish ==
    (status = "returned" /\ panics = 0 /\ closes[0] # <<>> /\ closes[0][1] = "end")
        => \A h \in Hooks : closes[h] = <<"end">>

\* Closes run outermost-last: once one hook was cancelled, no hook outer to
\* it is ended (a panic in an end hook cancels the rest).
EndsThenCancels ==
    \A h, g \in Hooks :
        (h > g /\ closes[h] = <<"cancel">>) => closes[g] # <<"end">>

\* The guard's phase is Closed exactly when it is done.
ClosedWhenDone == status \in {"returned", "unwound"} => phase = "Closed"

ProbeReturned       == status # "returned"
ProbeUnwoundEnding  == ~(status = "unwound" /\ \E h \in Hooks : closes[h] = <<"end">>
                                           /\ \E g \in Hooks : closes[g] = <<"cancel">>)
ProbeCancelled      == ~(status = "returned" /\ \A h \in Hooks : closes[h] = <<"cancel">>)
ProbeAborted        == status # "aborted"
=============================================================================
