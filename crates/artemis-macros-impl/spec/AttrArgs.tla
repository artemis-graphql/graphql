------------------------------ MODULE AttrArgs ------------------------------
\* Attribute-argument parsing (src/forms.rs, src/args.rs, src/derive.rs):
\* three decision tables over every argument list of a bounded alphabet,
\* one row per initial state. The as-is tables are asis/AttrArgsAsIs.tla.
\*
\* (1) #[entity(...)]: `decide_entity` over the positional list `pos`
\*     (sequences over Sym of length 0..3), the number of `loader = L` and
\*     `loader_name = "..."` arguments (0..2 each; `Args::check` rejects a
\*     key given twice) and whether #[resolvers(D)] names a default type.
\*     Pinned by forms::tests::entity_agrees_with_the_model.
\* (2) Naming forms: `decide_stream` and `decide_naming` for
\*     #[query]/#[mutation], #[subscription], #[resolver] and the helpers
\*     #[arg]/#[key]/#[loader]/#[parent]: the positional list (sequences of
\*     length 0..2 over a string, a type `T`, a dotted `T.f` and the
\*     `stream` keyword) and 0..2 `name = "..."`. #[query], #[mutation] and
\*     #[resolver] take a trailing `stream` (an async-list resolver), split
\*     off first (`decide_stream`); the others take one positional, where
\*     `stream` is just an identifier. Pinned by
\*     forms::tests::naming_agrees_with_the_model, stream_agrees_with_the_model
\*     and, through the real `target`, item::tests::naming_rows_agree_with_the_model.
\* (3) Derive options: an input field's `#[graphql(..)]` (`default` flags
\*     0..2, `default = e` 0..1, `skip`, `name` 0..2; several `#[graphql]`
\*     attributes merge) and two enum variants with one GraphQL name.
\*     Pinned by the derive tests in tests/expansion.rs.
EXTENDS Integers, Sequences, FiniteSets

\* "T", "U": type names; "batch": the keyword; "dot": `T.f`; "str": "x".
Sym == {"T", "U", "batch", "dot", "str"}
Idents == {"T", "U", "batch"}

Seqs == {<<>>} \cup {<<a>> : a \in Sym} \cup {<<a, b>> : a, b \in Sym}
        \cup {<<a, b, c>> : a, b, c \in Sym}

\* "query" stands for #[query] and #[mutation].
Markers == {"query", "subscription", "resolver", "helper"}
NSym == {"str", "T", "dot", "stream"}
NSeqs == {<<>>} \cup {<<a>> : a \in NSym} \cup {<<a, b>> : a, b \in NSym}

VARIABLES table, pos, loaderN, loaderNameN, dflt, marker, npos, nameN, entity, naming,
          defFlag, defExpr, skip, fieldNameN, collide, field

vars == <<table, pos, loaderN, loaderNameN, dflt, marker, npos, nameN, entity, naming,
          defFlag, defExpr, skip, fieldNameN, collide, field>>

Err == [err |-> TRUE, ty |-> "none", mode |-> "none", nameUsed |-> FALSE]

\* `decide_entity`: the positional forms are `T`, `T, batch` and, with a
\* default type, nothing or `batch`.
Form ==
    IF pos = <<>> THEN [ok |-> TRUE, ty |-> "none", batch |-> FALSE]
    ELSE IF pos = <<"batch">> THEN [ok |-> TRUE, ty |-> "none", batch |-> TRUE]
    ELSE IF Len(pos) = 1 /\ pos[1] \in {"T", "U"} THEN [ok |-> TRUE, ty |-> pos[1], batch |-> FALSE]
    ELSE IF Len(pos) = 2 /\ pos[1] \in {"T", "U"} /\ pos[2] = "batch"
         THEN [ok |-> TRUE, ty |-> pos[1], batch |-> TRUE]
    ELSE [ok |-> FALSE, ty |-> "none", batch |-> FALSE]

EntityOutcome ==
    IF Len(pos) > 2 \/ loaderN > 1 \/ loaderNameN > 1 THEN Err   \* Args::check
    ELSE IF ~Form.ok THEN Err
    ELSE LET ty == IF Form.ty /= "none" THEN Form.ty ELSE IF dflt THEN "D" ELSE "none" IN
    IF ty = "none" THEN Err
    ELSE IF Form.batch /\ loaderN > 0 THEN Err
    ELSE IF loaderNameN > 0 /\ loaderN = 0 THEN Err
    ELSE IF Form.batch THEN [err |-> FALSE, ty |-> ty, mode |-> "batch", nameUsed |-> FALSE]
    ELSE IF loaderN > 0
         THEN [err |-> FALSE, ty |-> ty, mode |-> "loader", nameUsed |-> loaderNameN > 0]
    ELSE [err |-> FALSE, ty |-> ty, mode |-> "single", nameUsed |-> FALSE]

\* src: where the (field) name comes from: "pos", "name" or "default";
\* stream: an async-list resolver; ty (#[resolver]): where the type comes
\* from, "pos" (the first positional argument) or "default".
NErr == [err |-> TRUE, src |-> "none", stream |-> FALSE, ty |-> "none"]
NOk(s, st, t) == [err |-> FALSE, src |-> s, stream |-> st, ty |-> t]

Streams(m) == m \in {"query", "resolver"}
\* Args::check: positional arguments beyond the marker's maximum.
MaxPos(m) == IF Streams(m) THEN 2 ELSE 1

\* `decide_stream`: a trailing `stream` is split off; what is left names
\* the field. ok = FALSE: `stream` twice, or a second argument that is not
\* `stream`.
Split ==
    IF npos = <<>> THEN [ok |-> TRUE, p1 |-> "none", stream |-> FALSE]
    ELSE IF npos = <<"stream">> THEN [ok |-> TRUE, p1 |-> "none", stream |-> TRUE]
    ELSE IF Len(npos) = 1 THEN [ok |-> TRUE, p1 |-> npos[1], stream |-> FALSE]
    ELSE IF npos[2] = "stream" /\ npos[1] # "stream"
         THEN [ok |-> TRUE, p1 |-> npos[1], stream |-> TRUE]
    ELSE [ok |-> FALSE, p1 |-> "none", stream |-> FALSE]

\* The first positional argument as `decide_naming` sees it: after the
\* split, or (a marker that does not stream) as given, `stream` being an
\* identifier like any type name.
P1 == IF Streams(marker) THEN Split.p1
      ELSE IF npos = <<>> THEN "none"
      ELSE IF npos[1] = "stream" THEN "T" ELSE npos[1]

\* `decide_naming` (after Args::check rejected a key given twice).
NamingOutcome ==
    IF nameN > 1 \/ Len(npos) > MaxPos(marker) THEN NErr
    ELSE IF Streams(marker) /\ ~Split.ok THEN NErr
    ELSE LET p1 == P1
             st == Streams(marker) /\ Split.stream IN
    CASE marker \in {"query", "subscription", "helper"} ->
            IF p1 = "str" THEN (IF nameN > 0 THEN NErr ELSE NOk("pos", st, "none"))
            ELSE IF p1 \in {"T", "dot"} THEN NErr
            ELSE IF nameN > 0 THEN NOk("name", st, "none") ELSE NOk("default", st, "none")
      [] marker = "resolver" ->
            LET t == IF p1 \in {"T", "dot"} THEN "pos" ELSE "default" IN
            IF p1 = "dot" THEN (IF nameN > 0 THEN NErr ELSE NOk("pos", st, t))
            ELSE IF p1 = "str" THEN NErr
            ELSE IF p1 = "none" /\ ~dflt THEN NErr
            ELSE IF nameN > 0 THEN NOk("name", st, t) ELSE NOk("default", st, t)

\* `input_object`, per field, and `enumeration`'s variants: the outcome
\* records which default is used and whether `name` is read.
FieldOutcome ==
    IF collide THEN [err |-> TRUE, def |-> "none", nameUsed |-> FALSE]
    ELSE IF fieldNameN > 1 \/ defFlag > 1 \/ (defFlag > 0 /\ defExpr > 0)
         THEN [err |-> TRUE, def |-> "none", nameUsed |-> FALSE]
    ELSE IF skip /\ (defFlag > 0 \/ defExpr > 0 \/ fieldNameN > 0)
         THEN [err |-> TRUE, def |-> "none", nameUsed |-> FALSE]
    ELSE [err |-> FALSE,
          def |-> IF defExpr > 0 THEN "expr" ELSE IF defFlag > 0 THEN "flag" ELSE "none",
          nameUsed |-> ~skip /\ fieldNameN > 0]

\* Each row belongs to one table; the other tables' inputs stay at their
\* defaults (so the tables do not multiply).
Init ==
    /\ table \in {"entity", "naming", "field"}
    /\ dflt \in BOOLEAN
    /\ IF table = "entity" THEN pos \in Seqs /\ loaderN \in 0..2 /\ loaderNameN \in 0..2
       ELSE pos = <<>> /\ loaderN = 0 /\ loaderNameN = 0
    /\ IF table = "naming" THEN marker \in Markers /\ npos \in NSeqs /\ nameN \in 0..2
       ELSE marker = "query" /\ npos = <<>> /\ nameN = 0
    /\ IF table = "field"
       THEN /\ defFlag \in 0..2 /\ defExpr \in 0..1 /\ skip \in BOOLEAN /\ fieldNameN \in 0..2
            /\ collide \in BOOLEAN
            /\ collide => (defFlag = 0 /\ defExpr = 0 /\ ~skip /\ fieldNameN = 0)
       ELSE defFlag = 0 /\ defExpr = 0 /\ skip = FALSE /\ fieldNameN = 0 /\ collide = FALSE
    /\ entity = EntityOutcome
    /\ naming = NamingOutcome
    /\ field = FieldOutcome

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* The rules (the same in asis/AttrArgsAsIs.tla).
InPos(x) == \E i \in 1..Len(pos) : pos[i] = x

\* `batch` is a keyword: it never becomes an entity type name.
BatchIsNeverAType == ~entity.err => entity.ty /= "batch"
\* Every option given is honoured, or the attribute is rejected.
BatchHonoured == (~entity.err /\ InPos("batch")) => entity.mode = "batch"
LoaderNameHonoured == (~entity.err /\ loaderNameN > 0) => entity.nameUsed
\* A key given twice is an error, not "the last one wins".
NoDuplicateEntityKey == (loaderN > 1 \/ loaderNameN > 1) => entity.err
NoDuplicateName == nameN > 1 => naming.err
\* A name given both positionally and with `name =` is an error, not a
\* silent choice of one of them.
NameNotDropped == (~naming.err /\ nameN > 0) => naming.src = "name"
\* `stream` is a keyword: it never becomes the type of a #[resolver]
\* (`#[resolver(stream)]` in `#[resolvers(Product)]` streams a field of
\* `Product`, it does not resolve a type named `stream`).
InNPos(x) == \E i \in 1..Len(npos) : npos[i] = x
StreamIsNeverAType == (~naming.err /\ marker = "resolver" /\ naming.ty = "pos") => npos[1] # "stream"
\* `stream` on a marker that streams is honoured, or the attribute
\* rejected; nothing else streams.
StreamHonoured == (~naming.err /\ Streams(marker) /\ InNPos("stream")) => naming.stream
StreamOnlyWhereItStreams == naming.stream => Streams(marker)

\* Derive options: each given once, none silently ignored.
NoDuplicateFieldOption == (defFlag > 1 \/ fieldNameN > 1 \/ (defFlag > 0 /\ defExpr > 0)) => field.err
FieldNameHonoured == (~field.err /\ fieldNameN > 0) => field.nameUsed
\* Two variants with one GraphQL name: the second could never be parsed.
NoCollidingVariants == collide => field.err

ProbeEntitySingle == ~(~entity.err /\ entity.mode = "single")
ProbeEntityBatch == ~(~entity.err /\ entity.mode = "batch")
ProbeEntityLoader == ~(~entity.err /\ entity.mode = "loader" /\ entity.nameUsed)
ProbeEntityDefaultType == ~(~entity.err /\ entity.ty = "D")
ProbeEntityError == ~entity.err
ProbeNamePos == ~(~naming.err /\ naming.src = "pos")
ProbeNameKey == ~(~naming.err /\ naming.src = "name")
ProbeNameDefault == ~(~naming.err /\ naming.src = "default")
ProbeNameError == ~naming.err
ProbeStreamRoot == ~(~naming.err /\ naming.stream /\ marker = "query" /\ naming.src = "pos")
ProbeStreamDefaultType == ~(~naming.err /\ naming.stream /\ marker = "resolver" /\ naming.ty = "default")
ProbeStreamDotted == ~(~naming.err /\ naming.stream /\ marker = "resolver" /\ naming.src = "pos")
ProbeSubscriptionStreamRejected == ~(marker = "subscription" /\ npos = <<"stream">> /\ naming.err)
ProbeFieldDefaultExpr == ~(~field.err /\ field.def = "expr")
ProbeFieldNamed == ~(~field.err /\ field.nameUsed)
ProbeFieldError == ~field.err
=============================================================================
