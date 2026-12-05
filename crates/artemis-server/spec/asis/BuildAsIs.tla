------------------------------ MODULE BuildAsIs ------------------------------
\* As-is model of ServerBuilder::build (src/builder.rs) before the schema
\* knowledge was made explicit; the fixed model is ../Build.tla.
\*
\* The state lived in four locals of `build` and one field of the index:
\*   diags (seeded with read_errors)   builder.rs:769   read errors only
\*                                                       suppress NoSchema
\*   syntax_ok, schema_known            builder.rs:779-802 schema_known =
\*                                       syntax_ok && !docs.is_empty(): a read
\*                                       error leaves it true
\*   index.federation_detected          sdl.rs:146-160   a schema-level
\*                                       directive *named* `link` with a
\*                                       federation url, or `@key`/`@extends`
\*   federated                          builder.rs:805-809 computed even when
\*                                       the index is partial
\*   transform_ok, metadata             builder.rs:810-821
\*   built: Option<(Schema, ..)>        builder.rs:1013   schema_known &&
\*                                       transform_ok gates the build
\*   known_directives                   builder.rs:1063-1071 index definitions
\*                                       plus, only if built, the schema's
\*
\* A build is abstracted to two SDL sources and one registration of each
\* kind that depends on the schema:
\*   s1  `type Query { book: Book }` (+ an optional semantic error)
\*   s2  `type Book { title: String }`, the federation marker on it, and
\*       `directive @upper on FIELD_DEFINITION`
\* each loaded "ok", "unreadable" (sdl_file read error) or "broken" (syntax
\* error). The marker is "none", "link" (@link of the federation spec, @key),
\* "renamedLink" (the link spec renamed with as: "lk", the federation link
\* written @lk, @key imported as @primaryKey) or "key" (federation v1 @key).
\* Registrations: a resolver on Book.title, an entity resolver for Book
\* (entity_fn, entity_loader_named whose named loader has the right types, or
\* one whose named loader has other types), and a directive wiring for a
\* built-in (@deprecated), the declared @upper, or an undeclared directive.
EXTENDS Naturals, FiniteSets

Loads == {"ok", "unreadable", "broken"}
Markers == {"none", "link", "renamedLink", "key"}
Modes == {"Auto", "Enabled", "Disabled"}
Entities == {"none", "fn", "namedOk", "namedWrongType"}
Wirings == {"none", "builtin", "declared", "undeclared"}
Codes == {"SdlRead", "SdlSyntax", "Federation", "UnknownType",
          "FederationDisabled", "MissingLoader", "NotAnEntityType",
          "MissingEntityResolver", "InvalidSchema", "UnknownDirective"}

VARIABLES s1, s2, marker, mode, invalid, transformFails, bookResolver,
          entity, wiring,
          phase, diags, known, federated, metadata, built

inputs == <<s1, s2, marker, mode, invalid, transformFails, bookResolver, entity, wiring>>
vars == <<inputs, phase, diags, known, federated, metadata, built>>

TypeOK ==
    /\ s1 \in Loads /\ s2 \in Loads /\ marker \in Markers /\ mode \in Modes
    /\ invalid \in BOOLEAN /\ transformFails \in BOOLEAN /\ bookResolver \in BOOLEAN
    /\ entity \in Entities /\ wiring \in Wirings
    /\ phase \in {"load", "decide", "verify", "build", "wire", "done"}
    /\ diags \subseteq Codes
    /\ known \in BOOLEAN /\ federated \in BOOLEAN /\ metadata \in BOOLEAN
    /\ built \in BOOLEAN

\* What the SDL really is, read from every source (the ground truth the
\* properties compare against).
AllParsed == s1 = "ok" /\ s2 = "ok"
TrulyFederated == mode = "Enabled" \/ (mode = "Auto" /\ marker /= "none")
BookIsEntity == marker /= "none"

Init ==
    /\ s1 \in Loads /\ s2 \in Loads /\ marker \in Markers /\ mode \in Modes
    /\ invalid \in BOOLEAN /\ transformFails \in BOOLEAN /\ bookResolver \in BOOLEAN
    /\ entity \in Entities /\ wiring \in Wirings
    /\ phase = "load" /\ diags = {}
    /\ known = FALSE /\ federated = FALSE /\ metadata = FALSE /\ built = FALSE

\* builder.rs:769-802: read errors (collected by sdl_file) and syntax errors.
\* schema_known = syntax_ok && !docs.is_empty(), so an unreadable source
\* leaves the schema "known".
Load ==
    /\ phase = "load"
    /\ diags' = (IF s1 = "unreadable" \/ s2 = "unreadable" THEN {"SdlRead"} ELSE {})
                \cup (IF s1 = "broken" \/ s2 = "broken" THEN {"SdlSyntax"} ELSE {})
    /\ known' = (s1 /= "broken" /\ s2 /= "broken" /\ (s1 = "ok" \/ s2 = "ok"))
    /\ phase' = "decide"
    /\ UNCHANGED <<inputs, federated, metadata, built>>

\* sdl.rs:146-160 + builder.rs:805-821: detection only sees parsed sources
\* and only a directive named `link`; the transform runs on known schemas.
Detected == s2 = "ok" /\ marker \in {"link", "key"}
Decide ==
    /\ phase = "decide"
    /\ federated' = (mode = "Enabled" \/ (mode = "Auto" /\ Detected))
    /\ metadata' = (federated' /\ known /\ ~transformFails)
    /\ diags' = diags \cup (IF federated' /\ known /\ transformFails THEN {"Federation"} ELSE {})
    /\ phase' = "verify"
    /\ UNCHANGED <<inputs, known, built>>

\* builder.rs:829-966. Book.title is checked against the index when known;
\* entity registrations without federation fail whatever the schema is;
\* the named loader is checked by name only (LoaderKey::Named).
Verify ==
    /\ phase = "verify"
    /\ LET unknownBook == known /\ bookResolver /\ s2 /= "ok"
           fedOff == ~federated /\ entity /= "none"
           notEntity == federated /\ metadata /\ entity /= "none" /\ ~BookIsEntity
           missingEntity == federated /\ metadata /\ entity = "none" /\ BookIsEntity
       IN diags' = diags
            \cup (IF unknownBook THEN {"UnknownType"} ELSE {})
            \cup (IF fedOff THEN {"FederationDisabled"} ELSE {})
            \cup (IF notEntity THEN {"NotAnEntityType"} ELSE {})
            \cup (IF missingEntity THEN {"MissingEntityResolver"} ELSE {})
    /\ phase' = "build"
    /\ UNCHANGED <<inputs, known, federated, metadata, built>>

\* builder.rs:1013-1058: built when known and the transform did not fail.
\* Without s2 the schema references the unknown type Book.
SchemaInvalid == invalid \/ s2 /= "ok"
Build ==
    /\ phase = "build"
    /\ LET attempt == known /\ (~federated \/ metadata)
       IN /\ built' = (attempt /\ ~SchemaInvalid)
          /\ diags' = diags \cup (IF attempt /\ SchemaInvalid THEN {"InvalidSchema"} ELSE {})
    /\ phase' = "wire"
    /\ UNCHANGED <<inputs, known, federated, metadata>>

\* builder.rs:1061-1090: a wiring is unknown when the schema is known and the
\* name is neither declared in the index nor (only if built) in the schema.
Wire ==
    /\ phase = "wire"
    /\ LET declared == (wiring = "declared" /\ s2 = "ok")
                       \/ (wiring = "builtin" /\ built)
       IN diags' = diags \cup (IF known /\ wiring /= "none" /\ ~declared
                                 THEN {"UnknownDirective"} ELSE {})
    /\ phase' = "done"
    /\ UNCHANGED <<inputs, known, federated, metadata, built>>

Done == phase = "done"
Ok == Done /\ diags = {}
Terminated == Done /\ UNCHANGED vars

Next == Load \/ Decide \/ Verify \/ Build \/ Wire \/ Terminated

Spec == Init /\ [][Next]_vars /\ WF_vars(Load \/ Decide \/ Verify \/ Build \/ Wire)

-----------------------------------------------------------------------------
\* Diagnostics that do not depend on what the schema contains.
SchemaIndependent ==
    {"SdlRead", "SdlSyntax", "MissingLoader"}
    \cup (IF mode = "Disabled" THEN {"FederationDisabled"} ELSE {})

\* With a source unread or unparsed, only schema-independent problems are
\* reported (the rest would be checked against a partial schema).
NoNoiseOnIncompleteSdl == (Done /\ ~AllParsed) => diags \subseteq SchemaIndependent
\* FederationDisabled is only reported when the SDL really is not a subgraph.
FederationDisabledIsTrue == "FederationDisabled" \in diags => ~TrulyFederated
\* UnknownDirective is only reported for a directive the schema lacks.
UnknownDirectiveIsTrue == "UnknownDirective" \in diags => wiring = "undeclared"
\* A server that builds serves what its SDL is: a subgraph iff it is one.
ServesWhatTheSdlIs == Ok => (federated <=> TrulyFederated)
\* An entity resolver's dataloader is verified at startup (types included).
EntityLoaderVerified == Ok => entity /= "namedWrongType"
\* Nothing builds without a schema.
OkMeansBuilt == Ok => built
\* A complete SDL still gets every check (fixes must not over-suppress).
UndeclaredWiringReported ==
    (Done /\ AllParsed /\ wiring = "undeclared") => "UnknownDirective" \in diags
SchemaErrorsReported ==
    (Done /\ AllParsed /\ invalid /\ ~(federated /\ transformFails)) => "InvalidSchema" \in diags

Finishes == <>Done

ProbeBuiltSubgraph == ~(Ok /\ federated)
ProbeBuiltPlain == ~(Ok /\ ~federated)
ProbeTransformFailed == ~(Done /\ "Federation" \in diags)
ProbeEntityChecked == ~(Done /\ "NotAnEntityType" \in diags)
ProbeMissingEntity == ~(Done /\ "MissingEntityResolver" \in diags)
ProbeForcedOffWithEntities == ~(Done /\ mode = "Disabled" /\ "FederationDisabled" \in diags)
ProbeIncomplete == ~(Done /\ ~AllParsed)
=============================================================================
