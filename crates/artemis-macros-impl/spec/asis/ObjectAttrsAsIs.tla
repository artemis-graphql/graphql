-------------------------- MODULE ObjectAttrsAsIs --------------------------
\* As-is model of `crates/artemis-macros-impl/src/code_first/object.rs`,
\* `src/code_first/derives.rs`, `src/func.rs` (receiver booleans), and
\* `src/meta.rs` (`Directives::add_rust_deprecated` / unmasked directives)
\* before the implicit-state refactor.
\*
\* Every guard and write is copied directly from the code with file:line.
\* Bounded to one container, one method, one parameter, and one derive item
\* per row (disjoint `table` selector so tables do not multiply).
EXTENDS Integers, FiniteSets

ObjectModes == {"object", "complex", "extends", "subscription"}
MethodSites == {"resolver", "stream", "subscription", "entity_single", "entity_batch", "entity_loader"}

VARIABLES
    table,
    \* Table 1: container (`object.rs:121-235`)
    cMode, cDesc, cImplements, cHasEntity, cDupKey, cBadDir,
    cErr, cDescEmitted, cEntityRegistered, cImplsEmitted, cBadDirAccepted,
    \* Table 2: method classification & stripping (`object.rs:245-274, 773-1091`)
    mObjMode, mEntityCount, mHasSkip, mHasSubAttr, mHasStream, mHasLocalErr,
    mEntityParseErr, mHasMethodHelper, mHasParamHelper,
    mErr, mSite, mHelpersStripped, mLocalErrReported, mStreamHonoured,
    \* Table 3: receiver booleans (`func.rs:271-275`, `object.rs:358-361, 430-431, 1450-1494`)
    rObjMode, rSite, rHasSelf,
    rReceiver, rParentReceiver, rNeedsArcThis, rEmitsArcClone, rErr,
    \* Table 4: arg default & deprecation (`object.rs:44-51, 938, 1027, 1305-1320`, `derives.rs:232-239, 485-500`, `meta.rs:453-459`)
    aHasDefault, aHasDefaultSdl, aHasExplicitDep, aHasRustDep, aDirectCallAddRustDep,
    aErr, aDefaultEmitted, aDepCount

vars == <<
    table,
    cMode, cDesc, cImplements, cHasEntity, cDupKey, cBadDir,
    cErr, cDescEmitted, cEntityRegistered, cImplsEmitted, cBadDirAccepted,
    mObjMode, mEntityCount, mHasSkip, mHasSubAttr, mHasStream, mHasLocalErr,
    mEntityParseErr, mHasMethodHelper, mHasParamHelper,
    mErr, mSite, mHelpersStripped, mLocalErrReported, mStreamHonoured,
    rObjMode, rSite, rHasSelf,
    rReceiver, rParentReceiver, rNeedsArcThis, rEmitsArcClone, rErr,
    aHasDefault, aHasDefaultSdl, aHasExplicitDep, aHasRustDep, aDirectCallAddRustDep,
    aErr, aDefaultEmitted, aDepCount
>>

\* ---------------------------------------------------------------------------
\* Table 1: Container attributes (object.rs:121-235, 533-634)
\* ---------------------------------------------------------------------------
\* object.rs:137-140 parses desc for all modes; object.rs:548, 617 emit desc only for
\* Object and Subscription (Complex:566-581 and Extends:582-602 silently drop it).
\* object.rs:165-168 accepts implements for all modes (including Subscription).
\* object.rs:207-235 accepts #[entity] for all modes (including Subscription).
\* object.rs:133-174 silently overwrites duplicate keys.
\* object.rs:175 calls unmasked directives.try_parse_meta(&meta)?.
ContainerOut ==
    [err |-> FALSE,
     descEmitted |-> cDesc /\ cMode \in {"object", "subscription"},
     entityRegistered |-> cHasEntity,
     implsEmitted |-> cImplements,
     badDirAccepted |-> cBadDir]

\* ---------------------------------------------------------------------------
\* Table 2: Method classification & helper stripping (object.rs:245-274, 773-1091)
\* ---------------------------------------------------------------------------
\* Path A: mEntityCount > 0 (object.rs:245-267)
\*   - object.rs:250-253: if has_graphql_skip => strips ONLY "graphql", returns;
\*     leaves #[entity] (and #[subscription]/param helpers) unstripped!
\*   - object.rs:254: removes ONLY the first entity attr; if mEntityCount = 2,
\*     second #[entity] stays unstripped!
\*   - object.rs:781-901: 12 early error returns in prepare_entity_method exit
\*     BEFORE strip_attr_in_place("graphql") (911) and func::strip_helpers (914)!
\* Path B: mEntityCount = 0 -> prepare_field_method (object.rs:924-1091)
\*   - object.rs:942-950: #[subscription] adds to local_errors and sets is_subscription = TRUE
\*   - object.rs:988-991: if is_skip => strips ONLY "graphql" and returns None BEFORE
\*     flushing local_errors (993-995) and BEFORE stripping #[subscription] (1011)!
\*   - object.rs:1071-1077: if is_subscription -> Subscription else if is_stream -> ListStream
\*     (is_subscription /\ is_stream silently drops is_stream!)
MethodOut ==
    IF mEntityCount > 0 THEN
        IF mHasSkip THEN
            \* object.rs:250-253: only strips "graphql", entity attr remains!
            [err |-> FALSE,
             site |-> "skipped",
             stripped |-> FALSE,
             localReported |-> ~mHasLocalErr,
             streamHonoured |-> TRUE]
        ELSE IF mEntityParseErr THEN
            \* object.rs:781-901: early return before 911 & 914!
            [err |-> TRUE,
             site |-> "none",
             stripped |-> (mEntityCount = 1 /\ ~mHasMethodHelper /\ ~mHasParamHelper /\ ~mHasSubAttr),
             localReported |-> TRUE,
             streamHonoured |-> TRUE]
        ELSE
            \* object.rs:911, 914: strips graphql and param helpers, NOT 2nd entity or #[subscription]
            [err |-> FALSE,
             site |-> "entity_single",
             stripped |-> (mEntityCount = 1 /\ ~mHasSubAttr),
             localReported |-> TRUE,
             streamHonoured |-> TRUE]
    ELSE
        LET isSub == (mObjMode = "subscription") \/ mHasSubAttr
            hasAnyLocalErr == mHasLocalErr \/ mHasSubAttr
        IN IF mHasSkip THEN
            \* object.rs:988-991: returns before flushing local_errors and only strips "graphql"
            [err |-> FALSE,
             site |-> "skipped",
             stripped |-> (~mHasSubAttr /\ ~mHasParamHelper),
             localReported |-> ~hasAnyLocalErr,
             streamHonoured |-> TRUE]
        ELSE
            LET chosenSite == IF isSub THEN "subscription"
                              ELSE IF mHasStream THEN "stream"
                              ELSE "resolver"
            IN [err |-> hasAnyLocalErr,
                site |-> chosenSite,
                stripped |-> TRUE,
                localReported |-> TRUE,
                streamHonoured |-> (~mHasStream \/ chosenSite = "stream")]

\* ---------------------------------------------------------------------------
\* Table 3: Func receiver booleans (func.rs:271-275, 427-443; object.rs:358-361, 430-431, 1450-1494)
\* ---------------------------------------------------------------------------
\* func::parse sets receiver = rHasSelf, parent_receiver = FALSE, errors if entity_loader /\ rHasSelf.
\* object.rs:358-361 converts (receiver -> parent_receiver) ONLY for field methods (resolver, stream),
\* NOT for entity methods (entity_single, entity_batch)!
\* object.rs:430-431: needs_arc_this = (mode # "complex") /\ receiver.
\* object.rs:1367, 1377, 1450, 1464, 1494: emit_closure_arg(f.receiver, ...) emits Arc::clone(&__artemis_this)
\* whenever f.receiver is TRUE!
IsFieldSite(s) == s \in {"resolver", "stream", "subscription"}
ReceiverOut ==
    LET converted == (rObjMode = "complex" /\ IsFieldSite(rSite) /\ rHasSelf)
        recv == IF converted THEN FALSE ELSE rHasSelf
        parentRecv == converted
        err == (rSite = "entity_loader" /\ rHasSelf)
        needsArc == (rObjMode # "complex") /\ recv
        emitsClone == ~err /\ recv
    IN [receiver |-> recv,
        parentReceiver |-> parentRecv,
        needsArcThis |-> needsArc,
        emitsArcClone |-> emitsClone,
        err |-> err]

\* ---------------------------------------------------------------------------
\* Table 4: Arg default & Directives::add_rust_deprecated (object.rs:1305-1320, meta.rs:453-459)
\* ---------------------------------------------------------------------------
\* object.rs:1305-1320 & derives.rs:485-500: if default_sdl then Sdl else if default then Expr
\* (when both are given, default is silently dropped and no error is reported).
\* meta.rs:453-459: Directives::add_rust_deprecated does NOT check for an existing
\* Directive::Deprecated; if a caller invokes it directly without maintaining an external
\* `has_explicit_deprecation` bool, two @deprecated directives are pushed!
ArgDepOut ==
    LET defEmitted == IF aHasDefaultSdl THEN "sdl"
                      ELSE IF aHasDefault THEN "expr"
                      ELSE "none"
        depCount == (IF aHasExplicitDep THEN 1 ELSE 0)
                  + (IF aHasRustDep /\ (aDirectCallAddRustDep \/ ~aHasExplicitDep) THEN 1 ELSE 0)
    IN [err |-> FALSE,
        defEmitted |-> defEmitted,
        depCount |-> depCount]

Init ==
    /\ table \in {"container", "method", "receiver", "argdep"}
    /\ IF table = "container"
       THEN /\ cMode \in ObjectModes
            /\ cDesc \in BOOLEAN
            /\ cImplements \in BOOLEAN
            /\ cHasEntity \in BOOLEAN
            /\ cDupKey \in BOOLEAN
            /\ cBadDir \in BOOLEAN
       ELSE /\ cMode = "object" /\ cDesc = FALSE /\ cImplements = FALSE
            /\ cHasEntity = FALSE /\ cDupKey = FALSE /\ cBadDir = FALSE
    /\ cErr = ContainerOut.err
    /\ cDescEmitted = ContainerOut.descEmitted
    /\ cEntityRegistered = ContainerOut.entityRegistered
    /\ cImplsEmitted = ContainerOut.implsEmitted
    /\ cBadDirAccepted = ContainerOut.badDirAccepted

    /\ IF table = "method"
       THEN /\ mObjMode \in ObjectModes
            /\ mEntityCount \in 0..2
            /\ mHasSkip \in BOOLEAN
            /\ mHasSubAttr \in BOOLEAN
            /\ mHasStream \in BOOLEAN
            /\ mHasLocalErr \in BOOLEAN
            /\ mEntityParseErr \in BOOLEAN
            /\ mHasMethodHelper \in BOOLEAN
            /\ mHasParamHelper \in BOOLEAN
            /\ (mEntityCount = 0) => ~mEntityParseErr
       ELSE /\ mObjMode = "object" /\ mEntityCount = 0 /\ mHasSkip = FALSE
            /\ mHasSubAttr = FALSE /\ mHasStream = FALSE /\ mHasLocalErr = FALSE
            /\ mEntityParseErr = FALSE /\ mHasMethodHelper = FALSE /\ mHasParamHelper = FALSE
    /\ mErr = MethodOut.err
    /\ mSite = MethodOut.site
    /\ mHelpersStripped = MethodOut.stripped
    /\ mLocalErrReported = MethodOut.localReported
    /\ mStreamHonoured = MethodOut.streamHonoured

    /\ IF table = "receiver"
       THEN /\ rObjMode \in ObjectModes
            /\ rSite \in MethodSites
            /\ rHasSelf \in BOOLEAN
            \* Complex mode does not produce Subscription site; Subscription mode only produces Subscription/Entity
            /\ (rObjMode = "complex") => (rSite # "subscription")
            /\ (rObjMode = "subscription") => (rSite \in {"subscription", "entity_single", "entity_batch", "entity_loader"})
            /\ (rObjMode \in {"object", "extends"}) => (rSite # "subscription")
       ELSE /\ rObjMode = "object" /\ rSite = "resolver" /\ rHasSelf = FALSE
    /\ rReceiver = ReceiverOut.receiver
    /\ rParentReceiver = ReceiverOut.parentReceiver
    /\ rNeedsArcThis = ReceiverOut.needsArcThis
    /\ rEmitsArcClone = ReceiverOut.emitsArcClone
    /\ rErr = ReceiverOut.err

    /\ IF table = "argdep"
       THEN /\ aHasDefault \in BOOLEAN
            /\ aHasDefaultSdl \in BOOLEAN
            /\ aHasExplicitDep \in BOOLEAN
            /\ aHasRustDep \in BOOLEAN
            /\ aDirectCallAddRustDep \in BOOLEAN
       ELSE /\ aHasDefault = FALSE /\ aHasDefaultSdl = FALSE /\ aHasExplicitDep = FALSE
            /\ aHasRustDep = FALSE /\ aDirectCallAddRustDep = FALSE
    /\ aErr = ArgDepOut.err
    /\ aDefaultEmitted = ArgDepOut.defEmitted
    /\ aDepCount = ArgDepOut.depCount

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Intended rules (all violated by the as-is code!)

\* Container rules
DescNotSilentlyDropped == (table = "container" /\ cDesc /\ ~cErr) => cDescEmitted
SubscriptionRejectsEntity == (table = "container" /\ cMode = "subscription" /\ cHasEntity) => cErr
SubscriptionRejectsImplements == (table = "container" /\ cMode = "subscription" /\ cImplements) => cErr
NoDuplicateContainerKey == (table = "container" /\ cDupKey) => cErr
NoInvalidContainerDirective == (table = "container" /\ cBadDir) => (~cBadDirAccepted /\ cErr)

\* Method rules
AllHelpersStripped == (table = "method") => mHelpersStripped
LocalErrorsNotDropped == (table = "method") => mLocalErrReported
StreamNotSilentlyDropped == (table = "method" /\ mHasStream /\ ~mHasSkip /\ mEntityCount = 0 /\ ~mErr) => mStreamHonoured

\* Receiver rules
ArcCloneHasBinding == (table = "receiver" /\ rEmitsArcClone) => rNeedsArcThis
ReceiverMutuallyExclusive == (table = "receiver") => ~(rReceiver /\ rParentReceiver)

\* Arg default & deprecation rules
DefaultAndDefaultSdlMutuallyExclusive == (table = "argdep" /\ aHasDefault /\ aHasDefaultSdl) => aErr
AtMostOneDeprecation == (table = "argdep") => (aDepCount <= 1)

\* Reachability probes
ProbeContainerOk == ~(table = "container" /\ ~cErr /\ cMode = "object")
ProbeMethodEntityOk == ~(table = "method" /\ mEntityCount = 1 /\ ~mErr /\ ~mHasSkip)
ProbeMethodFieldOk == ~(table = "method" /\ mEntityCount = 0 /\ ~mErr /\ mSite = "resolver")
ProbeReceiverComplexField == ~(table = "receiver" /\ rObjMode = "complex" /\ rParentReceiver)
ProbeArgDefaultExpr == ~(table = "argdep" /\ aDefaultEmitted = "expr")
=============================================================================
