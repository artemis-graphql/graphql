----------------------------- MODULE TraceEncoder -----------------------------
\* The two passes of `encode_trace` (src/tracing/proto.rs) over every trace
\* tree of N arena nodes. Node 1 is the root (arena index 0); a node's
\* children are its intrusive child list, which `TraceTree::push_child`
\* appends to, so siblings are in ascending arena order.
\*
\* Pass 1 scans the arena in reverse and sums each node's children's
\* `encoded_len`. It is only right if every child has a larger arena index
\* than its parent: `Ordered` (push_child always appends a child after its
\* parent exists, so the code has it; nothing in the types does). With
\* `Ordered = FALSE` (TraceEncoderUnordered.cfg) the checker shows the scan
\* reading a child's length before computing it.
\*
\* Pass 2 emits nodes in pre-order with a stack of pending siblings split into
\* an inline array of `Inline` slots (64 in the code) and an overflow Vec
\* used once the array is full; pops take the overflow first. The model uses
\* Inline = 1 so trees of depth 3 already overflow.
EXTENDS Naturals, Sequences

CONSTANTS N, Inline, Ordered

Nodes == 1..N
NONE == 0

VARIABLES parentOf, pass, k, len, done, next, inl, ovf, out

vars == <<parentOf, pass, k, len, done, next, inl, ovf, out>>

RECURSIVE Reaches(_, _)
Reaches(n, d) == IF n = 1 THEN TRUE ELSE IF d = 0 THEN FALSE ELSE Reaches(parentOf[n], d - 1)

FirstChild(n) == IF \E c \in 2..N : parentOf[c] = n
                 THEN CHOOSE c \in 2..N : parentOf[c] = n /\ \A d \in 2..N : parentOf[d] = n => c <= d
                 ELSE NONE
NextSibling(n) == IF n = 1 THEN NONE ELSE
                  IF \E c \in (n + 1)..N : parentOf[c] = parentOf[n]
                  THEN CHOOSE c \in (n + 1)..N : parentOf[c] = parentOf[n]
                         /\ \A d \in (n + 1)..N : parentOf[d] = parentOf[n] => c <= d
                  ELSE NONE

RECURSIVE Size(_), Pre(_), Kids(_, _), KidsLen(_, _)
\* The encoded length of a node, abstracted to its subtree's node count.
Size(n) == 1 + KidsLen(n, 2)
KidsLen(n, i) == IF i > N THEN 0 ELSE (IF parentOf[i] = n THEN Size(i) ELSE 0) + KidsLen(n, i + 1)
Pre(n) == <<n>> \o Kids(n, 2)
Kids(n, i) == IF i > N THEN <<>> ELSE (IF parentOf[i] = n THEN Pre(i) ELSE <<>>) \o Kids(n, i + 1)

\* The tree is built one node at a time (pass 0) so the checker never
\* enumerates all N^(N-1) parent functions at once.
ParentChoices(b) == IF Ordered THEN 1..(b - 1) ELSE Nodes \ {b}

Init ==
    /\ parentOf = [i \in 2..N |-> 1]
    /\ pass = 0 /\ k = 2
    /\ len = [n \in Nodes |-> 0] /\ done = [n \in Nodes |-> FALSE]
    /\ next = NONE /\ inl = <<>> /\ ovf = <<>> /\ out = <<>>

\* proto.rs pass 1: `for idx in (0..nodes.len()).rev()`, summing the
\* children's `encoded_len` (whatever it is at that point).
Build ==
    /\ pass = 0 /\ k <= N
    /\ \E p \in ParentChoices(k) : parentOf' = [parentOf EXCEPT ![k] = p]
    /\ k' = k + 1
    /\ UNCHANGED <<pass, len, done, next, inl, ovf, out>>

\* Every node reaches the root (no cycle): start encoding. A cyclic parent
\* function is not a tree and is dropped (Rejected).
Built ==
    /\ pass = 0 /\ k > N /\ \A i \in 2..N : Reaches(i, N)
    /\ pass' = 1 /\ k' = N
    /\ UNCHANGED <<parentOf, len, done, next, inl, ovf, out>>
Rejected == pass = 0 /\ k > N /\ ~\A i \in 2..N : Reaches(i, N)

ReadKids(n, i) == IF i > N THEN 0 ELSE (IF parentOf[i] = n THEN len[i] ELSE 0)
RECURSIVE SumKids(_, _)
SumKids(n, i) == IF i > N THEN 0 ELSE ReadKids(n, i) + SumKids(n, i + 1)
\* A child whose length is read before it was computed.
StaleRead(n) == \E c \in 2..N : parentOf[c] = n /\ ~done[c]

Pass1 ==
    /\ pass = 1 /\ k >= 1
    /\ len' = [len EXCEPT ![k] = 1 + SumKids(k, 2)]
    /\ done' = [done EXCEPT ![k] = TRUE]
    /\ IF k = 1 THEN pass' = 2 /\ next' = FirstChild(1) ELSE UNCHANGED <<pass, next>>
    /\ k' = k - 1
    /\ UNCHANGED <<parentOf, inl, ovf, out>>

\* proto.rs pass 2, one loop iteration.
Push(s) == IF Len(inl) < Inline THEN inl' = Append(inl, s) /\ UNCHANGED ovf
           ELSE ovf' = Append(ovf, s) /\ UNCHANGED inl
Pass2 ==
    /\ pass = 2 /\ next /= NONE
    /\ out' = Append(out, next)
    /\ LET sib == NextSibling(next)
           fc == FirstChild(next) IN
       IF fc /= NONE
       THEN /\ IF sib /= NONE THEN Push(sib) ELSE UNCHANGED <<inl, ovf>>
            /\ next' = fc
       ELSE IF sib /= NONE
       THEN next' = sib /\ UNCHANGED <<inl, ovf>>
       ELSE IF ovf /= <<>>
       THEN next' = ovf[Len(ovf)] /\ ovf' = SubSeq(ovf, 1, Len(ovf) - 1) /\ UNCHANGED inl
       ELSE IF inl /= <<>>
       THEN next' = inl[Len(inl)] /\ inl' = SubSeq(inl, 1, Len(inl) - 1) /\ UNCHANGED ovf
       ELSE next' = NONE /\ UNCHANGED <<inl, ovf>>
    /\ UNCHANGED <<parentOf, pass, k, len, done>>

Finished == pass = 2 /\ next = NONE
Terminated == (Finished \/ Rejected) /\ UNCHANGED vars

Next == Build \/ Built \/ Pass1 \/ Pass2 \/ Terminated
Spec == Init /\ [][Next]_vars /\ WF_vars(Build) /\ WF_vars(Built)
        /\ WF_vars(Pass1) /\ WF_vars(Pass2)

TypeOK ==
    /\ pass \in 0..2 /\ k \in 0..(N + 1) /\ next \in 0..N
    /\ len \in [Nodes -> Nat] /\ done \in [Nodes -> BOOLEAN]

\* Pass 1 never reads a child's length before computing it, and ends with
\* every node's true length.
NoStaleRead == pass = 1 /\ k >= 1 => ~StaleRead(k)
LengthsRight == pass = 2 => \A n \in Nodes : len[n] = Size(n)
\* Pass 2 writes exactly the pre-order (root's own fields are written first,
\* outside the loop).
EmitsPreOrder == Finished => <<1>> \o out = Pre(1)
\* Overflow only holds entries while the inline array is full, so the two
\* together are one stack.
OverflowOnlyWhenFull == ovf /= <<>> => Len(inl) = Inline
Finishes == <>(Finished \/ Rejected)

ProbeOverflowUsed == ~(Len(ovf) >= 1)
ProbeOverflowTwo == ~(Len(ovf) >= 2)
ProbeDeepChain == ~(Finished /\ \A i \in 2..N : parentOf[i] = i - 1)
ProbeWide == ~(Finished /\ \A i \in 2..N : parentOf[i] = 1)
=============================================================================
