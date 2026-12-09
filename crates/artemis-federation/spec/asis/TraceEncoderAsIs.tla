--------------------------- MODULE TraceEncoderAsIs ---------------------------
\* As-is model of `encode_trace` Pass 1 bottom-up parent accumulation in
\* `crates/artemis-federation/src/tracing/proto.rs:750-785`.
\*
\* Pass 1 accumulates each node's length into `nodes[parent].encoded_len` in
\* reverse arena order, assuming every node started with `encoded_len == 0`
\* (only checked by `debug_assert!`, proto.rs:759-762). Because Pass 2 does
\* not reset `encoded_len` back to 0 (proto.rs:814-844), encoding the same
\* `nodes` slice a second time (e.g., in release mode) corrupts every node's
\* encoded length.
EXTENDS Naturals, Sequences

CONSTANTS N

Nodes == 1..N

VARIABLES parentOf, runs, pass, k, len, done

vars == <<parentOf, runs, pass, k, len, done>>

RECURSIVE Size(_), KidsLen(_, _)
Size(n) == 1 + KidsLen(n, 2)
KidsLen(n, i) == IF i > N THEN 0 ELSE (IF parentOf[i] = n THEN Size(i) ELSE 0) + KidsLen(n, i + 1)

Init ==
    /\ parentOf = [i \in 2..N |-> 1]
    /\ runs = 0
    /\ pass = 0 /\ k = 2
    /\ len = [n \in Nodes |-> 0]
    /\ done = [n \in Nodes |-> FALSE]

Build ==
    /\ pass = 0 /\ k <= N
    /\ \E p \in 1..(k - 1) : parentOf' = [parentOf EXCEPT ![k] = p]
    /\ k' = k + 1
    /\ UNCHANGED <<runs, pass, len, done>>

StartRun ==
    /\ ((pass = 0 /\ k > N) \/ (pass = 2 /\ runs < 2))
    /\ runs' = runs + 1
    /\ pass' = 1
    /\ k' = N
    /\ done' = [n \in Nodes |-> FALSE]
    \* As-is: `encode_trace` leaves `len` dirty from run 1 (no reset).
    /\ UNCHANGED <<parentOf, len>>

\* proto.rs:770-784: bottom-up accumulation into parent
Pass1 ==
    /\ pass = 1 /\ k >= 1
    /\ LET nodeLen == len[k] + 1 IN
       IF k > 1 THEN
         LET p == parentOf[k] IN
         /\ len' = [len EXCEPT ![k] = nodeLen, ![p] = @ + nodeLen]
         /\ done' = [done EXCEPT ![k] = TRUE]
         /\ k' = k - 1
         /\ UNCHANGED pass
       ELSE
         /\ len' = [len EXCEPT ![1] = nodeLen]
         /\ done' = [done EXCEPT ![1] = TRUE]
         /\ k' = 0
         /\ pass' = 2
    /\ UNCHANGED <<parentOf, runs>>

Terminated == pass = 2 /\ runs = 2 /\ UNCHANGED vars

Next == Build \/ StartRun \/ Pass1 \/ Terminated
Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ runs \in 0..2 /\ pass \in 0..2 /\ k \in 0..(N + 1)
    /\ len \in [Nodes -> Nat] /\ done \in [Nodes -> BOOLEAN]

LengthsRight == pass = 2 => \A n \in Nodes : len[n] = Size(n)

ProbeFirstRunDone == ~(pass = 2 /\ runs = 1)
ProbeSecondRunStarted == ~(pass = 1 /\ runs = 2)
=============================================================================
