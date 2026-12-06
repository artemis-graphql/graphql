------------------------------- MODULE Params -------------------------------
\* Parameter classification and the generated call (src/func.rs `parse`,
\* `role`, `Site::admits`, `Uses::take`). The as-is table is
\* asis/ParamsAsIs.tla.
\*
\* One row per (site, first parameter, second parameter), where a parameter
\* is a helper attribute (or none) and a type form. `Classify` is `role`
\* (unchanged); a classified parameter is then kept only if the site's
\* generated call passes it (`Admit`, `Site::admits`) and it does not use
\* the context or representation another parameter moves, or move one
\* another parameter uses (`Take`, `Uses::take`, applied in parameter
\* order). A batch takes exactly one keys parameter (`registration_call`,
\* src/item.rs). The generated call is `body` for the resolver, single
\* and batch sites and `entity_loader_closure` for the dataloader-backed
\* site, as before. The subscription site (`#[subscription]`, a subscribe
\* resolver) classifies like a resolver but has no parent value: its call
\* passes every resolver role except `Parent`. The stream site (`stream` on
\* `#[query]` / `#[mutation]` / `#[resolver]`, an async-list resolver
\* registered with `ServerBuilder::list_stream*`) is a resolver whose
\* function returns a stream of the list's items: it runs on the list
\* field's parent, so its call passes every resolver role, `Parent`
\* included.
\*
\* Pinned by func::tests::classification_agrees_with_the_model (every
\* site x helper x type), func::tests::uses_agree_with_the_model (every
\* state x use) and func::tests::pairs_agree_with_the_model (every row).
\*
\* `async` only adds rejections (borrows) and is left out; rustc type
\* errors on a role's own extraction (e.g. `#[arg] x: Ctx<'_>`, which has
\* no `FromValue`) are spanned on the parameter's type and not modelled.
EXTENDS Integers, Sequences, FiniteSets

Sites == {"resolver", "subscription", "stream", "single", "batch", "loader"}
Helpers == {"none", "arg", "key", "data", "loader", "parent", "ctx"}
\* CtxV `Ctx<'_>`, CtxR `&Ctx<'_>`, ECtx `EntityCtx<'_>` (Copy), RepV
\* `Representation`, RepR `&Representation`, VecRep `Vec<Representation>`,
\* DL `DataLoader<K, L>`, VecK `Vec<K>`, Plain `T`, RefPlain `&T`.
Types == {"CtxV", "CtxR", "ECtx", "RepV", "RepR", "VecRep", "DL", "VecK", "Plain", "RefPlain"}
Refs == {"CtxR", "RepR", "RefPlain"}
Params == Helpers \X Types

VARIABLES site, p1, p2, r1, r2, accepted

vars == <<site, p1, p2, r1, r2, accepted>>

IsEntity(s) == s \notin {"resolver", "subscription", "stream"}

\* `context`.
Context(s, t) ==
    IF t \in {"CtxV", "CtxR"} THEN (IF IsEntity(s) THEN "err" ELSE t)
    ELSE IF t = "ECtx" THEN (IF IsEntity(s) THEN "ECtx" ELSE "err")
    ELSE "err"

\* `input` (the closure): references are rejected.
Input(t) == IF t \in Refs THEN "err" ELSE "Input"
\* `batch_input`: the keys must be a `Vec`.
BatchInput(t) == IF t \in {"VecK", "VecRep"} THEN "Input" ELSE "err"

Classify(s, h, t) ==
    IF s = "loader" /\ h \notin {"none", "key"} THEN "err"
    ELSE CASE h \in {"arg", "key"} ->
                IF (h = "arg" /\ IsEntity(s)) \/ (h = "key" /\ ~IsEntity(s)) THEN "err"
                ELSE IF s = "batch" THEN BatchInput(t) ELSE Input(t)
           [] h = "data" -> "Data"
           [] h = "loader" -> IF t = "DL" THEN "Loader" ELSE "err"
           [] h = "parent" -> IF IsEntity(s) THEN "err" ELSE "Parent"
           [] h = "ctx" -> Context(s, t)
           [] h = "none" ->
                IF t \in {"CtxV", "CtxR", "ECtx"} THEN Context(s, t)
                ELSE IF t = "DL" THEN "Loader"
                ELSE IF IsEntity(s) /\ t \in {"RepV", "RepR"}
                     THEN (IF s = "batch" THEN "err" ELSE t)
                ELSE IF s = "batch" /\ t = "VecRep" THEN "Reps"
                ELSE IF s = "batch" THEN BatchInput(t)
                ELSE Input(t)

Keys(a, b) == (IF a \in {"Input", "Reps"} THEN 1 ELSE 0) + (IF b \in {"Input", "Reps"} THEN 1 ELSE 0)

\* registration_call: a batch takes exactly one keys parameter.
SiteOk(s, a, b) == s /= "batch" \/ Keys(a, b) = 1

\* Site::admits: a dataloader-backed entity's key closure only receives
\* key fields; a subscribe resolver has no parent value.
Admit(s, r) == IF r = "err" \/ (s = "loader" /\ r /= "Input")
                  \/ (s = "subscription" /\ r = "Parent") THEN "err" ELSE r

\* Use::of and Uses::take: the uses so far are, per value, "none",
\* "borrowed" or "moved"; a value is moved only if unused, and used only
\* if not moved.
UseOf(r) == CASE r = "CtxV" -> <<"ctx", "move">> [] r = "CtxR" -> <<"ctx", "borrow">>
              [] r \in {"RepV", "Reps"} -> <<"rep", "move">> [] r = "RepR" -> <<"rep", "borrow">>
              [] OTHER -> <<"none", "none">>
NoUses == [v \in {"ctx", "rep"} |-> "none"]
Step(prev, how) == IF prev = "none" THEN (IF how = "move" THEN "moved" ELSE "borrowed")
                   ELSE IF prev = "borrowed" /\ how = "borrow" THEN "borrowed"
                   ELSE "conflict"
Take(u, r) == LET k == UseOf(r) IN
              IF k[1] = "none" THEN u ELSE [u EXCEPT ![k[1]] = Step(u[k[1]], k[2])]
Conflicts(u) == \E v \in {"ctx", "rep"} : u[v] = "conflict"

\* parse: a rejected parameter takes no use, so the second parameter is
\* checked against the first one's uses only if the first was kept.
Kept1 == Admit(site, r1)
U1 == IF Kept1 = "err" THEN NoUses ELSE Take(NoUses, Kept1)
Kept2 == LET a == Admit(site, r2) IN
         IF a = "err" \/ Conflicts(Take(U1, a)) THEN "err" ELSE a

Accept(s, a, b) == a /= "err" /\ b /= "err" /\ SiteOk(s, a, b)

Init ==
    /\ site \in Sites /\ p1 \in Params /\ p2 \in Params
    /\ r1 = Classify(site, p1[1], p1[2])
    /\ r2 = Classify(site, p2[1], p2[2])
    /\ accepted = Accept(site, Kept1, Kept2)

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* The roles the generated call passes as arguments at each site.
Supplied(s) ==
    IF s = "loader" THEN {"Input"}
    ELSE IF s = "subscription" THEN {"Input", "CtxV", "CtxR", "Data", "Loader"}
    ELSE {"Input", "CtxV", "CtxR", "ECtx", "RepV", "RepR", "Reps", "Data", "Loader", "Parent"}

\* Uses of the closure's context / representation(s) in the call. A
\* by-value use moves a non-Copy value (`Ctx`, `Representation`,
\* `Vec<Representation>`); `EntityCtx` is Copy.
Moves(r) == IF r = "CtxV" THEN {"ctx"} ELSE IF r \in {"RepV", "Reps"} THEN {"rep"} ELSE {}
Borrows(r) == IF r = "CtxR" THEN {"ctx"} ELSE IF r = "RepR" THEN {"rep"} ELSE {}
UsesOf(r) == Moves(r) \cup Borrows(r)

\* Every parameter of an accepted function gets an argument (r1, r2: the
\* roles `role` gave).
EveryParamSupplied == accepted => (r1 \in Supplied(site) /\ r2 \in Supplied(site))
\* A moved value is used by no other parameter (else the generated call
\* does not borrow-check, with the error on the macro).
MovedAtMostOnce == accepted => (Moves(r1) \cap UsesOf(r2) = {} /\ Moves(r2) \cap UsesOf(r1) = {})

Probe(s) == ~(accepted /\ site = s)
ProbeResolver == Probe("resolver")
ProbeSubscription == Probe("subscription")
ProbeStream == Probe("stream")
ProbeStreamParent == ~(accepted /\ site = "stream" /\ r1 = "Parent")
ProbeSingle == Probe("single")
ProbeBatch == Probe("batch")
ProbeLoader == Probe("loader")
ProbeTwoBorrows == ~(accepted /\ r1 = "CtxR" /\ r2 = "CtxR")
ProbeRepAndInput == ~(accepted /\ r1 = "RepV" /\ r2 = "Input")
ProbeLoaderTwoKeys == ~(accepted /\ site = "loader" /\ r1 = "Input" /\ r2 = "Input")
ProbeRejectedLoaderCtx == ~(site = "loader" /\ r1 = "ECtx" /\ r2 = "Input" /\ ~accepted)
ProbeRejectedSubscriptionParent == ~(site = "subscription" /\ r1 = "Parent" /\ ~accepted)
ProbeRejectedDoubleMove == ~(r1 = "CtxR" /\ r2 = "CtxV" /\ ~accepted /\ Kept1 /= "err")
=============================================================================
