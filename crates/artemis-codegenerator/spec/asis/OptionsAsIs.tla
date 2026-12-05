---------------------------- MODULE OptionsAsIs ----------------------------
\* What PR #26 does with each `Config` option, per kind of type it names
\* (src/plan.rs `validate_config`, `build`, `name_types`; src/config.rs).
\* Field modes (`resolve`, `resolve_async`, `property`) per field are the
\* Classification model; here `resolve` stands for "an option on a field
\* of this type".
\*
\* One row per option and target:
\*   missing     a name the schema does not have
\*   builtin     a built-in scalar (`Int`)
\*   scalar      a custom scalar (mapped with Config::scalar)
\*   enum, input, interface, union, object
\*   mapped      an object type mapped with Config::map_type
\*   rootBare    the query root, all of whose fields are methods (it has
\*               no struct)
\*   rootStruct  the query root with an extra field (it has a struct)
\*   subscription  the subscription root
\* and, for `extra_field`, whether the same (type, key) is given twice.
\* The outcome: "error" (reported), "effect" (the output changes as the
\* option says), "ignored" (accepted, output unchanged) or "both" (the
\* option given twice is emitted twice).

Options == {"scalar", "map_type", "rename_type", "resolve", "extra_field", "type_attribute"}
Targets == {"missing", "builtin", "scalar", "enum", "input", "interface", "union",
            "object", "mapped", "rootBare", "rootStruct", "subscription"}
Objects == {"object", "mapped", "rootBare", "rootStruct", "subscription"}

VARIABLES option, target, twice, outcome
vars == <<option, target, twice, outcome>>

Outcome ==
    CASE target = "missing" /\ option # "type_attribute" -> "error"
      \* `scalar`: only scalars; `map_type`: never scalars
      [] option = "scalar" -> IF target \in {"builtin", "scalar"} THEN "effect" ELSE "error"
      [] option = "map_type" ->
            CASE target \in {"builtin", "scalar"} -> "error"
              \* build: the subscription root is skipped before the mapping
              [] target = "subscription" -> "ignored"
              [] OTHER -> "effect"
      [] option = "rename_type" ->
            CASE target = "builtin" -> "error"
              [] target = "subscription" -> "ignored"
              [] OTHER -> "effect"
      [] option = "resolve" ->
            CASE target \notin Objects -> "error"
              [] target = "subscription" -> "ignored"
              [] OTHER -> "effect"
      [] option = "extra_field" ->
            CASE target \notin Objects -> "error"
              [] target = "mapped" -> "error"
              [] target = "subscription" -> "ignored"
              \* config.rs: a Vec; both are emitted (`k`, `k_2`)
              [] twice -> "both"
              [] OTHER -> "effect"
      \* `type_attribute` is not validated: it is applied where an item
      \* with attributes is emitted, and dropped everywhere else
      [] option = "type_attribute" ->
            IF target \in {"enum", "input", "interface", "union", "object", "rootStruct"}
            THEN "effect" ELSE "ignored"

Init ==
    /\ option \in Options /\ target \in Targets /\ twice \in BOOLEAN
    /\ twice => option = "extra_field"
    /\ outcome = Outcome

Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Every option is applied or reported: none is accepted and dropped.
NoOptionIgnored == outcome # "ignored"
\* A setting given twice: the later replaces the earlier, as for every
\* other option (config.rs `later_settings_replace_earlier_ones`).
LaterReplacesEarlier == outcome # "both"

ProbeError == outcome # "error"
ProbeEffect == ~(outcome = "effect" /\ option = "type_attribute")
ProbeSubscription == ~(outcome = "effect" /\ target = "subscription")
=============================================================================
