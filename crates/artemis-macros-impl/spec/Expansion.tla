----------------------------- MODULE Expansion -----------------------------
\* What one macro invocation reports and emits when something is wrong:
\* `function` and `resolvers` (src/item.rs) and the three derives
\* (src/derive.rs). The as-is model is asis/ExpansionAsIs.tla. Pinned by
\* tests/expansion.rs `outcomes_agree_with_the_model` (every row with at
\* most one problem, per kind).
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
\* The outcome is the set of problems reported, whether the emitted item
\* still carries helper attributes (`#[data]`, `#[arg]`, ...: rustc then
\* adds "cannot find attribute" errors), and whether the generated
\* `register_*` function / `Registration` / `FromValue` impl is emitted
\* (without it every use of the item is a second, unrelated error).
EXTENDS FiniteSets

Kinds == {"fn", "method", "derive"}

VARIABLES kind, argsSyntax, argsKey, targetErr, needsType, paramErr, schemaErr, sdlErr,
          reported, stripped, implEmitted

inputs == <<kind, argsSyntax, argsKey, targetErr, needsType, paramErr, schemaErr, sdlErr>>
vars == <<inputs, reported, stripped, implEmitted>>

If(c, x) == IF c THEN {x} ELSE {}

\* `function` and, per method, `resolvers`: a target is computed only from
\* arguments that parsed; parameters are always parsed (a fallback site
\* when the target is unknown), which reports their errors and strips
\* their helper attributes; the SDL is checked when target and schema are
\* known.
TargetKnown == ~argsSyntax /\ ~argsKey /\ ~targetErr
FnOutcome ==
    [reported |-> If(argsSyntax \/ argsKey, "args")
                  \cup If(targetErr /\ ~argsSyntax /\ ~argsKey, "target")
                  \cup If(paramErr, "param") \cup If(schemaErr, "schema")
                  \cup If(TargetKnown /\ ~schemaErr /\ sdlErr, "sdl"),
     stripped |-> TRUE, implEmitted |-> TRUE]
MethodOutcome == FnOutcome

\* derives: every problem is reported; without errors the impls, with
\* errors placeholder impls next to them (`fallback`).
DeriveOutcome ==
    LET r == If(argsSyntax \/ argsKey, "args") \cup If(paramErr, "param") \cup If(schemaErr, "schema")
             \cup If(~schemaErr /\ sdlErr, "sdl")
    IN [reported |-> r, stripped |-> TRUE, implEmitted |-> TRUE]

Outcome == CASE kind = "fn" -> FnOutcome [] kind = "method" -> MethodOutcome [] kind = "derive" -> DeriveOutcome

Init ==
    /\ kind \in Kinds
    /\ argsSyntax \in BOOLEAN /\ argsKey \in BOOLEAN /\ targetErr \in BOOLEAN /\ needsType \in BOOLEAN
    /\ paramErr \in BOOLEAN /\ schemaErr \in BOOLEAN /\ sdlErr \in BOOLEAN
    \* a derive has no target; an argument syntax error hides key errors
    /\ kind = "derive" => (~targetErr /\ ~needsType)
    /\ argsSyntax => ~argsKey
    /\ reported = Outcome.reported /\ stripped = Outcome.stripped /\ implEmitted = Outcome.implEmitted

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
Clean == ~argsSyntax /\ ~argsKey /\ ~targetErr /\ ~paramErr /\ ~schemaErr /\ ~sdlErr

\* Every independent problem is reported in the same build.
ArgsReported == (argsSyntax \/ argsKey) => "args" \in reported
ParamErrorsReported == paramErr => "param" \in reported
SchemaErrorsReported == schemaErr => "schema" \in reported
\* Nothing is reported that is not wrong: no follow-on errors of the
\* macro's own (a target error invented from arguments that did not parse).
NoSpuriousTargetError == "target" \in reported => (targetErr /\ ~argsSyntax /\ ~argsKey)
\* The item compiles on its own: rustc adds no errors of its own.
HelpersStripped == stripped
ImplEmitted == implEmitted
\* A clean item reports nothing.
CleanIsSilent == Clean => reported = {}

ProbeClean == ~(Clean /\ kind = "method")
ProbeSdlReported == ~("sdl" \in reported /\ kind = "method")
ProbeDeriveError == ~(kind = "derive" /\ "param" \in reported)
ProbeTargetReported == ~("target" \in reported /\ kind = "fn")
=============================================================================
