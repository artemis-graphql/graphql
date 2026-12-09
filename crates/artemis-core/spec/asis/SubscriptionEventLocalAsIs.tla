-------------------- MODULE SubscriptionEventLocalAsIs --------------------
\* As-is model of subscription event `LocalContext` routing BEFORE the explicit
\* state-machine refactor (stacked on commit fdc7eec, PR #73).
\*
\* Models exact guards and writes from:
\*   - crates/artemis-core/src/subscription.rs:
\*       Subscription::event_local         (L694-L713)
\*       Subscription::execute_event_direct (L718-L795)
\*       Subscription::execute_event_with_hooks (L799-L854)
\*       SubscriptionRunner::Compiled vs Dynamic (L870-L880, L986-L1045, L1881-L1900)
\*   - crates/artemis-core/src/executor.rs:
\*       ExecCtx::root_field_local         (L1528, L2513, L2780)
\*       execute_compiled_fields_owned     (L4486-L4490, AllDefault / AllDefaultWithTypename)
\*       execute_compiled_fields_hybrid_owned (L4834-L4838, HybridCustomAndDefault)
\*       execute_field_step                (L5335-L5339, BorrowedOnly / single-field)
\*       WrappedFieldBase::resolve         (L5378-L5382, FieldWrapper)
\*       complete_non_null_value_step      (L6394-L6478)
\*       complete_list_step                (L6715-L6830)
\*
\* Bounds:
\*   - 2 concrete Rust TypeIds ("A", "B")
\*   - Value domain {0..4}: 0=absent, 1=subLocal, 2=event node update,
\*     3=event per-item update, 4=wrapper/resolver update
\*   - 2 list items (indices 1..2)
\*   - MaxEvents = 2 sequential source events on the same subscription
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MaxEvents

Keys == {"A", "B"}
Vals == {0, 1, 2, 3, 4}
Items == {1, 2}

EmptyCtx == [k \in Keys |-> 0]
SubCtx   == [A |-> 1, B |-> 1]

Dom(m) == {k \in Keys : m[k] # 0}

\* LocalContextUpdate constructors
ExtOne(k, v) == [kind |-> "ExtendOne",  key |-> k, val |-> v, entries |-> EmptyCtx, ctx |-> EmptyCtx]
ExtMany(m)   == [kind |-> "ExtendMany", key |-> "A", val |-> 0, entries |-> m, ctx |-> EmptyCtx]
Repl(c)      == [kind |-> "Replace",    key |-> "A", val |-> 0, entries |-> EmptyCtx, ctx |-> c]
NoUpd        == [kind |-> "None",       key |-> "A", val |-> 0, entries |-> EmptyCtx, ctx |-> EmptyCtx]

\* Canonical LocalContextTree constructors (depth 1 list items)
NoTree                  == [kind |-> "None",   update |-> NoUpd, hasItems |-> FALSE, items |-> <<>>]
ScopedNoItems(u)        == [kind |-> "Scoped", update |-> u,     hasItems |-> FALSE, items |-> <<>>]
ScopedWithItems(u, its) == [kind |-> "Scoped", update |-> u,     hasItems |-> TRUE,  items |-> its]
ListTree(its)           == [kind |-> "List",   update |-> NoUpd, hasItems |-> TRUE,  items |-> its]

\* Item-level subtrees
ItemUpd  == ScopedNoItems(ExtOne("B", 3))
ItemsReal == <<ItemUpd, NoTree>>
ItemsAllNone == <<NoTree, NoTree>>

\* Finite set of source-event trees (4 canonical shapes + non-canonical trees
\* constructible via ResolvedValue::with_tree).
EventTrees == {
    NoTree,
    ScopedNoItems(ExtOne("A", 2)),
    ScopedNoItems(Repl(EmptyCtx)),
    ScopedNoItems(Repl([A |-> 0, B |-> 2])),
    ScopedNoItems(ExtMany(EmptyCtx)),              \* non-canonical empty ExtendMany
    ListTree(ItemsReal),
    ListTree(ItemsAllNone),                        \* non-canonical all-None List
    ScopedWithItems(ExtOne("A", 2), ItemsReal),
    ScopedWithItems(Repl(EmptyCtx), ItemsReal),
    ScopedWithItems(ExtOne("A", 2), ItemsAllNone)  \* non-canonical all-None items
}

WrapperUpd == ExtOne("A", 4)
WrapperOps == {"PassThrough", "ApplyOnTop", "OuterScope", "Clear"}
ExecPaths  == {"AllDefault", "Hybrid", "FieldStep", "Wrapped"}

\* ---------------------------------------------------------------------------
\* CANONICAL LOCAL CONTEXT TREE OPERATIONS (from PR #73, src/local_context.rs)
\* ---------------------------------------------------------------------------

ApplyUpd(c, u) ==
    IF u.kind = "None" THEN c
    ELSE IF u.kind = "ExtendOne" THEN [c EXCEPT ![u.key] = u.val]
    ELSE IF u.kind = "ExtendMany" THEN
        [k \in Keys |-> IF u.entries[k] # 0 THEN u.entries[k] ELSE c[k]]
    ELSE u.ctx

CanonicalExtendMap(m) ==
    LET d == Dom(m) IN
    IF Cardinality(d) = 0 THEN NoUpd
    ELSE IF Cardinality(d) = 1 THEN
        LET k == CHOOSE x \in d : TRUE IN ExtOne(k, m[k])
    ELSE ExtMany(m)

CanonicalizeUpdate(u) ==
    IF u.kind = "ExtendMany" THEN CanonicalExtendMap(u.entries)
    ELSE u

ComposeUpd(inner, outer) ==
    IF inner.kind = "None" THEN CanonicalizeUpdate(outer)
    ELSE IF outer.kind = "None" THEN CanonicalizeUpdate(inner)
    ELSE IF outer.kind = "Replace" THEN outer
    ELSE IF inner.kind = "Replace" THEN Repl(ApplyUpd(inner.ctx, outer))
    ELSE IF inner.kind = "ExtendOne" /\ outer.kind = "ExtendOne" THEN
        IF inner.key = outer.key THEN outer
        ELSE ExtMany([k \in Keys |->
            IF k = outer.key THEN outer.val
            ELSE IF k = inner.key THEN inner.val
            ELSE 0])
    ELSE IF inner.kind = "ExtendOne" /\ outer.kind = "ExtendMany" THEN
        IF Dom(outer.entries) = {} THEN inner
        ELSE CanonicalExtendMap([k \in Keys |->
            IF outer.entries[k] # 0 THEN outer.entries[k]
            ELSE IF k = inner.key THEN inner.val
            ELSE 0])
    ELSE IF inner.kind = "ExtendMany" /\ outer.kind = "ExtendOne" THEN
        IF Dom(inner.entries) = {} THEN outer
        ELSE CanonicalExtendMap([inner.entries EXCEPT ![outer.key] = outer.val])
    ELSE
        CanonicalExtendMap([k \in Keys |->
            IF outer.entries[k] # 0 THEN outer.entries[k]
            ELSE inner.entries[k]])

\* SplitForValue(tree, base) -> [local |-> ..., hasItems |-> ..., items |-> ...]
SplitForValue(t, base) ==
    IF t.kind = "None" THEN
        [local |-> base, hasItems |-> FALSE, items |-> <<>>]
    ELSE IF t.kind = "Scoped" THEN
        [local |-> ApplyUpd(base, t.update), hasItems |-> t.hasItems, items |-> t.items]
    ELSE \* List
        [local |-> base, hasItems |-> TRUE, items |-> t.items]

\* Exact canonical semantics of LocalContextTree::compose_outer (OuterScope)
\* and LocalContextTree::apply_update (ApplyOnTop) from PR #73.
HasAnyItem(its) == \E i \in 1..Len(its) : its[i].kind # "None"

CanonicalizeTree(t) ==
    IF t.kind = "None" THEN NoTree
    ELSE IF t.kind = "List" THEN
        IF HasAnyItem(t.items) THEN ListTree(t.items) ELSE NoTree
    ELSE \* Scoped
        LET cu == CanonicalizeUpdate(t.update)
            keepItems == t.hasItems /\ HasAnyItem(t.items)
        IN IF cu.kind # "None" THEN
            IF keepItems THEN ScopedWithItems(cu, t.items)
            ELSE ScopedNoItems(cu)
        ELSE
            IF keepItems THEN ListTree(t.items)
            ELSE NoTree

PushExtendToItem(it, ext) ==
    IF it.kind = "None" THEN NoTree
    ELSE \* item in this model is ScopedNoItems(ExtOne("B", 3))
        IF ext.kind = "ExtendOne" /\ it.update.kind = "ExtendOne" /\ it.update.key = ext.key
        THEN NoTree
        ELSE it

ApplyWrapperToTree(t, op) ==
    LET ct == CanonicalizeTree(t) IN
    IF op = "PassThrough" THEN ct
    ELSE IF op = "Clear" THEN ScopedNoItems(Repl(EmptyCtx))
    ELSE IF op = "ApplyOnTop" THEN
        IF ct.kind = "None" THEN ScopedNoItems(WrapperUpd)
        ELSE IF ct.kind = "List" THEN
            LET pushed == [i \in 1..Len(ct.items) |-> PushExtendToItem(ct.items[i], WrapperUpd)]
            IN IF HasAnyItem(pushed) THEN ScopedWithItems(WrapperUpd, pushed)
               ELSE ScopedNoItems(WrapperUpd)
        ELSE IF ~ct.hasItems THEN ScopedNoItems(ComposeUpd(ct.update, WrapperUpd))
        ELSE
            LET pushed == [i \in 1..Len(ct.items) |-> PushExtendToItem(ct.items[i], WrapperUpd)]
            IN IF HasAnyItem(pushed) THEN ScopedWithItems(ComposeUpd(ct.update, WrapperUpd), pushed)
               ELSE ScopedNoItems(ComposeUpd(ct.update, WrapperUpd))
    ELSE \* OuterScope (rv.wrap_local(WrapperUpd))
        IF ct.kind = "None" THEN ScopedNoItems(WrapperUpd)
        ELSE IF ct.kind = "List" THEN ScopedWithItems(WrapperUpd, ct.items)
        ELSE IF ~ct.hasItems THEN ScopedNoItems(ComposeUpd(WrapperUpd, ct.update))
        ELSE ScopedWithItems(ComposeUpd(WrapperUpd, ct.update), ct.items)

\* Evaluate a tree at node level and at list item i given base LocalContext.
EvalNode(t, base) ==
    SplitForValue(t, base).local

EvalItem(t, base, i) ==
    LET sp == SplitForValue(t, base) IN
    IF sp.hasItems /\ i <= Len(sp.items) THEN
        EvalNode(sp.items[i], sp.local)
    ELSE
        sp.local

\* ---------------------------------------------------------------------------
\* EXACT AS-IS ROUTING IN subscription.rs (L694-L713) & executor.rs
\* ---------------------------------------------------------------------------

\* Subscription::event_local (subscription.rs:694-713)
\* Returns [hasEventLocal |-> BOOL, envLocal |-> Ctx, rootFieldLocal |-> Tree]
EventLocalAsIs(isVal, subLocal, evTree) ==
    IF evTree.kind = "None" THEN
        \* L698-L700: let Some(tree) = event_tree else { return (None, None); };
        [hasEventLocal |-> FALSE, envLocal |-> subLocal, rootFieldLocal |-> NoTree]
    ELSE IF isVal THEN
        \* L701-L708:
        \*   Scoped { update, items: None } => (Some(self.local_context.apply(update)), None)
        \*   other => (None, Some(other))
        IF evTree.kind = "Scoped" /\ ~evTree.hasItems THEN
            [hasEventLocal |-> TRUE,
             envLocal |-> ApplyUpd(subLocal, evTree.update),
             rootFieldLocal |-> NoTree]
        ELSE
            [hasEventLocal |-> FALSE,
             envLocal |-> subLocal,
             rootFieldLocal |-> evTree]
    ELSE
        \* L709-L712:
        \*   let (next_local, items) = tree.split_for_value(&self.local_context);
        \*   (Some(next_local), items.map(LocalContextTree::List))
        LET sp == SplitForValue(evTree, subLocal) IN
        [hasEventLocal |-> TRUE,
         envLocal |-> sp.local,
         rootFieldLocal |-> IF sp.hasItems THEN ListTree(sp.items) ELSE NoTree]

\* ---------------------------------------------------------------------------
\* STATE VARIABLES
\* ---------------------------------------------------------------------------

VARIABLES
    \* Subscription configuration (fixed at subscribe time)
    eventIsValue,      \* Subscription::event_is_value (subscription.rs:639)
    runner,            \* "Compiled" | "Dynamic" (subscription.rs:870-880)
    hasExecuteHooks,   \* execute_event_with_hooks vs execute_event_direct (L1028)
    execPath,          \* "AllDefault" | "Hybrid" | "FieldStep" | "Wrapped"
    wrapperOp,         \* "PassThrough" | "ApplyOnTop" | "OuterScope" | "Clear"
    hasSiblingField,   \* unvalidated multi-root-field subscription with default `other`
    subLocal,          \* Subscription::local_context (subscription.rs:624)

    \* Per-event execution state & observations
    eventCount,        \* 0..MaxEvents (model-only bound)
    lastEventTree,     \* input event.local_context
    hasEventLocal,     \* whether event_local returned Some(_)
    envLocal,          \* OperationEnv::local_context (subscription.rs:749, 822)
    rootFieldLocal,    \* OperationEnv::root_field_local (subscription.rs:750, 823)
    rootHookLocal,     \* LocalContext seen by root on_field_start/on_field_end/FieldWrapper
    childNodeLocal,    \* LocalContext seen by child field on root object
    item1Local,        \* LocalContext seen by list item 1
    item2Local,        \* LocalContext seen by list item 2
    siblingLocalTree,  \* LocalContextTree attached to sibling default field at depth 1
    sawEvent1Clean     \* TRUE when event 2 had NoTree after a scoped event 1

vars == <<eventIsValue, runner, hasExecuteHooks, execPath, wrapperOp,
          hasSiblingField, subLocal, eventCount, lastEventTree,
          hasEventLocal, envLocal, rootFieldLocal, rootHookLocal,
          childNodeLocal, item1Local, item2Local, siblingLocalTree,
          sawEvent1Clean>>

Init ==
    /\ eventIsValue \in {TRUE, FALSE}
    /\ runner \in {"Compiled", "Dynamic"}
    /\ hasExecuteHooks \in {TRUE, FALSE}
    /\ execPath \in ExecPaths
    /\ wrapperOp \in WrapperOps
    /\ hasSiblingField \in {TRUE, FALSE}
    \* Exact runner eligibility (subscription.rs:1881-1900, sub_plan.rs):
    \* Compiled requires eventIsValue, no EXECUTE/FIELD hooks/wrappers, single root field.
    /\ (runner = "Compiled") => (eventIsValue /\ ~hasExecuteHooks /\ execPath = "AllDefault" /\ ~hasSiblingField)
    \* Wrapper ops only vary when execPath = "Wrapped".
    /\ (execPath # "Wrapped") => (wrapperOp = "PassThrough")
    \* HybridCustomAndDefault requires both a custom and a default root field.
    /\ (execPath = "Hybrid") => (~eventIsValue /\ hasSiblingField)
    \* AllDefault requires no custom root field resolver.
    /\ (execPath = "AllDefault") => eventIsValue
    /\ subLocal = SubCtx
    /\ eventCount = 0
    /\ lastEventTree = NoTree
    /\ hasEventLocal = FALSE
    /\ envLocal = SubCtx
    /\ rootFieldLocal = NoTree
    /\ rootHookLocal = SubCtx
    /\ childNodeLocal = SubCtx
    /\ item1Local = SubCtx
    /\ item2Local = SubCtx
    /\ siblingLocalTree = NoTree
    /\ sawEvent1Clean = FALSE

\* Receive and execute one source event (execute_event_direct / execute_event_with_hooks / Compiled)
ProcessEvent(evTree) ==
    /\ eventCount < MaxEvents
    /\ eventCount' = eventCount + 1
    /\ lastEventTree' = evTree
    /\ sawEvent1Clean' = (eventCount = 1 /\ lastEventTree.kind # "None" /\ evTree.kind = "None")
    /\ IF runner = "Compiled" THEN
           \* subscription.rs:1002-1003: plan.execute(schema, event.value, event_scope)
           \* No field resolvers or hooks exist on Compiled, so no observer sees LocalContext.
           /\ hasEventLocal' = FALSE
           /\ envLocal' = subLocal
           /\ rootFieldLocal' = NoTree
           /\ rootHookLocal' = subLocal
           /\ childNodeLocal' = subLocal
           /\ item1Local' = subLocal
           /\ item2Local' = subLocal
           /\ siblingLocalTree' = NoTree
       ELSE
           \* Dynamic path: execute_event_direct (L723) or execute_event_with_hooks (L808)
           LET routed == EventLocalAsIs(eventIsValue, subLocal, evTree)
               eLocal == routed.envLocal
               rfTree == routed.rootFieldLocal
               \* What tree is attached to the primary root field's value?
               \*   - eventIsValue = TRUE: default property resolver reads ctx.root_field_local
               \*     (executor.rs:4486, 4834, 5335, 5378), then wrapper (if any) transforms it.
               \*   - eventIsValue = FALSE: custom root field resolver ignores ctx.root_field_local
               \*     (executor.rs:4554, 5206, 5375) and returns its own ResolvedValue (modeled as NoTree).
               primaryTree ==
                   IF eventIsValue THEN
                       IF execPath = "Wrapped" THEN ApplyWrapperToTree(rfTree, wrapperOp)
                       ELSE rfTree
                   ELSE
                       IF execPath = "Wrapped" THEN ApplyWrapperToTree(NoTree, wrapperOp)
                       ELSE NoTree
               \* Sibling default field at depth 1 (when hasSiblingField = TRUE):
               \* AS-IS executor.rs:4486, 4834, 5335, 5378 check ONLY `field_depth() == 1`
               \* (or `path.len() == 1`), so a sibling default field ALSO receives `rfTree`!
               sibTree == IF hasSiblingField THEN rfTree ELSE NoTree
           IN
           /\ hasEventLocal' = routed.hasEventLocal
           /\ envLocal' = eLocal
           /\ rootFieldLocal' = rfTree
           \* Root field on_field_start / on_field_end / FieldWrapper all see `local = env.local_context`
           \* (executor.rs:4473, 5166, 5554, 5923, 6014, 6044).
           /\ rootHookLocal' = eLocal
           /\ childNodeLocal' = EvalNode(primaryTree, eLocal)
           /\ item1Local' = EvalItem(primaryTree, eLocal, 1)
           /\ item2Local' = EvalItem(primaryTree, eLocal, 2)
           /\ siblingLocalTree' = sibTree
    /\ UNCHANGED <<eventIsValue, runner, hasExecuteHooks, execPath, wrapperOp,
                   hasSiblingField, subLocal>>

Terminated ==
    /\ eventCount = MaxEvents
    /\ UNCHANGED vars

Next ==
    \/ \E t \in EventTrees : ProcessEvent(t)
    \/ Terminated

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* INVARIANTS (INTENDED RULES)
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ eventIsValue \in {TRUE, FALSE}
    /\ runner \in {"Compiled", "Dynamic"}
    /\ hasExecuteHooks \in {TRUE, FALSE}
    /\ execPath \in ExecPaths
    /\ wrapperOp \in WrapperOps
    /\ hasSiblingField \in {TRUE, FALSE}
    /\ eventCount \in 0..MaxEvents

\* Intended Rule 1: Root-field instrumentation (on_field_start / on_field_end)
\* and FieldWrapper::wrap_field MUST see the event's node-level LocalContext
\* (`EvalNode(lastEventTree, subLocal)`), consistently regardless of whether
\* `lastEventTree` also carries per-item list locals (ScopedOnly vs ScopedList).
RootHookSeesEventNodeLocal ==
    (eventCount > 0 /\ runner = "Dynamic") =>
        rootHookLocal = EvalNode(lastEventTree, subLocal)

\* Intended Rule 2: When a root FieldWrapper calls `rv.wrap_local(W)` (OuterScope)
\* on an `event_is_value` subscription, the resulting node-level LocalContext must
\* be consistent regardless of whether `lastEventTree` carries per-item locals:
\* the event's node-level context is already active before the root field runs,
\* so `W` layers on top of `EvalNode(lastEventTree, subLocal)`.
RootWrapperOuterScopeConsistent ==
    (eventCount > 0 /\ runner = "Dynamic" /\ eventIsValue /\ execPath = "Wrapped" /\ wrapperOp = "OuterScope") =>
        childNodeLocal = ApplyUpd(EvalNode(lastEventTree, subLocal), WrapperUpd)

\* Intended Rule 3: When `event_is_value == FALSE` (custom root field resolver),
\* `root_field_local` is NEVER populated (no dead/unroutable per-item tree).
CustomResolverNoRootFieldLocal ==
    (eventCount > 0 /\ ~eventIsValue) => (rootFieldLocal.kind = "None")

\* Intended Rule 4: A sibling default field at depth 1 (e.g. unvalidated multi-root
\* subscription) MUST NEVER receive the primary subscription root field's `root_field_local`.
NoForeignRootFieldLeak ==
    (eventCount > 0 /\ hasSiblingField) => (siblingLocalTree.kind = "None")

\* Intended Rule 5: `rootFieldLocal` is always canonical: either None or a List
\* with at least one non-None item (never Scoped, never all-None List).
RootFieldLocalCanonical ==
    (eventCount > 0) =>
        (rootFieldLocal.kind = "None"
         \/ (rootFieldLocal.kind = "List" /\ HasAnyItem(rootFieldLocal.items)))

\* Intended Rule 6: Without wrapper mutation, child object and list items receive
\* exact expected LocalContext when `event_is_value == TRUE`.
ChildAndItemsExact ==
    (eventCount > 0 /\ runner = "Dynamic" /\ eventIsValue /\ wrapperOp = "PassThrough") =>
        /\ childNodeLocal = EvalNode(lastEventTree, subLocal)
        /\ item1Local = EvalItem(lastEventTree, subLocal, 1)
        /\ item2Local = EvalItem(lastEventTree, subLocal, 2)

\* Intended Rule 7: No cross-event leakage: an event with NoTree after a scoped
\* event sees pristine `subLocal` everywhere and no `rootFieldLocal`.
NoCrossEventLeakage ==
    (sawEvent1Clean /\ wrapperOp = "PassThrough") =>
        /\ envLocal = subLocal
        /\ rootFieldLocal.kind = "None"
        /\ rootHookLocal = subLocal
        /\ childNodeLocal = subLocal
        /\ item1Local = subLocal
        /\ item2Local = subLocal

\* ---------------------------------------------------------------------------
\* REACHABILITY PROBES (expected to be VIOLATED = REACHABLE)
\* ---------------------------------------------------------------------------

ProbeDirectScopedOnly ==
    ~(eventCount > 0 /\ runner = "Dynamic" /\ eventIsValue /\ lastEventTree = ScopedNoItems(ExtOne("A", 2)))

ProbeDirectScopedList ==
    ~(eventCount > 0 /\ runner = "Dynamic" /\ eventIsValue /\ lastEventTree = ScopedWithItems(ExtOne("A", 2), ItemsReal))

ProbeDirectListOnly ==
    ~(eventCount > 0 /\ runner = "Dynamic" /\ eventIsValue /\ lastEventTree = ListTree(ItemsReal))

ProbeCustomScopedList ==
    ~(eventCount > 0 /\ runner = "Dynamic" /\ ~eventIsValue /\ lastEventTree = ScopedWithItems(ExtOne("A", 2), ItemsReal))

ProbeWrapperOuterScope ==
    ~(eventCount > 0 /\ runner = "Dynamic" /\ eventIsValue /\ execPath = "Wrapped" /\ wrapperOp = "OuterScope")

ProbeSecondEventClean ==
    ~sawEvent1Clean

ProbeCompiled ==
    ~(eventCount > 0 /\ runner = "Compiled")

=============================================================================
