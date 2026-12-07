------------------------------- MODULE TraceTree -------------------------------
\* The `ftv1` trace tree (`TraceTree` in src/tracing/mod.rs) under the field
\* events artemis-core delivers for `{ a l { x y } }` where `l` is a list of
\* two items: fields a, l, l.0.x, l.0.y, l.1.x (l.1.y is left out to keep the
\* model small; it adds nothing l.0.y does not).
\*
\* artemis-core's contract (executor.rs): `on_field_end` runs when the
\* field's resolver returns, before its children are completed, so a child
\* starts only after its parent field ended. Siblings and list items resolve
\* concurrently and end in any order. Null propagation does not cancel
\* started siblings (JoinAll drains), so a field whose parent bubbled null
\* simply never starts. The trace is encoded once every started field has
\* ended (on_request_end). Cancellation emits nothing (TraceLifecycle.tla).
\*
\* The tree:
\*   start_field(p)  ensure_node(parent) + ensure_field_child_span: create any
\*                   missing node on the path (list index nodes and the field
\*                   itself) in root-to-leaf order at the end of the arena;
\*                   set start = end = now; last_started := p
\*   end_field(p)    if node_matches_path(last_started, p) use it, else
\*                   ensure_node(p); set end; last_started := parent(node)
\* `node_matches_path` walks the node's parent links comparing segments, so
\* it is "the node at last_started has path p" (pinned by the Rust test
\* tracing::tests::end_field_matches_every_interleaving, which drives the real
\* TraceTree through every interleaving of these events).
EXTENDS Naturals, FiniteSets

Fields == {"a", "l", "l0x", "l0y", "l1x"}
Paths == Fields \cup {"l0", "l1"}
Par == [p \in Paths |->
          CASE p \in {"a", "l"} -> "root"
            [] p \in {"l0", "l1"} -> "l"
            [] p \in {"l0x", "l0y"} -> "l0"
            [] p = "l1x" -> "l1"]
\* Root-to-p chain of paths below the root.
Chain(p) == IF Par[p] = "root" THEN {p}
            ELSE IF Par[Par[p]] = "root" THEN {Par[p], p}
            ELSE {Par[Par[p]], Par[p], p}
Depth(p) == Cardinality(Chain(p))
\* The field whose end lets p start.
ParentField(f) == IF Par[f] = "root" THEN "root" ELSE IF Par[f] \in Fields THEN Par[f] ELSE Par[Par[f]]

VARIABLES
    exec,      \* core: field -> "idle" | "running" | "done"
    node,      \* tree: path -> "absent" | "created" | "started" | "ended"
    idx,       \* tree: arena index (0 = root, -1 encoded as 0 when absent)
    nextIdx,
    hint,      \* last_started: a path, "root" or "none"
    endsOn,    \* path -> number of end events applied to that node
    emitted

vars == <<exec, node, idx, nextIdx, hint, endsOn, emitted>>

TypeOK ==
    /\ exec \in [Fields -> {"idle", "running", "done"}]
    /\ node \in [Paths -> {"absent", "created", "started", "ended"}]
    /\ idx \in [Paths -> 0..10] /\ nextIdx \in 1..10
    /\ hint \in Paths \cup {"root", "none"}
    /\ endsOn \in [Paths -> 0..2] /\ emitted \in BOOLEAN

Init ==
    /\ exec = [f \in Fields |-> "idle"]
    /\ node = [p \in Paths |-> "absent"] /\ idx = [p \in Paths |-> 0]
    /\ nextIdx = 1 /\ hint = "none"
    /\ endsOn = [p \in Paths |-> 0] /\ emitted = FALSE

\* ensure_node: append the missing nodes on the chain, shallowest first.
Missing(p) == {q \in Chain(p) : node[q] = "absent"}
Ensure(p, mark) ==
    LET m == Missing(p) IN
    /\ idx' = [q \in Paths |-> IF q \in m
                 THEN nextIdx + Cardinality({r \in m : Depth(r) < Depth(q)})
                 ELSE idx[q]]
    /\ nextIdx' = nextIdx + Cardinality(m)
    /\ node' = [q \in Paths |-> IF q = p THEN mark
                 ELSE IF q \in m THEN "created" ELSE node[q]]

\* executor.rs: InstStates::start, before the resolver runs.
Start(f) ==
    /\ ~emitted /\ exec[f] = "idle"
    /\ IF ParentField(f) = "root" THEN TRUE ELSE exec[ParentField(f)] = "done"
    /\ exec' = [exec EXCEPT ![f] = "running"]
    /\ Ensure(f, "started")
    /\ hint' = f
    /\ UNCHANGED <<endsOn, emitted>>

\* executor.rs: InstStates::end, when the resolver returned.
End(f) ==
    /\ exec[f] = "running"
    /\ exec' = [exec EXCEPT ![f] = "done"]
    /\ LET target == IF hint = f THEN f ELSE f   \* node_matches_path or ensure_node(path)
       IN /\ IF node[target] = "absent" THEN Ensure(target, "ended")
             ELSE /\ node' = [node EXCEPT ![target] = "ended"]
                  /\ UNCHANGED <<idx, nextIdx>>
          /\ endsOn' = [endsOn EXCEPT ![target] = @ + 1]
          /\ hint' = Par[target]
    /\ UNCHANGED emitted

\* on_request_end: every started field has ended.
Emit ==
    /\ ~emitted /\ \A f \in Fields : exec[f] /= "running"
    /\ emitted' = TRUE
    /\ UNCHANGED <<exec, node, idx, nextIdx, hint, endsOn>>

Terminated == emitted /\ UNCHANGED vars
Next == (\E f \in Fields : Start(f) \/ End(f)) \/ Emit \/ Terminated
Spec == Init /\ [][Next]_vars /\ WF_vars(Emit) /\ \A f \in Fields : WF_vars(End(f))

\* Every end lands on the node of its own field, exactly once.
EndOnItsNode == \A p \in Paths : endsOn[p] = IF p \in Fields /\ exec[p] = "done" THEN 1 ELSE 0
\* An end never creates a node: the field's node exists from its start.
EndNeverCreates == \A f \in Fields : exec[f] = "done" => node[f] = "ended"
\* The emitted tree has no field node without an end time.
EmittedFieldsEnded == emitted => \A p \in Paths : node[p] /= "started"
\* Index nodes carry no field data.
IndexNodesNeverStarted == \A p \in {"l0", "l1"} : node[p] \in {"absent", "created"}
\* The encoder's assumption (TraceEncoder.tla `Ordered`): a child's arena
\* index is greater than its parent's.
ChildAfterParent ==
    \A p \in Paths : node[p] /= "absent" =>
        IF Par[p] = "root" THEN TRUE ELSE node[Par[p]] /= "absent" /\ idx[Par[p]] < idx[p]
\* Arena indices are distinct.
IndicesDistinct ==
    \A p, q \in Paths : p /= q /\ node[p] /= "absent" /\ node[q] /= "absent" => idx[p] /= idx[q]
Finishes == <>emitted

ProbeItemsOutOfOrder == ~(exec["l1x"] = "done" /\ exec["l0x"] = "running")
ProbeSiblingsInterleaved == ~(exec["l0x"] = "running" /\ exec["l0y"] = "running" /\ hint = "l0y")
ProbeHintMissed == ~(\E f \in Fields : exec[f] = "running" /\ hint /= f /\ hint /= "none")
ProbeSecondItemCreatedFirst == ~(node["l1"] /= "absent" /\ node["l0"] = "absent")
ProbeEmittedPartial == ~(emitted /\ exec["l1x"] = "idle" /\ exec["l0x"] = "done")
ProbeEmittedAll == ~(emitted /\ \A f \in Fields : exec[f] = "done")
=============================================================================
