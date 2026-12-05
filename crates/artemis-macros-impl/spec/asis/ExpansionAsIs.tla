--------------------------- MODULE ExpansionAsIs ---------------------------
\* What one macro invocation reports and emits when something is wrong, as
\* it was before this pass (PR #24), kept as evidence: `function` and
\* `resolvers` (src/item.rs) and the three derives (src/derive.rs).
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

\* `function`: unparsable arguments become `Args::default()`, from which the
\* target is still computed; parameters are always parsed (a fallback site
\* when the target failed); the SDL is checked when target and schema are.
FnTargetFails == IF argsSyntax THEN needsType ELSE argsKey \/ targetErr
FnOutcome ==
    [reported |-> If(argsSyntax \/ argsKey, "args")
                  \cup If(FnTargetFails /\ ~(argsKey /\ ~argsSyntax), "target")
                  \cup If(paramErr, "param") \cup If(schemaErr, "schema")
                  \cup If(~FnTargetFails /\ ~schemaErr /\ sdlErr, "sdl"),
     stripped |-> TRUE, implEmitted |-> TRUE]

\* `resolvers`, per method: an argument or target error `continue`s before
\* `func::parse`, so the parameters are neither checked nor stripped. (The
\* impl-level arguments behave like `function`'s; a method's own are
\* modelled here.)
MethodOutcome ==
    IF argsSyntax \/ argsKey \/ targetErr
    THEN [reported |-> If(argsSyntax \/ argsKey, "args") \cup If(targetErr /\ ~argsSyntax /\ ~argsKey, "target")
                       \cup If(schemaErr, "schema"),
          stripped |-> FALSE, implEmitted |-> TRUE]
    ELSE [reported |-> If(paramErr, "param") \cup If(schemaErr, "schema") \cup If(~schemaErr /\ sdlErr, "sdl"),
          stripped |-> TRUE, implEmitted |-> TRUE]

\* derives: every problem is reported; `finish` emits the impls only
\* without errors.
DeriveOutcome ==
    LET r == If(argsSyntax \/ argsKey, "args") \cup If(paramErr, "param") \cup If(schemaErr, "schema")
             \cup If(~schemaErr /\ sdlErr, "sdl")
    IN [reported |-> r, stripped |-> TRUE, implEmitted |-> r = {}]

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
