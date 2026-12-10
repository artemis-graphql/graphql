----------------------------- MODULE Expansion -----------------------------
\* What one macro invocation reports and emits when something is wrong:
\* `function` and `resolvers` (src/item.rs), the unified derives (src/derive.rs),
\* and code-first `#[object]` / `Union` / `Interface` (`src/code_first/{object,derives}.rs`).
\* The as-is model is asis/ExpansionAsIs.tla (and asis/ObjectAttrsAsIs.tla for
\* code-first `#[object]`).
\*
\* One row per kind of item and set of independent problems:
\*   argsSyntax   the attribute arguments do not parse
\*   argsKey      they parse, with an unknown / misplaced key
\*   targetErr    the target is wrong (`#[resolver]` without a type,
\*                `#[entity("x")]`, ...), the arguments being fine
\*   needsType    the marker needs a type it is not given by default
\*                (`#[resolver]` / `#[entity]` outside `#[resolvers(T)]`)
\*   paramErr     a parameter (or, for a derive, a field) is wrong
\*   schemaErr    the schema cannot be loaded
\*   sdlErr       the item disagrees with the SDL
\*   planErr      a function that must return a stream returns nothing
\*                (`plan_registration`: `#[subscription]`, or `stream`)
\* for each marker of a function: a field resolver (`#[query]`, ...), a
\* subscribe resolver (`#[subscription]`) or a list-stream resolver
\* (`stream`), which all go through `function` / `resolvers`.
\* The outcome is the set of problems reported, whether the emitted item
\* still carries parameter attributes (`#[data]`, `#[arg]`, ...: rustc then
\* adds "cannot find attribute" errors), and whether the generated
\* `register_*` function / `Registration` / `FromValue` impl is emitted
\* (without it every use of the item is a second, unrelated error).
\*
\* A second table, `StreamHint`: a field resolver (no `stream`) returning
\* `impl Stream` (PR #37's M-1), and the diagnostic it gets
\* (`decide_stream_hint`, `misplaced_stream`) by what its field is, as
\* far as the expansion knows: unknown (no schema, or no such field), a
\* list field, a field of the subscription root, any other field. With no
\* target (the arguments are wrong) nothing is reported: whether `stream`
\* was meant is in those arguments (`NoSpuriousTargetError`). Pinned by tests/implicit_states.rs
\* `stream_hints_agree_with_the_model`.
EXTENDS FiniteSets

Kinds == {"fn", "method", "derive", "object_method", "cf_derive"}
Markers == {"field", "subscription", "stream"}
Fields == {"unknown", "list", "subscriptionRoot", "single"}

VARIABLES table, kind, marker, argsSyntax, argsKey, targetErr, needsType, paramErr,
          schemaErr, sdlErr, planErr, reported, stripped, implEmitted, streamed, hint

inputs == <<table, kind, marker, argsSyntax, argsKey, targetErr, needsType, paramErr,
            schemaErr, sdlErr, planErr, streamed>>
vars == <<inputs, reported, stripped, implEmitted, hint>>

If(c, x) == IF c THEN {x} ELSE {}

\* `function` and, per method, `resolvers`: a target is computed only from
\* arguments that parsed; parameters are always parsed (a fallback site
\* when the target is unknown), which reports their errors and strips
\* their parameter attributes; the SDL is checked when target and schema are
\* known; the registration is planned when the target is known.
TargetKnown == ~argsSyntax /\ ~argsKey /\ ~targetErr
FnOutcome ==
    [reported |-> If(argsSyntax \/ argsKey, "args")
                  \cup If(targetErr /\ ~argsSyntax /\ ~argsKey, "target")
                  \cup If(paramErr, "param") \cup If(schemaErr, "schema")
                  \cup If(TargetKnown /\ ~schemaErr /\ sdlErr, "sdl")
                  \cup If(TargetKnown /\ planErr, "plan"),
     stripped |-> TRUE, implEmitted |-> TRUE]
MethodOutcome == FnOutcome

\* derives: every problem is reported; without errors the impls, with
\* errors placeholder impls next to them (`fallback`).
DeriveOutcome ==
    LET r == If(argsSyntax \/ argsKey, "args") \cup If(paramErr, "param") \cup If(schemaErr, "schema")
             \cup If(~schemaErr /\ sdlErr, "sdl")
    IN [reported |-> r, stripped |-> TRUE, implEmitted |-> TRUE]

\* `object_method` (`src/code_first/object.rs`): drains all method-level
\* macro attributes up front and strips parameter helpers on every path
\* (including entity attr parse/form errors), parses parameters with a
\* fallback site when the entity attr fails, and emits the stripped item
\* alongside any compile errors. No SDL file is loaded.
ObjectMethodOutcome ==
    [reported |-> If(argsSyntax \/ argsKey, "args")
                  \cup If(targetErr /\ ~argsSyntax /\ ~argsKey, "target")
                  \cup If(paramErr, "param")
                  \cup If(TargetKnown /\ planErr, "plan"),
     stripped |-> TRUE, implEmitted |-> TRUE]

\* `cf_derive` (`src/code_first/derives.rs` `Union` / `Interface`):
\* reports every error and emits placeholder `IntoValue`, `GraphQLType`,
\* and `OutputType` impls alongside them (`emit_fallback_output_impls`).
CfDeriveOutcome ==
    [reported |-> If(argsSyntax \/ argsKey, "args") \cup If(paramErr, "param"),
     stripped |-> TRUE, implEmitted |-> TRUE]

Outcome == CASE kind = "fn" -> FnOutcome
             [] kind = "method" -> MethodOutcome
             [] kind = "derive" -> DeriveOutcome
             [] kind = "object_method" -> ObjectMethodOutcome
             [] kind = "cf_derive" -> CfDeriveOutcome

\* `decide_stream_hint`: "either" names both ways a stream is returned
\* (`stream` on a list field, `#[subscription]` on a subscription root
\* field), "addStream" says to add `stream`, "oneValue" says the field
\* returns one value, "reported" leaves it to the SDL check's error (a
\* field resolver on the subscription root, pointed to `#[subscription]`).
Hint == CASE streamed = "unknown" -> "either"
          [] streamed = "list" -> "addStream"
          [] streamed = "subscriptionRoot" -> "reported"
          [] streamed = "single" -> "oneValue"

Init ==
    /\ table \in {"outcome", "hint"}
    /\ IF table = "outcome"
       THEN /\ kind \in Kinds /\ marker \in Markers
            /\ argsSyntax \in BOOLEAN /\ argsKey \in BOOLEAN /\ targetErr \in BOOLEAN
            /\ needsType \in BOOLEAN /\ paramErr \in BOOLEAN /\ schemaErr \in BOOLEAN
            /\ sdlErr \in BOOLEAN /\ planErr \in BOOLEAN
            \* a derive has no target (nor marker); an argument syntax error
            \* hides key errors; only a stream-returning marker has a plan
            \* refusing a unit return
            /\ kind = "derive" => (~targetErr /\ ~needsType /\ marker = "field")
            /\ kind = "object_method" => (~schemaErr /\ ~sdlErr)
            /\ kind = "cf_derive" => (~targetErr /\ ~needsType /\ ~schemaErr /\ ~sdlErr /\ marker = "field")
            /\ argsSyntax => ~argsKey
            /\ planErr => (kind \notin {"derive", "cf_derive"} /\ marker \in {"subscription", "stream"})
            /\ streamed = "unknown"
       ELSE /\ kind = "fn" /\ marker = "field" /\ streamed \in Fields
            /\ argsSyntax = FALSE /\ argsKey = FALSE /\ targetErr = FALSE /\ needsType = FALSE
            /\ paramErr = FALSE /\ schemaErr = FALSE /\ sdlErr = FALSE /\ planErr = FALSE
    /\ reported = Outcome.reported /\ stripped = Outcome.stripped /\ implEmitted = Outcome.implEmitted
    /\ hint = IF table = "hint" THEN Hint ELSE "none"

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
Clean == ~argsSyntax /\ ~argsKey /\ ~targetErr /\ ~paramErr /\ ~schemaErr /\ ~sdlErr /\ ~planErr

\* Every independent problem is reported in the same build.
ArgsReported == (argsSyntax \/ argsKey) => "args" \in reported
ParamErrorsReported == paramErr => "param" \in reported
SchemaErrorsReported == schemaErr => "schema" \in reported
\* A stream-returning function that returns nothing is told so, whenever
\* its target is known.
PlanErrorsReported == (planErr /\ TargetKnown) => "plan" \in reported
\* Nothing is reported that is not wrong: no follow-on errors of the
\* macro's own (a target error invented from arguments that did not parse).
NoSpuriousTargetError == "target" \in reported => (targetErr /\ ~argsSyntax /\ ~argsKey)
\* The item compiles on its own: rustc adds no errors of its own.
HelpersStripped == stripped
ImplEmitted == implEmitted
\* A clean item reports nothing.
CleanIsSilent == Clean => reported = {}

\* StreamHint: the diagnostic never sends the user the wrong way. It says
\* to add `stream` only for a list field, says "one value" only for a
\* field that is neither a list nor a subscription field, names both ways
\* only when the field is unknown, and adds no second error to the SDL
\* check's for a field of the subscription root.
HintAddStreamOnlyForLists == hint = "addStream" => streamed = "list"
HintOneValueOnlyForSingles == hint = "oneValue" => streamed = "single"
HintSpecificWhenKnown == (table = "hint" /\ streamed # "unknown") => hint # "either"
HintOneErrorOnSubscriptionRoot == streamed = "subscriptionRoot" => hint = "reported"

ProbeClean == ~(Clean /\ kind = "method")
ProbeStreamClean == ~(Clean /\ marker = "stream" /\ kind = "method")
ProbePlanReported == ~("plan" \in reported /\ marker = "stream")
ProbeHintAddStream == hint # "addStream"
ProbeHintEither == hint # "either"
ProbeSdlReported == ~("sdl" \in reported /\ kind = "method")
ProbeDeriveError == ~(kind = "derive" /\ "param" \in reported)
ProbeObjectMethodError == ~(kind = "object_method" /\ "args" \in reported /\ "param" \in reported /\ stripped)
ProbeCfDeriveError == ~(kind = "cf_derive" /\ "param" \in reported /\ implEmitted)
ProbeTargetReported == ~("target" \in reported /\ kind = "fn")
=============================================================================
