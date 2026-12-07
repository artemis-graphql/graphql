------------------------ MODULE LocalContextTreeAsIs ------------------------
\* As-is model of `LocalContextUpdate`, `LocalContextTree`, `ResolvedValue`,
\* and `WithLocal::into_resolve_output` BEFORE the explicit state-machine
\* refactor (commit f89a059, PR #71 `feat/local-context`).
\*
\* Models exact guards and writes from:
\*   - crates/artemis-core/src/local_context.rs:
\*       LocalContext::apply             (L214-L237)
\*       LocalContextUpdate::and_with_arc (L311-L343)
\*       LocalContextUpdate::compose     (L346-L391)
\*       LocalContextTree::list          (L424-L430)
\*       LocalContextTree::wrap          (L433-L448)
\*       LocalContextTree::split_for_value (L453-L461)
\*       ResolvedValue::with_update / replace_local / clear_local (L522-L553)
\*   - crates/artemis-server/src/local.rs:
\*       WithLocal::into_resolve_output  (L215-L224)
\*
\* Bounds:
\*   - 2 concrete Rust TypeIds ("A", "B")
\*   - Value domain {0, 1, 2, 3} where 0 = absent, 1 = base request value,
\*     2 = initial/inner value, 3 = applied/outer value
\*   - 2 list items (indices 1..2)
\*   - Up to MaxSteps = 2 sequential operations
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MaxSteps

Keys == {"A", "B"}
Vals == {0, 1, 2, 3}
EmptyCtx == [k \in Keys |-> 0]
BaseCtx  == [A |-> 1, B |-> 1]

\* Domain (present keys) of an entry map.
Dom(m) == {k \in Keys : m[k] # 0}

\* Constructors matching LocalContextUpdate variants (local_context.rs:249-262).
ExtOne(k, v)  == [kind |-> "ExtendOne",  key |-> k, val |-> v, entries |-> EmptyCtx, ctx |-> EmptyCtx]
ExtMany(m)    == [kind |-> "ExtendMany", key |-> "A", val |-> 0, entries |-> m, ctx |-> EmptyCtx]
Repl(c)       == [kind |-> "Replace",    key |-> "A", val |-> 0, entries |-> EmptyCtx, ctx |-> c]

\* Finite set of updates an actor / wrapper / WithLocal can supply.
ActionUpdates == {
    ExtOne("A", 3),
    ExtOne("B", 3),
    ExtMany([A |-> 3, B |-> 3]),
    ExtMany([A |-> 3, B |-> 0]),   \* 1-entry ExtendMany (constructible: pub variant)
    ExtMany([A |-> 0, B |-> 0]),   \* 0-entry empty ExtendMany (constructible: pub variant)
    Repl(EmptyCtx),                \* clear_local() / WithLocal::clear()
    Repl([A |-> 0, B |-> 3])       \* replace_local(fresh) / WithLocal::replace_with()
}

\* Constructors matching Option<Box<LocalContextTree>> (local_context.rs:398-410).
NoTree                  == [kind |-> "None",   update |-> ExtMany(EmptyCtx), hasItems |-> FALSE, items |-> <<>>]
ScopedNoItems(u)        == [kind |-> "Scoped", update |-> u,                 hasItems |-> FALSE, items |-> <<>>]
ScopedWithItems(u, its) == [kind |-> "Scoped", update |-> u,                 hasItems |-> TRUE,  items |-> its]
ListTree(its)           == [kind |-> "List",   update |-> ExtMany(EmptyCtx), hasItems |-> TRUE,  items |-> its]

\* ---------------------------------------------------------------------------
\* EXACT AS-IS CODE OPERATIONS
\* ---------------------------------------------------------------------------

\* LocalContext::apply (local_context.rs:214-237)
ApplyUpd(c, u) ==
    IF u.kind = "ExtendOne" THEN [c EXCEPT ![u.key] = u.val]
    ELSE IF u.kind = "ExtendMany" THEN
        [k \in Keys |-> IF u.entries[k] # 0 THEN u.entries[k] ELSE c[k]]
    ELSE \* Replace
        u.ctx

\* LocalContextUpdate::compose(inner, outer) (local_context.rs:346-391)
\* Applies `outer` on top of `inner`.
ComposeAsIs(inner, outer) ==
    IF outer.kind = "Replace" THEN
        outer
    ELSE IF inner.kind = "Replace" THEN
        Repl(ApplyUpd(inner.ctx, outer))
    ELSE IF inner.kind = "ExtendOne" /\ outer.kind = "ExtendOne" THEN
        IF inner.key = outer.key THEN
            outer
        ELSE
            ExtMany([k \in Keys |->
                IF k = outer.key THEN outer.val
                ELSE IF k = inner.key THEN inner.val
                ELSE 0])
    ELSE IF inner.kind = "ExtendOne" /\ outer.kind = "ExtendMany" THEN
        \* local_context.rs:372-379: ALWAYS returns ExtendMany (even if len = 1!)
        ExtMany([k \in Keys |->
            IF outer.entries[k] # 0 THEN outer.entries[k]
            ELSE IF k = inner.key THEN inner.val
            ELSE 0])
    ELSE IF inner.kind = "ExtendMany" /\ outer.kind = "ExtendOne" THEN
        \* local_context.rs:380-383: ALWAYS returns ExtendMany (even if len = 1!)
        ExtMany([inner.entries EXCEPT ![outer.key] = outer.val])
    ELSE \* ExtendMany + ExtendMany (local_context.rs:384-389)
        ExtMany([k \in Keys |->
            IF outer.entries[k] # 0 THEN outer.entries[k]
            ELSE inner.entries[k]])

\* LocalContextUpdate::and_with_arc (local_context.rs:311-343)
AndWithAsIs(prev, k, v) ==
    IF prev.kind = "ExtendOne" THEN
        IF prev.key = k THEN ExtOne(k, v)
        ELSE ExtMany([x \in Keys |-> IF x = k THEN v ELSE IF x = prev.key THEN prev.val ELSE 0])
    ELSE IF prev.kind = "ExtendMany" THEN
        \* local_context.rs:331-334: ALWAYS returns ExtendMany (even if prev was empty!)
        ExtMany([prev.entries EXCEPT ![k] = v])
    ELSE \* Replace
        Repl([prev.ctx EXCEPT ![k] = v])

\* LocalContextTree::list (local_context.rs:424-430)
ListAsIs(its) ==
    IF \E i \in 1..Len(its) : its[i].kind # "None"
    THEN ListTree(its)
    ELSE NoTree

\* LocalContextTree::wrap(outer, inner) (local_context.rs:433-448)
WrapAsIs(outer, inner) ==
    IF inner.kind = "None" THEN
        ScopedNoItems(outer)
    ELSE IF inner.kind = "List" THEN
        \* local_context.rs:439-442: puts `outer` at list level, KEEPS items!
        ScopedWithItems(outer, inner.items)
    ELSE \* Scoped (local_context.rs:443-446): composes `outer` on top of `inner.update`, KEEPS items!
        IF inner.hasItems
        THEN ScopedWithItems(ComposeAsIs(inner.update, outer), inner.items)
        ELSE ScopedNoItems(ComposeAsIs(inner.update, outer))

\* Evaluation of a LocalContextTree at node level and item i (split_for_value, L453-L461).
EvalTreeNode(t, b) ==
    IF t.kind = "Scoped" THEN ApplyUpd(b, t.update)
    ELSE b

EvalTreeItem(t, b, i) ==
    LET nodeCtx == EvalTreeNode(t, b) IN
    IF t.hasItems /\ i <= Len(t.items)
    THEN EvalTreeNode(t.items[i], nodeCtx)
    ELSE nodeCtx

\* ---------------------------------------------------------------------------
\* REFERENCE SEMANTICS (intended algebraic rules)
\* ---------------------------------------------------------------------------
\* - "RvUpdate" (ResolvedValue::with_update / with_local / replace_local / clear_local):
\*     right action -- applies `u` ON TOP OF the resolved value's node AND every item:
\*       eval(T . u, base, p) = eval(T, base, p).apply(u)
\* - "WithLocalWrap" (WithLocal::new/replace/clear(inner).into_resolve_output()):
\*     left action -- `u` is the enclosing lexical scope around `inner`:
\*       eval(u . T, base, p) = eval(T, base.apply(u), p)
\* - "AndWith" (LocalContextUpdate::and_with_arc on a single-node update):
\*     equivalent to RvUpdate(ExtendOne(k, v)) on a Scoped non-list node.

RECURSIVE EvalRefNode(_, _, _)
EvalRefNode(initT, opSeq, b) ==
    IF Len(opSeq) = 0 THEN EvalTreeNode(initT, b)
    ELSE
        LET last == opSeq[Len(opSeq)]
            prev == SubSeq(opSeq, 1, Len(opSeq) - 1)
        IN IF last.op = "WithLocalWrap"
           THEN EvalRefNode(initT, prev, ApplyUpd(b, last.u))
           ELSE ApplyUpd(EvalRefNode(initT, prev, b), last.u)

RECURSIVE EvalRefItem(_, _, _, _)
EvalRefItem(initT, opSeq, b, i) ==
    IF Len(opSeq) = 0 THEN EvalTreeItem(initT, b, i)
    ELSE
        LET last == opSeq[Len(opSeq)]
            prev == SubSeq(opSeq, 1, Len(opSeq) - 1)
        IN IF last.op = "WithLocalWrap"
           THEN EvalRefItem(initT, prev, ApplyUpd(b, last.u), i)
           ELSE ApplyUpd(EvalRefItem(initT, prev, b, i), last.u)

\* Canonical predicates for LocalContextUpdate and LocalContextTree.
IsCanonicalUpdate(u) ==
    u.kind = "ExtendMany" => Cardinality(Dom(u.entries)) >= 2

IsCanonicalLeaf(t) ==
    \/ t.kind = "None"
    \/ (t.kind = "Scoped" /\ ~t.hasItems /\ IsCanonicalUpdate(t.update))

IsCanonicalTree(t) ==
    IF t.kind = "None" THEN TRUE
    ELSE IF t.kind = "List" THEN
        /\ Len(t.items) > 0
        /\ \E i \in 1..Len(t.items) : t.items[i].kind # "None"
        /\ \A i \in 1..Len(t.items) : IsCanonicalLeaf(t.items[i])
    ELSE \* Scoped
        /\ IsCanonicalUpdate(t.update)
        /\ t.hasItems =>
            (/\ Len(t.items) > 0
             /\ \E i \in 1..Len(t.items) : t.items[i].kind # "None"
             /\ \A i \in 1..Len(t.items) : IsCanonicalLeaf(t.items[i]))

\* ---------------------------------------------------------------------------
\* STATE MACHINE
\* ---------------------------------------------------------------------------

\* Representative initial trees produced by plain values, WithLocal, or Vec<WithLocal>.
InitTrees == {
    NoTree,
    ScopedNoItems(ExtOne("A", 2)),
    ScopedNoItems(Repl(EmptyCtx)),
    ListAsIs(<<ScopedNoItems(ExtOne("A", 2)), NoTree>>),
    ListAsIs(<<ScopedNoItems(Repl(EmptyCtx)), ScopedNoItems(ExtOne("B", 2))>>),
    ListAsIs(<<ScopedNoItems(ExtMany(EmptyCtx)), NoTree>>)
}

VARIABLES
    initTree,   \* initial LocalContextTree before ops
    tree,       \* current LocalContextTree maintained by as-is code
    ops,        \* sequence of operations applied (for reference semantics)
    step        \* model-only step bound (0..MaxSteps)

vars == <<initTree, tree, ops, step>>

Init ==
    /\ initTree \in InitTrees
    /\ tree = initTree
    /\ ops = <<>>
    /\ step = 0

\* ResolvedValue::with_update / with_local / replace_local / clear_local
\* (local_context.rs:522-553)
RvWithUpdate(u) ==
    /\ step < MaxSteps
    /\ tree' = WrapAsIs(u, tree)
    /\ ops' = Append(ops, [op |-> "RvUpdate", u |-> u])
    /\ step' = step + 1
    /\ UNCHANGED initTree

\* WithLocal<T>::into_resolve_output (local.rs:215-224)
\* Today calls out.with_update(update) -> LocalContextTree::wrap(update, out.local_context).
WrapWithLocal(u) ==
    /\ step < MaxSteps
    /\ tree' = WrapAsIs(u, tree)
    /\ ops' = Append(ops, [op |-> "WithLocalWrap", u |-> u])
    /\ step' = step + 1
    /\ UNCHANGED initTree

\* LocalContextUpdate::and_with_arc on a single Scoped update (local_context.rs:311-343).
UpdateAndWith(k) ==
    /\ step < MaxSteps
    /\ tree.kind = "Scoped" /\ ~tree.hasItems
    /\ tree' = ScopedNoItems(AndWithAsIs(tree.update, k, 3))
    /\ ops' = Append(ops, [op |-> "AndWith", u |-> ExtOne(k, 3)])
    /\ step' = step + 1
    /\ UNCHANGED initTree

Done ==
    /\ step = MaxSteps
    /\ UNCHANGED vars

Next ==
    \/ \E u \in ActionUpdates : RvWithUpdate(u)
    \/ \E u \in ActionUpdates : WrapWithLocal(u)
    \/ \E k \in Keys : UpdateAndWith(k)
    \/ Done

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* INVARIANTS
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ step \in 0..MaxSteps
    /\ Len(ops) = step
    /\ tree.kind \in {"None", "Scoped", "List"}

\* Calling ResolvedValue::clear_local() must clear BOTH the node and every list item.
ClearLocalClearsItems ==
    (Len(ops) > 0 /\ ops[Len(ops)].op = "RvUpdate" /\ ops[Len(ops)].u = Repl(EmptyCtx))
        => (/\ EvalTreeNode(tree, BaseCtx) = EmptyCtx
            /\ \A i \in 1..2 : EvalTreeItem(tree, BaseCtx, i) = EmptyCtx)

\* Calling ResolvedValue::replace_local(c) must replace BOTH the node and every list item.
ReplaceLocalReplacesItems ==
    (Len(ops) > 0 /\ ops[Len(ops)].op = "RvUpdate" /\ ops[Len(ops)].u.kind = "Replace")
        => (/\ EvalTreeNode(tree, BaseCtx) = ops[Len(ops)].u.ctx
            /\ \A i \in 1..2 : EvalTreeItem(tree, BaseCtx, i) = ops[Len(ops)].u.ctx)

\* Node-level evaluation matches reference semantics (catches nested WithLocal inversion).
NodeSemanticsMatch ==
    EvalTreeNode(tree, BaseCtx) = EvalRefNode(initTree, ops, BaseCtx)

\* Every list item's evaluation matches reference semantics (catches FieldWrapper
\* with_local / replace_local / clear_local on lists).
ItemSemanticsMatch ==
    \A i \in 1..2 : EvalTreeItem(tree, BaseCtx, i) = EvalRefItem(initTree, ops, BaseCtx, i)

\* Every stored LocalContextTree is canonical (no empty/1-entry ExtendMany, no all-None items).
TreeCanonical == IsCanonicalTree(tree)

\* Algebraic check: LocalContextUpdate::compose matches sequential LocalContext::apply
\* and is associative.
ComposeEquivApply ==
    step >= 0 /\ \A u1 \in ActionUpdates : \A u2 \in ActionUpdates :
        ApplyUpd(BaseCtx, ComposeAsIs(u1, u2)) = ApplyUpd(ApplyUpd(BaseCtx, u1), u2)

\* ---------------------------------------------------------------------------
\* REACHABILITY PROBES (must all fail / be reached unless masked by a bug)
\* ---------------------------------------------------------------------------

ProbeRvClearOnList       == ~(initTree.kind = "List" /\ Len(ops) = 1 /\ ops[1].op = "RvUpdate" /\ ops[1].u = Repl(EmptyCtx))
ProbeRvReplaceOnList     == ~(initTree.kind = "List" /\ Len(ops) = 1 /\ ops[1].op = "RvUpdate" /\ ops[1].u = Repl([A |-> 0, B |-> 3]))
ProbeRvExtendOnList      == ~(initTree.kind = "List" /\ Len(ops) = 1 /\ ops[1].op = "RvUpdate" /\ ops[1].u = ExtOne("B", 3))
ProbeNestedWithLocalObj  == ~(initTree.kind = "Scoped" /\ Len(ops) = 1 /\ ops[1].op = "WithLocalWrap" /\ ops[1].u = ExtOne("B", 3))
ProbeNestedWithLocalList == ~(initTree.kind = "List" /\ Len(ops) = 1 /\ ops[1].op = "WithLocalWrap" /\ ops[1].u = ExtOne("A", 3))
ProbeAndWith             == ~(Len(ops) > 0 /\ ops[Len(ops)].op = "AndWith")
ProbeScopedList          == ~(tree.kind = "Scoped" /\ tree.hasItems)
ProbeScopedObject        == ~(tree.kind = "Scoped" /\ ~tree.hasItems)
ProbeListOnly            == tree.kind # "List"
ProbeNoneTree            == tree.kind # "None"
=============================================================================
