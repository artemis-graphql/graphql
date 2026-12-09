----------------------- MODULE ResolverRegistryAsIs -----------------------
\* As-is model of `ResolverRegistry` dual-map sync (`fields` vs `list_streams`,
\* `crates/artemis-core/src/resolver.rs:718-1028`), per-request resolver
\* override lookup under `@stream` (`crates/artemis-core/src/incremental/exec.rs:
\* 2495-2506, 2559-2626`), and `ServerBuilder::apply_wirings` wrapping a field
\* (`crates/artemis-server/src/builder.rs:1838-1851, 2231-2274`).
\*
\* Models a single `(TypeName, FieldName)` coordinate through:
\*   1. Schema registration (`register_field` / `register_list_stream`, bounded
\*      by `MaxSchemaSteps = 2`).
\*   2. Optional directive wiring (`apply_wirings`, which reads `get_field`,
\*      wraps it or falls back to `PropertyResolver`, and calls `register_field`).
\*   3. Optional per-request override registry (`ExecutionRequest::with_resolvers`,
\*      bounded by `MaxReqSteps = 2`).
\*   4. Execution of a plain query (`{ f }`) or an active `@stream` query
\*      (`{ f @stream(initialCount: 1) }`).
\*
\* Every guard and write matches the current code:
\*   - `register_field` (resolver.rs:759-776) writes `fields` ONLY; it leaves
\*     `list_streams` untouched.
\*   - `register_list_stream` (resolver.rs:908-930) writes BOTH `fields`
\*     (wrapped in `CollectListStream`) and `list_streams`.
\*   - `@stream` lookup (incremental/exec.rs:2495-2503) checks
\*     `req.get_list_stream().or_else(|| schema.get_list_stream())` independently
\*     of `req.get_field()`.
EXTENDS Integers, FiniteSets

MaxSchemaSteps == 2
MaxReqSteps == 2

SchemaFieldIds == {"r1", "r2"}
SchemaStreamIds == {"s1", "s2"}

CollectOf(s) ==
    CASE s = "s1"    -> "collect_s1"
      [] s = "s2"    -> "collect_s2"
      [] s = "req_s" -> "collect_req_s"

WrapOf(f) ==
    CASE f = "none"       -> "wrapped_prop"
      [] f = "r1"         -> "wrapped_r1"
      [] f = "r2"         -> "wrapped_r2"
      [] f = "collect_s1" -> "wrapped_collect_s1"
      [] f = "collect_s2" -> "wrapped_collect_s2"

SchemaFieldVals ==
    {"none", "r1", "r2", "collect_s1", "collect_s2",
     "wrapped_prop", "wrapped_r1", "wrapped_r2",
     "wrapped_collect_s1", "wrapped_collect_s2"}

SchemaStreamVals == {"none", "s1", "s2"}
ReqFieldVals == {"none", "req_r", "collect_req_s"}
ReqStreamVals == {"none", "req_s"}
LatestKinds == {"none", "field", "list_stream", "wired"}

VARIABLES
    phase,             \* "schema" | "request" | "executed"
    schemaSteps,       \* 0..MaxSchemaSteps (model-only bound)
    reqSteps,          \* 0..MaxReqSteps (model-only bound)
    \* AS-IS state of schema ResolverRegistry (resolver.rs:719, 722)
    schemaField,       \* SchemaFieldVals
    schemaStream,      \* SchemaStreamVals
    \* AS-IS state of per-request ResolverRegistry (executor.rs:71)
    reqField,          \* ReqFieldVals
    reqStream,         \* ReqStreamVals
    \* Ghost ground truth: last registration applied to each registry
    schemaLatestKind,  \* LatestKinds
    schemaLatestId,    \* SchemaFieldVals \cup SchemaStreamVals
    directiveApplied,  \* BOOLEAN
    reqLatestKind,     \* {"none", "field", "list_stream"}
    reqLatestId,       \* {"none", "req_r", "req_s"}
    \* Execution observation (incremental/exec.rs:2495-2626)
    queryMode,         \* "none" | "plain" | "stream"
    executed           \* SchemaFieldVals \cup SchemaStreamVals \cup ReqFieldVals \cup ReqStreamVals \cup {"default"}

vars == <<phase, schemaSteps, reqSteps,
          schemaField, schemaStream, reqField, reqStream,
          schemaLatestKind, schemaLatestId, directiveApplied,
          reqLatestKind, reqLatestId, queryMode, executed>>

TypeOK ==
    /\ phase \in {"schema", "request", "executed"}
    /\ schemaSteps \in 0..MaxSchemaSteps
    /\ reqSteps \in 0..MaxReqSteps
    /\ schemaField \in SchemaFieldVals
    /\ schemaStream \in SchemaStreamVals
    /\ reqField \in ReqFieldVals
    /\ reqStream \in ReqStreamVals
    /\ schemaLatestKind \in LatestKinds
    /\ schemaLatestId \in SchemaFieldVals \cup SchemaStreamVals
    /\ directiveApplied \in BOOLEAN
    /\ reqLatestKind \in {"none", "field", "list_stream"}
    /\ reqLatestId \in {"none", "req_r", "req_s"}
    /\ queryMode \in {"none", "plain", "stream"}
    /\ executed \in SchemaFieldVals \cup SchemaStreamVals \cup ReqFieldVals \cup ReqStreamVals \cup {"default"}

Init ==
    /\ phase = "schema"
    /\ schemaSteps = 0
    /\ reqSteps = 0
    /\ schemaField = "none"
    /\ schemaStream = "none"
    /\ reqField = "none"
    /\ reqStream = "none"
    /\ schemaLatestKind = "none"
    /\ schemaLatestId = "none"
    /\ directiveApplied = FALSE
    /\ reqLatestKind = "none"
    /\ reqLatestId = "none"
    /\ queryMode = "none"
    /\ executed = "none"

\* `ResolverRegistry::register_field` on schema registry (resolver.rs:759-776).
\* AS-IS: writes `fields` only; does NOT clear `list_streams`.
SchemaRegisterField(r) ==
    /\ phase = "schema"
    /\ schemaSteps < MaxSchemaSteps
    /\ schemaSteps' = schemaSteps + 1
    /\ schemaField' = r
    /\ schemaLatestKind' = "field"
    /\ schemaLatestId' = r
    /\ UNCHANGED <<phase, reqSteps, schemaStream, reqField, reqStream,
                   directiveApplied, reqLatestKind, reqLatestId, queryMode, executed>>

\* `ResolverRegistry::register_list_stream` on schema registry (resolver.rs:908-930).
\* Writes BOTH `fields` (CollectListStream) and `list_streams`.
SchemaRegisterListStream(s) ==
    /\ phase = "schema"
    /\ schemaSteps < MaxSchemaSteps
    /\ schemaSteps' = schemaSteps + 1
    /\ schemaField' = CollectOf(s)
    /\ schemaStream' = s
    /\ schemaLatestKind' = "list_stream"
    /\ schemaLatestId' = s
    /\ UNCHANGED <<phase, reqSteps, reqField, reqStream,
                   directiveApplied, reqLatestKind, reqLatestId, queryMode, executed>>

\* Build completes without a directive wiring on this field.
FinishBuildNoWiring ==
    /\ phase = "schema"
    /\ phase' = "request"
    /\ UNCHANGED <<schemaSteps, reqSteps, schemaField, schemaStream, reqField, reqStream,
                   schemaLatestKind, schemaLatestId, directiveApplied,
                   reqLatestKind, reqLatestId, queryMode, executed>>

\* `ServerBuilder::apply_wirings` (crates/artemis-server/src/builder.rs:2233-2247, 2273).
\* Reads `schema.resolvers().get_field(...)`, wraps it (or `PropertyResolver` if None),
\* and calls `registry.register_field(t, f, wrapped)` -- leaving `list_streams` untouched!
ApplyDirectiveWiring ==
    /\ phase = "schema"
    /\ LET wrapped == WrapOf(schemaField)
       IN /\ schemaField' = wrapped
          /\ schemaLatestKind' = "wired"
          /\ schemaLatestId' = wrapped
          /\ directiveApplied' = TRUE
          /\ phase' = "request"
    /\ UNCHANGED <<schemaSteps, reqSteps, schemaStream, reqField, reqStream,
                   reqLatestKind, reqLatestId, queryMode, executed>>

\* `ResolverRegistry::register_field` on per-request override registry (resolver.rs:759-776).
ReqRegisterField ==
    /\ phase = "request"
    /\ reqSteps < MaxReqSteps
    /\ reqSteps' = reqSteps + 1
    /\ reqField' = "req_r"
    /\ reqLatestKind' = "field"
    /\ reqLatestId' = "req_r"
    /\ UNCHANGED <<phase, schemaSteps, schemaField, schemaStream, reqStream,
                   schemaLatestKind, schemaLatestId, directiveApplied, queryMode, executed>>

\* `ResolverRegistry::register_list_stream` on per-request override registry (resolver.rs:908-930).
ReqRegisterListStream ==
    /\ phase = "request"
    /\ reqSteps < MaxReqSteps
    /\ reqSteps' = reqSteps + 1
    /\ reqField' = CollectOf("req_s")
    /\ reqStream' = "req_s"
    /\ reqLatestKind' = "list_stream"
    /\ reqLatestId' = "req_s"
    /\ UNCHANGED <<phase, schemaSteps, schemaField, schemaStream,
                   schemaLatestKind, schemaLatestId, directiveApplied, queryMode, executed>>

\* Execute the field in plain or `@stream` mode (`crates/artemis-core/src/incremental/exec.rs:
\* 2495-2506, 2559-2626`).
\* AS-IS: when `mode = "stream"`, `list_stream` does
\*   `req.get_list_stream().or_else(|| schema.get_list_stream())`
\* without checking whether `req.get_field()` already overrode the field.
Execute(mode) ==
    /\ phase = "request"
    /\ LET fieldFallback ==
               IF reqField # "none" THEN reqField
               ELSE IF schemaField # "none" THEN schemaField
               ELSE "default"
           streamLookup ==
               IF reqStream # "none" THEN reqStream ELSE schemaStream
       IN executed' =
              IF mode = "stream" /\ streamLookup # "none"
              THEN streamLookup
              ELSE fieldFallback
    /\ queryMode' = mode
    /\ phase' = "executed"
    /\ UNCHANGED <<schemaSteps, reqSteps, schemaField, schemaStream, reqField, reqStream,
                   schemaLatestKind, schemaLatestId, directiveApplied,
                   reqLatestKind, reqLatestId>>

Terminated ==
    /\ phase = "executed"
    /\ UNCHANGED vars

Next ==
    \/ \E r \in SchemaFieldIds : SchemaRegisterField(r)
    \/ \E s \in SchemaStreamIds : SchemaRegisterListStream(s)
    \/ FinishBuildNoWiring
    \/ ApplyDirectiveWiring
    \/ ReqRegisterField
    \/ ReqRegisterListStream
    \/ \E m \in {"plain", "stream"} : Execute(m)
    \/ Terminated

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Intended invariants

\* Dual maps must stay in sync with the latest registration in each registry.
MapsInSync ==
    /\ (schemaStream # "none") <=> (schemaLatestKind = "list_stream")
    /\ (schemaStream # "none") => (schemaField = CollectOf(schemaStream))
    /\ (reqStream # "none") <=> (reqLatestKind = "list_stream")
    /\ (reqStream # "none") => (reqField = CollectOf(reqStream))

\* Bug 1: overwriting a list_stream with register_field on the same registry must
\* run the new field resolver under BOTH plain and `@stream` queries.
SameRegistryOverrideEffective ==
    (phase = "executed" /\ ~directiveApplied /\ reqLatestKind = "none") =>
        CASE schemaLatestKind = "none"        -> executed = "default"
          [] schemaLatestKind = "field"       -> executed = schemaLatestId
          [] schemaLatestKind = "list_stream" ->
                 executed = (IF queryMode = "stream"
                             THEN schemaLatestId
                             ELSE CollectOf(schemaLatestId))
          [] OTHER -> TRUE

\* Bug 2: a per-request `with_resolvers` override takes precedence over the schema
\* registry under BOTH plain and `@stream` queries (never falls through to the
\* schema's ListStreamResolver when overridden by a FieldResolver).
RequestOverridePrecedence ==
    (phase = "executed" /\ reqLatestKind # "none") =>
        CASE reqLatestKind = "field"       -> executed = reqLatestId
          [] reqLatestKind = "list_stream" ->
                 executed = (IF queryMode = "stream"
                             THEN reqLatestId
                             ELSE CollectOf(reqLatestId))
          [] OTHER -> TRUE

\* Bug 3: a directive wiring applied to a schema field must never be bypassed by
\* `@stream` (when no per-request override replaces it).
DirectiveWiringNotBypassed ==
    (phase = "executed" /\ directiveApplied /\ reqLatestKind = "none") =>
        executed = schemaLatestId

\* Reachability probes (each expected to be violated / REACHABLE)
ProbePlainListStream == ~(phase = "executed" /\ queryMode = "plain" /\ executed = "collect_s1")
ProbeStreamedListStream == ~(phase = "executed" /\ queryMode = "stream" /\ executed = "s1" /\ ~directiveApplied /\ reqLatestKind = "none")
ProbeReqListStreamOverride == ~(phase = "executed" /\ queryMode = "stream" /\ executed = "req_s")
ProbeWiredField == ~(phase = "executed" /\ directiveApplied /\ executed = "wrapped_r1")
ProbeDefaultField == ~(phase = "executed" /\ executed = "default")
=============================================================================
