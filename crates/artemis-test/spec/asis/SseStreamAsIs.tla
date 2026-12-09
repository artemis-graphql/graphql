--------------------------- MODULE SseStreamAsIs ---------------------------
\* As-is model of `SseStream` (`crates/artemis-test/src/http.rs:761-908`)
\* with both `next_response()` and `next_event()` / `rest()`.
\*
\* Copies the real guards and writes verbatim:
\* - `next_response` (`http.rs:869`) returns `None` immediately on `Complete`
\*   with `state = "completed"` instead of draining the body to EOF.
\* - `next_response` (`http.rs:843-894`) is not fused at `Ended`: polling it
\*   again hits `sse_transition(Ended, End)` (`http.rs:881`) and panics.
\* - `next_event` / `next_item` (`http.rs:801-833`) advances `rd` (body +
\*   decoder) without updating `state`.
EXTENDS Naturals, Sequences

CONSTANTS MaxItems

VARIABLES written, bodyEnded, partial, rd, state, panicked, panicKind, returnedNone, usedRaw

vars == <<written, bodyEnded, partial, rd, state, panicked, panicKind, returnedNone, usedRaw>>

Items == {"comment", "next", "complete", "other"}
States == {"open", "completed", "ended"}
PanicKinds == {"none", "withoutComplete", "afterComplete", "otherEvent", "alreadyEnded", "partial"}

Init ==
    /\ written = <<>>
    /\ bodyEnded = FALSE
    /\ partial = FALSE
    /\ rd = 0
    /\ state = "open"
    /\ panicked = FALSE
    /\ panicKind = "none"
    /\ returnedNone = FALSE
    /\ usedRaw = FALSE

\* Environment: server writes any SSE item while body is open.
ServerWrite(item) ==
    /\ ~bodyEnded
    /\ Len(written) < MaxItems
    /\ written' = Append(written, item)
    /\ UNCHANGED <<bodyEnded, partial, rd, state, panicked, panicKind, returnedNone, usedRaw>>

\* Environment: HTTP body ends (cleanly or cut inside a partial frame).
ServerEnd ==
    /\ ~bodyEnded
    /\ bodyEnded' = TRUE
    /\ partial' \in BOOLEAN
    /\ UNCHANGED <<written, rd, state, panicked, panicKind, returnedNone, usedRaw>>

\* `SseStream::next_event` / `next_item` (`http.rs:801-833`):
\* advances `rd` (body/decoder) and checks `decoder.finish()` at EOF,
\* but NEVER reads or updates `state` (`http.rs:767`).
NextEvent ==
    /\ ~panicked
    /\ usedRaw' = TRUE
    /\ IF rd < Len(written)
       THEN /\ rd' = rd + 1
            /\ UNCHANGED <<written, bodyEnded, partial, state, panicked, panicKind, returnedNone>>
       ELSE /\ bodyEnded
            /\ IF partial
               THEN /\ panicked' = TRUE
                    /\ panicKind' = "partial"
                    /\ UNCHANGED <<written, bodyEnded, partial, rd, state, returnedNone>>
               ELSE UNCHANGED <<written, bodyEnded, partial, rd, state, panicked, panicKind, returnedNone>>

\* `SseStream::next_response` (`http.rs:843-894`):
\* No guard for `state = "ended"` before polling.
\* On `Complete` (`http.rs:869`), transitions to `"completed"` and returns `None` immediately.
NextResponse ==
    /\ ~panicked
    /\ IF rd < Len(written)
       THEN LET item == written[rd + 1] IN
            /\ rd' = rd + 1
            /\ CASE state = "open" /\ item \in {"comment", "next"} ->
                     UNCHANGED <<state, panicked, panicKind, returnedNone>>
                 [] state = "open" /\ item = "complete" ->
                     \* http.rs:869: returns None while state = Completed (does not drain to EOF)
                     /\ state' = "completed"
                     /\ returnedNone' = TRUE
                     /\ UNCHANGED <<panicked, panicKind>>
                 [] state = "open" /\ item = "other" ->
                     /\ panicked' = TRUE
                     /\ panicKind' = "otherEvent"
                     /\ UNCHANGED <<state, returnedNone>>
                 [] state = "completed" ->
                     /\ panicked' = TRUE
                     /\ panicKind' = "afterComplete"
                     /\ UNCHANGED <<state, returnedNone>>
                 [] state = "ended" ->
                     /\ panicked' = TRUE
                     /\ panicKind' = "alreadyEnded"
                     /\ UNCHANGED <<state, returnedNone>>
            /\ UNCHANGED <<written, bodyEnded, partial, usedRaw>>
       ELSE /\ bodyEnded
            /\ IF partial
               THEN /\ panicked' = TRUE
                    /\ panicKind' = "partial"
                    /\ UNCHANGED <<written, bodyEnded, partial, rd, state, returnedNone, usedRaw>>
               ELSE CASE state = "open" ->
                          /\ panicked' = TRUE
                          /\ panicKind' = "withoutComplete"
                          /\ UNCHANGED <<written, bodyEnded, partial, rd, state, returnedNone, usedRaw>>
                      [] state = "completed" ->
                          /\ state' = "ended"
                          /\ returnedNone' = TRUE
                          /\ UNCHANGED <<written, bodyEnded, partial, rd, panicked, panicKind, usedRaw>>
                      [] state = "ended" ->
                          \* http.rs:881: sse_transition(Ended, End) -> Err("the body already ended")
                          /\ panicked' = TRUE
                          /\ panicKind' = "alreadyEnded"
                          /\ UNCHANGED <<written, bodyEnded, partial, rd, state, returnedNone, usedRaw>>

Next ==
    \/ \E item \in Items : ServerWrite(item)
    \/ ServerEnd
    \/ NextEvent
    \/ NextResponse

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
ValidGraphQLBody ==
    /\ bodyEnded
    /\ ~partial
    /\ Len(written) >= 1
    /\ written[Len(written)] = "complete"
    /\ \A k \in 1..(Len(written) - 1) : written[k] \in {"comment", "next"}

TypeOK ==
    /\ state \in States
    /\ panicKind \in PanicKinds
    /\ rd \in 0..Len(written)
    /\ bodyEnded \in BOOLEAN
    /\ partial \in BOOLEAN
    /\ panicked \in BOOLEAN
    /\ returnedNone \in BOOLEAN
    /\ usedRaw \in BOOLEAN

\* Bug 1: `next_response()` returning `None` must mean the whole body was valid GraphQL-over-SSE.
AcceptedMeansValid == (returnedNone /\ bodyEnded) => ValidGraphQLBody

\* Bug 2: polling `next_response()` again after `Ended` must be fused, never panic "alreadyEnded".
FusedAfterEnd == panicKind /= "alreadyEnded"

\* Bug 3: a valid GraphQL-over-SSE body must not cause a false panic when mixing `next_event` and `next_response`.
ValidBodyNoFalsePanic == ValidGraphQLBody => (panicKind /= "withoutComplete")

ProbeValidAccepted == ~(returnedNone /\ ValidGraphQLBody /\ rd = Len(written))
ProbeRawUsed == ~(usedRaw /\ bodyEnded /\ rd = Len(written))
=============================================================================
