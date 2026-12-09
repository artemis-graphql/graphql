-------------------------- MODULE SchemaEmissionAsIs --------------------------
\* As-is model of schema-level federation `@link` and `schema { ... }` emission
\* flags in crates/artemis-code-first/src/registry.rs (before making states explicit).
\*
\* Tracks:
\*   - federation: Option<FederationVersion>       (registry.rs:511)
\*   - suppress_federation_link: bool              (registry.rs:513)
\*   - federation_imports non-empty                (registry.rs:515)
\*   - query_type / mutation_type / subscription_type (registry.rs:507-509)
\*   - whether default-named Query/Mutation/Subscription objects were registered
\*   - into_parts(self) emission decisions         (registry.rs:805-872)
\*
\* Bounds: MaxSteps limits mutating calls before Finalize (model-only).
EXTENDS Naturals

CONSTANTS MaxSteps

VARIABLES
    federation,           \* "none" | "v2_3" | "v2_7"  (registry.rs:511)
    suppressFedLink,      \* BOOLEAN                   (registry.rs:513)
    hasImports,           \* BOOLEAN                   (!federation_imports.is_empty())
    lastExplicitFed,      \* model oracle: "none" | "enable" | "disable"
    lastFedVer,           \* model oracle: "v2_3" | "v2_7" (version of last set_federation)
    queryType,            \* "none" | "default" | "custom"  (registry.rs:507)
    mutationType,         \* "none" | "default" | "custom"  (registry.rs:508)
    subscriptionType,     \* "none" | "default" | "custom"  (registry.rs:509)
    regDefaultQuery,      \* whether object "Query" was registered via register_object
    regDefaultMutation,   \* whether object "Mutation" was registered via register_object
    regDefaultSub,        \* whether object "Subscription" was registered via register_object
    emittedLink,          \* whether into_parts emitted `extend schema @link(...)`
    emittedLinkVer,       \* "none" | "v2_3" | "v2_7"
    emittedSchemaDef,     \* whether into_parts emitted `schema { ... }`
    emittedQueryRoot,     \* whether `schema { ... }` included `query:`
    emittedMutationRoot,  \* whether `schema { ... }` included `mutation:`
    emittedSubRoot,       \* whether `schema { ... }` included `subscription:`
    finalized,
    steps                 \* model-only step counter

vars == <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
          queryType, mutationType, subscriptionType,
          regDefaultQuery, regDefaultMutation, regDefaultSub,
          emittedLink, emittedLinkVer, emittedSchemaDef,
          emittedQueryRoot, emittedMutationRoot, emittedSubRoot,
          finalized, steps>>

TypeOK ==
    /\ federation \in {"none", "v2_3", "v2_7"}
    /\ suppressFedLink \in BOOLEAN
    /\ hasImports \in BOOLEAN
    /\ lastExplicitFed \in {"none", "enable", "disable"}
    /\ lastFedVer \in {"v2_3", "v2_7"}
    /\ queryType \in {"none", "default", "custom"}
    /\ mutationType \in {"none", "default", "custom"}
    /\ subscriptionType \in {"none", "default", "custom"}
    /\ regDefaultQuery \in BOOLEAN
    /\ regDefaultMutation \in BOOLEAN
    /\ regDefaultSub \in BOOLEAN
    /\ emittedLink \in BOOLEAN
    /\ emittedLinkVer \in {"none", "v2_3", "v2_7"}
    /\ emittedSchemaDef \in BOOLEAN
    /\ emittedQueryRoot \in BOOLEAN
    /\ emittedMutationRoot \in BOOLEAN
    /\ emittedSubRoot \in BOOLEAN
    /\ finalized \in BOOLEAN
    /\ steps \in 0..MaxSteps

Init ==
    /\ federation = "none"
    /\ suppressFedLink = FALSE
    /\ hasImports = FALSE
    /\ lastExplicitFed = "none"
    /\ lastFedVer = "v2_3"
    /\ queryType = "none"
    /\ mutationType = "none"
    /\ subscriptionType = "none"
    /\ regDefaultQuery = FALSE
    /\ regDefaultMutation = FALSE
    /\ regDefaultSub = FALSE
    /\ emittedLink = FALSE
    /\ emittedLinkVer = "none"
    /\ emittedSchemaDef = FALSE
    /\ emittedQueryRoot = FALSE
    /\ emittedMutationRoot = FALSE
    /\ emittedSubRoot = FALSE
    /\ finalized = FALSE
    /\ steps = 0

CanAct == ~finalized /\ steps < MaxSteps    \* MaxSteps: model-only bound

\* registry.rs:580-582: `set_federation(ver)` sets `self.federation = Some(ver)`.
\* Does NOT clear `self.suppress_federation_link`!
SetFederation(ver) ==
    /\ CanAct
    /\ federation' = ver
    /\ lastExplicitFed' = "enable"
    /\ lastFedVer' = ver
    /\ steps' = steps + 1
    /\ UNCHANGED <<suppressFedLink, hasImports, queryType, mutationType, subscriptionType,
                   regDefaultQuery, regDefaultMutation, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

\* registry.rs:586-588: `disable_federation_link()` sets `self.suppress_federation_link = true`.
\* Leaves `self.federation` untouched.
DisableFederationLink ==
    /\ CanAct
    /\ suppressFedLink' = TRUE
    /\ lastExplicitFed' = "disable"
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, hasImports, lastFedVer, queryType, mutationType, subscriptionType,
                   regDefaultQuery, regDefaultMutation, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

\* registry.rs:540-545: `record_federation_import`
RecordFederationImport ==
    /\ CanAct
    /\ ~hasImports
    /\ hasImports' = TRUE
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, suppressFedLink, lastExplicitFed, lastFedVer,
                   queryType, mutationType, subscriptionType,
                   regDefaultQuery, regDefaultMutation, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

\* registry.rs:565-577: `set_query_type` / `set_mutation_type` / `set_subscription_type`
SetQueryType(kind) ==
    /\ CanAct
    /\ queryType' = kind
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
                   mutationType, subscriptionType,
                   regDefaultQuery, regDefaultMutation, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

SetMutationType(kind) ==
    /\ CanAct
    /\ mutationType' = kind
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
                   queryType, subscriptionType,
                   regDefaultQuery, regDefaultMutation, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

SetSubscriptionType(kind) ==
    /\ CanAct
    /\ subscriptionType' = kind
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
                   queryType, mutationType,
                   regDefaultQuery, regDefaultMutation, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

\* Direct registration of default-named root objects via `register_object` (without `set_*_type`).
RegisterDefaultQuery ==
    /\ CanAct
    /\ ~regDefaultQuery
    /\ regDefaultQuery' = TRUE
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
                   queryType, mutationType, subscriptionType,
                   regDefaultMutation, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

RegisterDefaultMutation ==
    /\ CanAct
    /\ ~regDefaultMutation
    /\ regDefaultMutation' = TRUE
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
                   queryType, mutationType, subscriptionType,
                   regDefaultQuery, regDefaultSub,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

RegisterDefaultSub ==
    /\ CanAct
    /\ ~regDefaultSub
    /\ regDefaultSub' = TRUE
    /\ steps' = steps + 1
    /\ UNCHANGED <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
                   queryType, mutationType, subscriptionType,
                   regDefaultQuery, regDefaultMutation,
                   emittedLink, emittedLinkVer, emittedSchemaDef,
                   emittedQueryRoot, emittedMutationRoot, emittedSubRoot, finalized>>

\* registry.rs:805-872: `into_parts(self)`
Finalize ==
    /\ ~finalized
    /\ finalized' = TRUE
    /\ LET emitLink == ~suppressFedLink /\ (federation /= "none" \/ hasImports)
           linkVer  == IF ~emitLink THEN "none"
                       ELSE IF federation /= "none" THEN federation ELSE "v2_3"
           needsSchema == queryType = "custom" \/ mutationType = "custom" \/ subscriptionType = "custom"
       IN
       /\ emittedLink' = emitLink
       /\ emittedLinkVer' = linkVer
       /\ emittedSchemaDef' = needsSchema
       /\ emittedQueryRoot' = (needsSchema /\ queryType /= "none")
       /\ emittedMutationRoot' = (needsSchema /\ mutationType /= "none")
       /\ emittedSubRoot' = (needsSchema /\ subscriptionType /= "none")
    /\ UNCHANGED <<federation, suppressFedLink, hasImports, lastExplicitFed, lastFedVer,
                   queryType, mutationType, subscriptionType,
                   regDefaultQuery, regDefaultMutation, regDefaultSub, steps>>

Terminated == finalized /\ UNCHANGED vars

Next ==
    \/ \E v \in {"v2_3", "v2_7"} : SetFederation(v)
    \/ DisableFederationLink
    \/ RecordFederationImport
    \/ \E k \in {"default", "custom"} : SetQueryType(k)
    \/ \E k \in {"default", "custom"} : SetMutationType(k)
    \/ \E k \in {"default", "custom"} : SetSubscriptionType(k)
    \/ RegisterDefaultQuery
    \/ RegisterDefaultMutation
    \/ RegisterDefaultSub
    \/ Finalize
    \/ Terminated

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Intended rules (properties)

\* Rule S-1: Explicit `set_federation(v)` as the last explicit federation call
\* must emit `extend schema @link(...)` with version `v`.
ExplicitFederationHonored ==
    (finalized /\ lastExplicitFed = "enable") => (emittedLink /\ emittedLinkVer = lastFedVer)

\* Rule S-2: Explicit `disable_federation_link()` as the last explicit federation
\* call must suppress `extend schema @link(...)` even if imports were recorded.
DisableFederationHonored ==
    (finalized /\ lastExplicitFed = "disable") => ~emittedLink

\* Rule S-3: With no explicit federation call, `@link` is emitted with v2.3 iff
\* federation imports were recorded.
AutoFederationHonored ==
    (finalized /\ lastExplicitFed = "none") =>
        (emittedLink <=> hasImports) /\ (emittedLink => emittedLinkVer = "v2_3")

\* Rule S-4: When `schema { ... }` is emitted (disabling GraphQL's implicit root
\* binding), every registered default root object (`Query`, `Mutation`,
\* `Subscription`) must be included alongside any explicitly configured roots.
SchemaDefPreservesRegisteredRoots ==
    (finalized /\ emittedSchemaDef) =>
        /\ ((regDefaultQuery \/ queryType /= "none") => emittedQueryRoot)
        /\ ((regDefaultMutation \/ mutationType /= "none") => emittedMutationRoot)
        /\ ((regDefaultSub \/ subscriptionType /= "none") => emittedSubRoot)

\* Rule S-5: `schema { ... }` is emitted iff at least one root has a custom name.
SchemaDefIffCustomRoot ==
    finalized =>
        (emittedSchemaDef <=> (queryType = "custom" \/ mutationType = "custom" \/ subscriptionType = "custom"))

\* Reachability probes (every probe must be REACHABLE).
ProbeExplicitFedLink == ~(finalized /\ emittedLink /\ emittedLinkVer = "v2_7")
ProbeAutoFedLink == ~(finalized /\ lastExplicitFed = "none" /\ emittedLink)
ProbeSuppressedAfterFed == ~(finalized /\ lastExplicitFed = "disable" /\ hasImports)
ProbeCustomSchemaDef == ~(finalized /\ emittedSchemaDef /\ emittedQueryRoot)
ProbeDefaultRootsNoSchemaDef == ~(finalized /\ ~emittedSchemaDef /\ regDefaultQuery)
=============================================================================
