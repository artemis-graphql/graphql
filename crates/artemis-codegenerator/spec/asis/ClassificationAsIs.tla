------------------------- MODULE ClassificationAsIs -------------------------
\* Per-field classification in PR #26 (src/plan.rs `is_property`,
\* `plan_methods`, the `properties` loop in `build`, the subscription skips
\* and src/model.rs `fields` for `external`), against what
\* artemis-server's startup verification requires by default
\* (crates/artemis-server/src/builder.rs `check_required`, `is_external`,
\* `ResolverRequirements::default()`).
\*
\* One row per field:
\*   root       the field's parent is no root, or the query / mutation /
\*              subscription root
\*   args       the field declares arguments
\*   ext        the field carries the federation `@external` directive
\*              (under the name the schema gives it)
\*   federated  the schema is a federation subgraph (links the federation
\*              spec or uses `@key` / `@extends`): the same test in the
\*              generator (model.rs `federated`) and the server
\*              (sdl.rs `federation_detected`)
\*   mode       Config::resolve / resolve_async / property for the field
\*              (or `Type.*`), or none
\*   shape      the field's type: T!, T, [T!]!, [T]
\*   cycle      the field's named type is in its parent's strongly
\*              connected component of by-value containment
\* The outcome is what the generator emits for the field and which
\* builder calls the generated registration makes.

Roots == {"none", "query", "mutation", "subscription"}
Modes == {"none", "resolve", "async", "property"}
Shapes == {"T!", "T", "[T!]!", "[T]"}

VARIABLES root, args, ext, federated, mode, shape, cycle,
          configError, role, isAsync, boxed, resolver, defaulted

vars == <<root, args, ext, federated, mode, shape, cycle,
          configError, role, isAsync, boxed, resolver, defaulted>>

IsList(s) == s \in {"[T!]!", "[T]"}

\* model.rs `fields`: `external` is the directive under its local name,
\* whether or not the schema is a federation subgraph.
GenExternal == ext

\* plan.rs `validate_config`: `property` on any root type is an error.
ConfigErr == mode = "property" /\ root # "none"

\* plan.rs: the subscription root is skipped everywhere (no struct, no
\* trait, no registration); `is_property`: roots are methods, then the
\* configured mode, then "no arguments, or @external".
Role ==
    CASE root = "subscription" -> "absent"
      [] root # "none" -> "method"
      [] mode \in {"resolve", "async"} -> "method"
      [] mode = "property" -> "struct"
      [] ~args \/ GenExternal -> "struct"
      [] OTHER -> "method"

Init ==
    /\ root \in Roots /\ args \in BOOLEAN /\ ext \in BOOLEAN /\ federated \in BOOLEAN
    /\ mode \in Modes /\ shape \in Shapes /\ cycle \in BOOLEAN
    /\ configError = ConfigErr
    /\ role = Role
    /\ isAsync = (Role = "method" /\ mode = "async")
    \* find_boxes: a containment edge (a struct field, not a list) inside
    \* a component is boxed
    /\ boxed = (Role = "struct" /\ cycle /\ ~IsList(shape))
    /\ resolver = (Role = "method")
    \* build: `default_resolver` for property fields with arguments that
    \* are not @external
    /\ defaulted = (Role = "struct" /\ args /\ ~GenExternal)

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* artemis-server: `is_external` only in a federated build.
ServerExternal == ext /\ federated
\* `check_required` with the default requirements.
Required == ~ServerExternal /\ (root # "none" \/ args)

\* The generated registration passes the server's startup verification.
RequiredIsRegistered == ~configError => (Required => (resolver \/ defaulted))
\* Every configured mode is honoured (or rejected).
ModeHonoured ==
    ~configError =>
        /\ (mode \in {"resolve", "async"} => role = "method")
        /\ (mode = "property" => role = "struct")
AsyncHonoured == role = "method" => (isAsync <=> mode = "async")
\* One registration per field.
NeverBoth == ~(resolver /\ defaulted)
\* A struct field is read from a parent value; roots have none.
StructHasParent == role = "struct" => root = "none"
\* Generated types have a finite size, and no box is needless.
FiniteSize == (role = "struct" /\ cycle /\ ~IsList(shape)) => boxed
NoNeedlessBox == boxed => (role = "struct" /\ cycle /\ ~IsList(shape))

ProbeMethod == ~(role = "method" /\ root = "none" /\ args)
ProbeAsync == ~(isAsync /\ root = "query")
ProbeDefaulted == ~defaulted
ProbeExternalStruct == ~(role = "struct" /\ ext /\ federated /\ args)
ProbeBoxed == ~boxed
=============================================================================
