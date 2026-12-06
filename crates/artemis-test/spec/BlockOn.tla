------------------------------ MODULE BlockOn ------------------------------
\* Model of `block_on` (src/runtime.rs): one thread runs an outer future F
\* to completion, parking while it is pending. F may itself call
\* `block_on` on an inner future G while it is polled (nested block_on on
\* the same thread). Each future registers its waker with the environment
\* (another thread, a channel, a timer) when it is pending; the
\* environment later fires it (wakes and drops it) or drops it without
\* waking (a future that can never complete: the stalled case). Anything
\* may also unpark the thread spuriously.
\*
\* The thread has one unpark token (`std::thread::park` / `unpark`): an
\* unpark while the thread is not parked makes the next `park` return at
\* once; several unparks before a park leave one token.
\*
\* `Fixes = FALSE` (asis/BlockOnAsIs.cfg) is `block_on` as PR #45 wrote it:
\*   loop { if poll is Ready { return } ; park() }
\* `Fixes = TRUE` (BlockOn.cfg) is the explicit machine
\* (`runtime::BlockState` / `runtime::transition`):
\*   - every `block_on` frame has its own `woken` flag, cleared before each
\*     poll and set by its waker before it unparks the thread; a pending
\*     poll is repolled at once when the flag is set, and a return from
\*     `park` repolls only when it is set (else checks again);
\*   - a pending future whose waker nobody else holds (the waker's
\*     reference count is down to `block_on`'s own two) and that was not
\*     woken can never complete: `block_on` panics ("stalled") instead of
\*     parking for ever. The count is read before the flag, with an
\*     acquire fence between them, so a waker that fired and was dropped
\*     is seen as woken (in the model a firing is one step).
\*
\* Checked:
\*   WakeNotLost        a parked frame whose waker fired has a token to wake
\*                      it (B-1: the inner frame consumed the outer
\*                      frame's token, the outer frame parked for ever).
\*   NoParkWithoutWaker (action) a frame decides to park only while
\*                      someone holds its waker (B-2: a future that can
\*                      never be woken hung the test instead of failing it).
\*   StallNoticed       (temporal) a waker dropped while its frame is
\*                      parked is noticed: the frame reports the stall.
\*   StallSound         `block_on` reports a stall only for a future whose
\*                      waker was dropped without firing.
\*   DoneMeansFired     F completed only after its event.
\*   Terminates         (temporal) with events firing or being dropped,
\*                      the thread always returns or reports the stall.
EXTENDS Naturals

CONSTANTS Fixes, MaxSpurious

VARIABLES
    pc,        \* the thread
    token,     \* the thread's unpark token
    woken,     \* [F, G] -> the frame's woken flag (Fixes only)
    ev,        \* [F, G] -> "none", "fired", "dropped"
    held,      \* [F, G] -> the environment holds the future's waker
    ready,     \* [F, G] -> the future saw its event on its last poll
    nested,    \* F calls block_on(G) inside its poll
    spurious   \* spurious unparks so far

vars == <<pc, token, woken, ev, held, ready, nested, spurious>>

Frames == {"F", "G"}
PCs == {"pollF", "pollG", "afterG", "parkG", "afterF", "parkF",
        "done", "stalledF", "stalledG"}
Final == {"done", "stalledF", "stalledG"}

TypeOK ==
    /\ pc \in PCs
    /\ token \in BOOLEAN
    /\ woken \in [Frames -> BOOLEAN]
    /\ ev \in [Frames -> {"none", "fired", "dropped"}]
    /\ held \in [Frames -> BOOLEAN]
    /\ ready \in [Frames -> BOOLEAN]
    /\ nested \in BOOLEAN
    /\ spurious \in 0..MaxSpurious

Init ==
    /\ pc = "pollF" /\ token = FALSE
    /\ woken = [x \in Frames |-> FALSE]
    /\ ev = [x \in Frames |-> "none"]
    /\ held = [x \in Frames |-> FALSE]
    /\ ready = [x \in Frames |-> FALSE]
    /\ nested \in BOOLEAN
    /\ spurious = 0

Unchanged(x) == UNCHANGED x

\* Poll frame x's future: it is ready if its event fired; otherwise it
\* registers its waker (clones it into the environment). Fixes: the
\* frame's flag is cleared before the poll.
PollStep(x, next) ==
    /\ ready' = [ready EXCEPT ![x] = (ev[x] = "fired")]
    /\ held' = [held EXCEPT ![x] = (ev[x] = "none")]
    /\ woken' = IF Fixes THEN [woken EXCEPT ![x] = FALSE] ELSE woken
    /\ pc' = next
    /\ UNCHANGED <<token, ev, nested, spurious>>

PollF == pc = "pollF" /\ PollStep("F", IF nested THEN "pollG" ELSE "afterF")
PollG == pc = "pollG" /\ PollStep("G", "afterG")

\* After a pending poll (or a return from park): repoll, park or stall.
\*   as is : park.
\*   fixed : woken -> repoll; nobody holds the waker -> stalled; else park.
After(x, done, poll, park, stalled) ==
    /\ IF ready[x] THEN pc' = done
       ELSE IF ~Fixes THEN pc' = park
       ELSE IF woken[x] THEN pc' = poll
       ELSE IF ~held[x] THEN pc' = stalled
       ELSE pc' = park
    /\ UNCHANGED <<token, woken, ev, held, ready, nested, spurious>>

AfterG == pc = "afterG" /\ After("G", "afterF", "pollG", "parkG", "stalledG")
AfterF == pc = "afterF" /\ After("F", "done", "pollF", "parkF", "stalledF")

\* `park()` returns once a token is there (consuming it).
\*   as is : repoll.
\*   fixed : check again (repoll only if this frame was woken).
Park(x, poll, after) ==
    /\ token
    /\ token' = FALSE
    /\ pc' = IF Fixes THEN after ELSE poll
    /\ UNCHANGED <<woken, ev, held, ready, nested, spurious>>

ParkG == pc = "parkG" /\ Park("G", "pollG", "afterG")
ParkF == pc = "parkF" /\ Park("F", "pollF", "afterF")

\* Fixed: the thread parks with a timeout (`park_timeout`) and checks again
\* when it returns without a token, so a waker dropped while it was parked
\* (which does not unpark it) is noticed. The timeout never repolls and
\* never ends the wait for a future that is still held: it is not a timer
\* on the future.
Recheck ==
    /\ Fixes /\ pc \in {"parkF", "parkG"} /\ ~token
    /\ pc' = IF pc = "parkF" THEN "afterF" ELSE "afterG"
    /\ UNCHANGED <<token, woken, ev, held, ready, nested, spurious>>

\* The environment fires a registered waker: sets the frame's flag
\* (fixed), unparks the thread and drops the waker.
Fire(x) ==
    /\ held[x] /\ ev[x] = "none"
    /\ ev' = [ev EXCEPT ![x] = "fired"]
    /\ held' = [held EXCEPT ![x] = FALSE]
    /\ woken' = IF Fixes THEN [woken EXCEPT ![x] = TRUE] ELSE woken
    /\ token' = TRUE
    /\ UNCHANGED <<pc, ready, nested, spurious>>

\* The environment drops the waker without waking it: the future can
\* never complete.
Drop(x) ==
    /\ held[x] /\ ev[x] = "none"
    /\ ev' = [ev EXCEPT ![x] = "dropped"]
    /\ held' = [held EXCEPT ![x] = FALSE]
    /\ UNCHANGED <<pc, token, woken, ready, nested, spurious>>

Spurious ==
    /\ spurious < MaxSpurious
    /\ spurious' = spurious + 1 /\ token' = TRUE
    /\ UNCHANGED <<pc, woken, ev, held, ready, nested>>

Thread == PollF \/ PollG \/ AfterG \/ AfterF \/ ParkG \/ ParkF \/ Recheck

Next ==
    \/ Thread
    \/ \E x \in Frames : Fire(x) \/ Drop(x)
    \/ Spurious
    \/ (pc \in Final /\ UNCHANGED vars)

\* The thread runs; every registered waker is eventually fired or dropped.
Spec == Init /\ [][Next]_vars /\ WF_vars(Thread)
        /\ \A x \in Frames : WF_vars(Fire(x) \/ Drop(x))

-----------------------------------------------------------------------------
WakeNotLost ==
    /\ (pc = "parkF" /\ ev["F"] = "fired") => token
    /\ (pc = "parkG" /\ ev["G"] = "fired") => token
\* Checked when the frame decides to park (a waker may be dropped later,
\* while it is parked: StallNoticed).
ParkDecision ==
    /\ (pc = "afterF" /\ ~ready["F"] /\ ~woken["F"] /\ ~held["F"]) => pc' /= "parkF"
    /\ (pc = "afterG" /\ ~ready["G"] /\ ~woken["G"] /\ ~held["G"]) => pc' /= "parkG"
NoParkWithoutWaker == [][ParkDecision]_vars
StallSound ==
    /\ pc = "stalledF" => ev["F"] = "dropped"
    /\ pc = "stalledG" => ev["G"] = "dropped"
DoneMeansFired == pc = "done" => ev["F"] = "fired"

Terminates == <>(pc \in Final)
StallNoticed ==
    /\ (pc = "parkF" /\ ev["F"] = "dropped") ~> pc = "stalledF"
    /\ (pc = "parkG" /\ ev["G"] = "dropped") ~> pc \in {"stalledG", "stalledF"}

ProbeNestedDone == ~(pc = "done" /\ nested)
ProbeParkedThenDone == ~(pc = "done" /\ spurious = 0 /\ ev["F"] = "fired" /\ ~nested)
ProbeStalledF == pc /= "stalledF"
ProbeStalledG == pc /= "stalledG"
ProbeSpuriousPark == ~(pc = "parkF" /\ spurious > 0 /\ ~token)
=============================================================================
