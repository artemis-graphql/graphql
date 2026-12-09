--------------------------- MODULE ModelBuildAsIs ---------------------------
\* As-is model of `Model::build` federation detection and root resolution
\* (crates/artemis-codegenerator/src/model.rs:278-288, 413-420, 535-617,
\* 644-788, 895-958).
\*
\* Models the exact guards and writes of the current code over any ordering of
\* SDL definitions:
\*   - `schemaDef`:   `schema { query: CustomQ }`
\*   - `schemaExt`:   `extend schema { mutation: extMutTarget }`
\*   - `fedType`:     `scalar _Any` (a federation built-in type)
\*   - `keyType`:     `type Entity @key(fields: "id") { id: ID! }`
\*   - `queryType`:   `type Query { _service: _Service, ok: Boolean }`
\*   - `mutType`:     `type Mutation { go: Boolean }`
\*
\* `hasLink` represents whether `federation_names(&docs)` found a federation
\* `@link` directive on a schema definition or extension before the loop.

EXTENDS FiniteSets

Ops == {"Query", "Mutation"}
Types == {"_Any", "Entity", "Query", "Mutation", "CustomQ", "CustomM"}
ExtTargets == {"CustomM", "CustomQ"}

VARIABLES
    \* Immutable input configuration (the SDL contents before ordering)
    hasLink,        \* federation @link present (model.rs:335-395)
    hasSchemaDef,   \* `schema { query: CustomQ }` present
    hasSchemaExt,   \* `extend schema { mutation: extMutTarget }` present
    extMutTarget,   \* target of `extend schema { mutation: ... }`
    hasFedType,     \* `scalar _Any` present
    hasKeyType,     \* `type Entity @key` present
    hasMutType,     \* `type Mutation` present
    \* Mutable builder state (model.rs:278-288, 413-420)
    pending,        \* definitions not yet visited by `add_document`
    phase,          \* "add" | "done"
    federated,      \* Model::federated (model.rs:287, 459, 615)
    explicitRoots,  \* Builder::explicit_roots (model.rs:419, 465, 539, 543)
    roots,          \* Model::roots[Query|Mutation] (model.rs:285, 556, 922)
    types,          \* set of type names added to Model::types (model.rs:606)
    typeRootOp,     \* TypeDef::root_op per type (model.rs:227, 937)
    queryHasService,\* whether `Query` still carries `_service` (model.rs:955)
    fieldExternal   \* whether an `@external` field kept `external = true` (model.rs:785, 945)

vars == <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
          hasKeyType, hasMutType, pending, phase, federated, explicitRoots,
          roots, types, typeRootOp, queryHasService, fieldExternal>>

InitialPending(sd, se, ft, kt, mt) ==
    {"queryType"}
    \cup (IF sd THEN {"schemaDef"} ELSE {})
    \cup (IF se THEN {"schemaExt"} ELSE {})
    \cup (IF ft THEN {"fedType"} ELSE {})
    \cup (IF kt THEN {"keyType"} ELSE {})
    \cup (IF mt THEN {"mutType"} ELSE {})

Init ==
    /\ hasLink \in BOOLEAN
    /\ hasSchemaDef \in BOOLEAN
    /\ hasSchemaExt \in BOOLEAN
    /\ extMutTarget \in ExtTargets
    /\ (~hasSchemaExt) => extMutTarget = "CustomM"
    /\ hasFedType \in BOOLEAN
    /\ hasKeyType \in BOOLEAN
    /\ hasMutType \in BOOLEAN
    /\ pending = InitialPending(hasSchemaDef, hasSchemaExt, hasFedType, hasKeyType, hasMutType)
    /\ phase = "add"
    \* model.rs:459: `federated: linked`
    /\ federated = hasLink
    \* model.rs:465: `explicit_roots: false`
    /\ explicitRoots = FALSE
    \* model.rs:458: `roots: [None, None, None]`
    /\ roots = [op \in Ops |-> "none"]
    /\ types = {}
    /\ typeRootOp = [t \in Types |-> "none"]
    /\ queryHasService = FALSE
    /\ fieldExternal = FALSE

\* model.rs:538-541: `ast::Definition::Schema(s)`
AddSchemaDef ==
    /\ phase = "add"
    /\ "schemaDef" \in pending
    /\ pending' = pending \ {"schemaDef"}
    /\ explicitRoots' = TRUE
    /\ roots' = [roots EXCEPT !["Query"] = "CustomQ"]
    /\ types' = types \cup {"CustomQ"}
    /\ UNCHANGED <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
                   hasKeyType, hasMutType, phase, federated, typeRootOp,
                   queryHasService, fieldExternal>>

\* model.rs:542-545: `ast::Definition::SchemaExtension(s)` with non-empty roots
AddSchemaExt ==
    /\ phase = "add"
    /\ "schemaExt" \in pending
    /\ pending' = pending \ {"schemaExt"}
    \* BUG 2 (model.rs:543): `self.explicit_roots |= !s.root_operation_types.is_empty()`
    /\ explicitRoots' = TRUE
    /\ roots' = [roots EXCEPT !["Mutation"] = extMutTarget]
    /\ types' = IF extMutTarget = "CustomM" THEN types \cup {"CustomM"} ELSE types
    /\ UNCHANGED <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
                   hasKeyType, hasMutType, phase, federated, typeRootOp,
                   queryHasService, fieldExternal>>

\* model.rs:562-566 (`entry`) for a federation type (`scalar _Any`)
AddFedType ==
    /\ phase = "add"
    /\ "fedType" \in pending
    /\ pending' = pending \ {"fedType"}
    \* BUG 1 (model.rs:564): `if self.model.federated && is_federation_type(key) { return None; }`
    \* Reads `federated` BEFORE later `@key` directives have been seen!
    /\ types' = IF federated THEN types ELSE types \cup {"_Any"}
    /\ UNCHANGED <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
                   hasKeyType, hasMutType, phase, federated, explicitRoots,
                   roots, typeRootOp, queryHasService, fieldExternal>>

\* model.rs:644-702 + 757-758 + 610-617 (`add_type` -> `add_body` -> `note_federation`)
AddKeyType ==
    /\ phase = "add"
    /\ "keyType" \in pending
    /\ pending' = pending \ {"keyType"}
    /\ types' = types \cup {"Entity"}
    \* model.rs:615: `self.model.federated = true`
    /\ federated' = TRUE
    \* model.rs:785: `@external` recorded on fields during `add_body`
    /\ fieldExternal' = TRUE
    /\ UNCHANGED <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
                   hasKeyType, hasMutType, phase, explicitRoots, roots,
                   typeRootOp, queryHasService>>

\* model.rs:644-702: `type Query { _service: _Service, ok: Boolean }`
AddQueryType ==
    /\ phase = "add"
    /\ "queryType" \in pending
    /\ pending' = pending \ {"queryType"}
    /\ types' = types \cup {"Query"}
    /\ queryHasService' = TRUE
    \* Suppose `Query` or another type has an `@external` field when non-federated too
    /\ UNCHANGED <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
                   hasKeyType, hasMutType, phase, federated, explicitRoots,
                   roots, typeRootOp, fieldExternal>>

\* model.rs:644-702: `type Mutation { go: Boolean }`
AddMutType ==
    /\ phase = "add"
    /\ "mutType" \in pending
    /\ pending' = pending \ {"mutType"}
    /\ types' = types \cup {"Mutation"}
    /\ UNCHANGED <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
                   hasKeyType, hasMutType, phase, federated, explicitRoots,
                   roots, typeRootOp, queryHasService, fieldExternal>>

\* model.rs:895-958 (`finish`)
Finish ==
    /\ phase = "add"
    /\ pending = {}
    /\ phase' = "done"
    \* model.rs:914-925: default roots only bound when `!explicit_roots`
    /\ LET finalRoots ==
            IF ~explicitRoots THEN
                [op \in Ops |->
                    IF op = "Query" /\ "Query" \in types THEN "Query"
                    ELSE IF op = "Mutation" /\ "Mutation" \in types THEN "Mutation"
                    ELSE roots[op]]
            ELSE roots
       IN
       /\ roots' = finalRoots
       \* model.rs:926-939: loops Query then Mutation, so Mutation OVERWRITES Query!
       /\ typeRootOp' = [t \in Types |->
            IF finalRoots["Mutation"] = t /\ t \in types THEN "Mutation"
            ELSE IF finalRoots["Query"] = t /\ t \in types THEN "Query"
            ELSE "none"]
       \* model.rs:943-947: clear `@external` when `!federated`
       /\ fieldExternal' = IF federated THEN fieldExternal ELSE FALSE
       \* model.rs:948-956: strip `_service` / `_entities` from `roots[0]` when `federated`
       /\ queryHasService' =
            IF federated /\ finalRoots["Query"] = "Query" /\ "Query" \in types
            THEN FALSE
            ELSE queryHasService
    /\ UNCHANGED <<hasLink, hasSchemaDef, hasSchemaExt, extMutTarget, hasFedType,
                   hasKeyType, hasMutType, pending, federated, explicitRoots, types>>

Terminated == phase = "done" /\ UNCHANGED vars

Next ==
    \/ AddSchemaDef
    \/ AddSchemaExt
    \/ AddFedType
    \/ AddKeyType
    \/ AddQueryType
    \/ AddMutType
    \/ Finish
    \/ Terminated

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* model.rs:497-507 (`Model::root_operation`): checks Query first, then Mutation!
RootOperationLookup(t) ==
    IF roots["Query"] = t THEN "Query"
    ELSE IF roots["Mutation"] = t THEN "Mutation"
    ELSE "none"

TypeOK ==
    /\ hasLink \in BOOLEAN
    /\ hasSchemaDef \in BOOLEAN
    /\ hasSchemaExt \in BOOLEAN
    /\ extMutTarget \in ExtTargets
    /\ hasFedType \in BOOLEAN
    /\ hasKeyType \in BOOLEAN
    /\ hasMutType \in BOOLEAN
    /\ phase \in {"add", "done"}
    /\ federated \in BOOLEAN
    /\ explicitRoots \in BOOLEAN
    /\ types \subseteq Types
    /\ queryHasService \in BOOLEAN
    /\ fieldExternal \in BOOLEAN

\* Rule 1: In any federated subgraph (v1 or v2), federation built-in types
\* (`_Any`, `_Service`, ...) must NEVER enter `Model::types`, regardless of
\* definition order.
FederationTypesAlwaysSkipped ==
    (phase = "done" /\ federated) => ("_Any" \notin types)

\* Rule 2: Without an explicit `schema { ... }` block, `type Query` is always
\* bound as the Query root (even when `extend schema { mutation: ... }` exists).
ImplicitQueryPreserved ==
    (phase = "done" /\ ~hasSchemaDef) => roots["Query"] = "Query"

\* Rule 3: An `extend schema { mutation: T }` binding is never overwritten by
\* default `type Mutation`.
SchemaExtensionRootPreserved ==
    (phase = "done" /\ hasSchemaExt) => roots["Mutation"] = extMutTarget

\* Rule 4: `Model::root_operation(t)` and `TypeDef::root_op` must agree for
\* every type in `types`.
RootOpAgreesWithRoots ==
    (phase = "done") => \A t \in types : typeRootOp[t] = RootOperationLookup(t)

\* Rule 5: In a federated subgraph without explicit `schema { ... }`, `_service`
\* is always stripped from `Query`.
ServiceFieldStripped ==
    (phase = "done" /\ federated /\ ~hasSchemaDef) => ~queryHasService

\* Rule 6: `@external` is never left true outside federation.
ExternalOnlyInFederation ==
    (phase = "done" /\ ~federated) => ~fieldExternal

\* Reachability probes (each MUST fail in a valid model).
ProbePlain == ~(phase = "done" /\ ~federated /\ ~hasSchemaDef /\ ~hasSchemaExt)
ProbeFedV2 == ~(phase = "done" /\ hasLink /\ federated /\ hasFedType /\ "_Any" \notin types)
ProbeFedV1KeyFirst == ~(phase = "done" /\ ~hasLink /\ federated /\ hasFedType /\ "_Any" \notin types)
ProbeExplicitSchema == ~(phase = "done" /\ hasSchemaDef /\ roots["Query"] = "CustomQ")
ProbeSchemaExt == ~(phase = "done" /\ hasSchemaDef /\ hasSchemaExt)
=============================================================================
