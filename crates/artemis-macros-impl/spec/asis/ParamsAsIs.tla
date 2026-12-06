----------------------------- MODULE ParamsAsIs -----------------------------
\* Parameter classification and the generated call, as they were before
\* this pass (PR #24), kept as evidence.
\*
\* One row per (site, first parameter, second parameter), where a parameter
\* is a helper attribute (or none) and a type form. The role of each comes
\* from `role` / `context` / `loader` / `batch_input` (src/func.rs), guard
\* for guard; the row is accepted when no parameter was rejected and the
\* site's own checks pass (`registration_call`, src/item.rs: a batch takes
\* exactly one keys parameter). The generated call is `body` (every role is
\* an argument, the context / representation passed directly) for the
\* resolver, single and batch sites, and `entity_loader_closure` (only the
\* `Input` roles are arguments) for the dataloader-backed site.
\*
\* `async` only adds rejections (borrows) and is left out; rustc type
\* errors on a role's own extraction (e.g. `#[arg] x: Ctx<'_>`, which has
\* no `FromValue`) are spanned on the parameter's type and not modelled.
EXTENDS Integers, Sequences, FiniteSets

Sites == {"resolver", "single", "batch", "loader"}
Helpers == {"none", "arg", "key", "data", "loader", "parent", "ctx"}
\* CtxV `Ctx<'_>`, CtxR `&Ctx<'_>`, ECtx `EntityCtx<'_>` (Copy), RepV
\* `Representation`, RepR `&Representation`, VecRep `Vec<Representation>`,
\* DL `DataLoader<K, L>`, VecK `Vec<K>`, Plain `T`, RefPlain `&T`.
Types == {"CtxV", "CtxR", "ECtx", "RepV", "RepR", "VecRep", "DL", "VecK", "Plain", "RefPlain"}
Refs == {"CtxR", "RepR", "RefPlain"}
Params == Helpers \X Types

VARIABLES site, p1, p2, r1, r2, accepted

vars == <<site, p1, p2, r1, r2, accepted>>

IsEntity(s) == s /= "resolver"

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

Accept(s, a, b) == a /= "err" /\ b /= "err" /\ SiteOk(s, a, b)

Init ==
    /\ site \in Sites /\ p1 \in Params /\ p2 \in Params
    /\ r1 = Classify(site, p1[1], p1[2])
    /\ r2 = Classify(site, p2[1], p2[2])
    /\ accepted = Accept(site, r1, r2)

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* The roles the generated call passes as arguments at each site.
Supplied(s) ==
    IF s = "loader" THEN {"Input"}
    ELSE {"Input", "CtxV", "CtxR", "ECtx", "RepV", "RepR", "Reps", "Data", "Loader", "Parent"}

\* Uses of the closure's context / representation(s) in the call. A
\* by-value use moves a non-Copy value (`Ctx`, `Representation`,
\* `Vec<Representation>`); `EntityCtx` is Copy.
Moves(r) == IF r = "CtxV" THEN {"ctx"} ELSE IF r \in {"RepV", "Reps"} THEN {"rep"} ELSE {}
Borrows(r) == IF r = "CtxR" THEN {"ctx"} ELSE IF r = "RepR" THEN {"rep"} ELSE {}
Uses(r) == Moves(r) \cup Borrows(r)

\* Every parameter of an accepted function gets an argument.
EveryParamSupplied == accepted => (r1 \in Supplied(site) /\ r2 \in Supplied(site))
\* A moved value is used by no other parameter (else the generated call
\* does not borrow-check, with the error on the macro).
MovedAtMostOnce == accepted => (Moves(r1) \cap Uses(r2) = {} /\ Moves(r2) \cap Uses(r1) = {})

Probe(s) == ~(accepted /\ site = s)
ProbeResolver == Probe("resolver")
ProbeSingle == Probe("single")
ProbeBatch == Probe("batch")
ProbeLoader == Probe("loader")
ProbeTwoBorrows == ~(accepted /\ r1 = "CtxR" /\ r2 = "CtxR")
ProbeRepAndInput == ~(accepted /\ r1 = "RepV" /\ r2 = "Input")
ProbeLoaderTwoKeys == ~(accepted /\ site = "loader" /\ r1 = "Input" /\ r2 = "Input")
=============================================================================
