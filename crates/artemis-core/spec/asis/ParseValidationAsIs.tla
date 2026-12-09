------------------------ MODULE ParseValidationAsIs ------------------------
\* As-is model of parse-chain validation state (`ParseResult::validated` +
\* `NextParse::validated_by: &Cell<Option<usize>>`, src/instrumentation.rs
\* lines 1102-1201, 2293-2317; and `parse_request` / `prepare_operation_parts`,
\* src/executor.rs lines 2248-2263, 2656-2785).
\*
\* Mirrors the exact guard currently in `NextParse::run` (instrumentation.rs:1192):
\*   if result.validated && self.validated_by.get().is_none() {
\*       self.validated_by.set(Some(idx));
\*   }
\* and `parse_request` (executor.rs:2258-2262), which discards `parsed.validated`
\* and forwards `validated_by` directly to `prepare_operation_parts`.
\*
\* Three parse-hook slots: 0 (outermost), 1 (middle), 2 (innermost), followed
\* by the default parser. Two distinct `Arc<ast::Document>` identities (`docA`,
\* `docB`). Each hook may short-circuit or delegate via `next.run(ctx)` and
\* return pass-through, `ParseResult::parsed(d)`, `ParseResult::validated(d)`,
\* or `Err` (with `validated` either FALSE or TRUE via struct literal).
EXTENDS Integers, FiniteSets

Hooks == 0..2
NoHook == -1
HookOpt == Hooks \cup {NoHook}
Docs == {"docA", "docB"}
DocOpt == Docs \cup {"none"}

VARIABLES
    \* Execution phase of the parse -> prepare pipeline
    pc,               \* "down" | "up" | "prepare" | "done"
    \* Current hook index being entered ("down") or returned from ("up")
    cursor,           \* 0..3 (3 = default parser)
    \* Whether the current `up` frame delegated to `next.run`
    delegated,        \* [Hooks -> BOOLEAN]
    \* Request's `validate: bool` flag
    validateFlag,     \* BOOLEAN
    \* Current ParseResult flowing upward
    resKind,          \* "none" | "Ok" | "Err"
    resDoc,           \* DocOpt
    resValidated,     \* BOOLEAN
    \* AS-IS code state: `Cell<Option<usize>>` in `run_parse_chain`
    validatedBy,      \* HookOpt
    \* Ghost ground truth: which hook actually vouched for the current `resDoc`
    trueValidatedBy,  \* HookOpt
    trueDoc,          \* DocOpt
    \* Effects observed in `prepare_operation_parts`
    builtinRan,       \* BOOLEAN
    cycleGuardRan     \* BOOLEAN

vars == <<pc, cursor, delegated, validateFlag, resKind, resDoc, resValidated,
          validatedBy, trueValidatedBy, trueDoc, builtinRan, cycleGuardRan>>

\* Mirror of `needs_cached_validate(i, ..., vb)` (instrumentation.rs:1305-1326)
\* for a hook `i` with VALIDATE phase and cacheability `isPerReq`.
NeedsCachedValidate(i, vb, isPerReq) ==
    /\ i # vb
    /\ (i < vb \/ isPerReq)

TypeOK ==
    /\ pc \in {"down", "up", "prepare", "done"}
    /\ cursor \in 0..3
    /\ delegated \in [Hooks -> BOOLEAN]
    /\ validateFlag \in BOOLEAN
    /\ resKind \in {"none", "Ok", "Err"}
    /\ resDoc \in DocOpt
    /\ resValidated \in BOOLEAN
    /\ validatedBy \in HookOpt
    /\ trueValidatedBy \in HookOpt
    /\ trueDoc \in DocOpt
    /\ builtinRan \in BOOLEAN
    /\ cycleGuardRan \in BOOLEAN

Init ==
    /\ pc = "down"
    /\ cursor = 0
    /\ delegated = [h \in Hooks |-> FALSE]
    /\ validateFlag \in BOOLEAN
    /\ resKind = "none"
    /\ resDoc = "none"
    /\ resValidated = FALSE
    /\ validatedBy = NoHook
    /\ trueValidatedBy = NoHook
    /\ trueDoc = "none"
    /\ builtinRan = FALSE
    /\ cycleGuardRan = FALSE

\* Helper: apply the AS-IS `NextParse::run` cell update (instrumentation.rs:1192-1194)
\* and update the ghost ground truth for hook `idx` returning `(k, d, v)`.
ReturnFrame(idx, k, d, v) ==
    /\ resKind' = k
    /\ resDoc' = d
    /\ resValidated' = v
    \* AS-IS: `if result.validated && self.validated_by.get().is_none() { self.validated_by.set(Some(idx)); }`
    /\ validatedBy' = IF v /\ validatedBy = NoHook THEN idx ELSE validatedBy
    \* Ground truth:
    \* - Ok(d) with validated=TRUE: preserve inner attribution iff same doc was already validated;
    \*   otherwise attribute to `idx` for `d`.
    \* - Ok(d) with validated=FALSE, or Err: clears attribution.
    /\ IF k = "Ok" /\ v THEN
          IF trueValidatedBy # NoHook /\ trueDoc = d THEN
              /\ trueValidatedBy' = trueValidatedBy
              /\ trueDoc' = d
          ELSE
              /\ trueValidatedBy' = idx
              /\ trueDoc' = d
       ELSE
          /\ trueValidatedBy' = NoHook
          /\ trueDoc' = "none"
    /\ IF idx = 0 THEN
          /\ pc' = "prepare"
          /\ cursor' = 0
       ELSE
          /\ pc' = "up"
          /\ cursor' = idx - 1

\* Hook at `cursor` calls `next.run(ctx)` (instrumentation.rs:1182-1191).
Delegate ==
    /\ pc = "down"
    /\ cursor \in Hooks
    /\ delegated' = [delegated EXCEPT ![cursor] = TRUE]
    /\ cursor' = cursor + 1
    /\ UNCHANGED <<pc, validateFlag, resKind, resDoc, resValidated,
                   validatedBy, trueValidatedBy, trueDoc, builtinRan, cycleGuardRan>>

\* Default parser at `cursor = 3` (instrumentation.rs:1168-1178).
DefaultParseOk(d) ==
    /\ pc = "down"
    /\ cursor = 3
    /\ d \in Docs
    /\ pc' = "up"
    /\ cursor' = 2
    /\ resKind' = "Ok"
    /\ resDoc' = d
    /\ resValidated' = FALSE
    /\ UNCHANGED <<delegated, validateFlag, validatedBy, trueValidatedBy, trueDoc,
                   builtinRan, cycleGuardRan>>

DefaultParseErr ==
    /\ pc = "down"
    /\ cursor = 3
    /\ pc' = "up"
    /\ cursor' = 2
    /\ resKind' = "Err"
    /\ resDoc' = "none"
    /\ resValidated' = FALSE
    /\ UNCHANGED <<delegated, validateFlag, validatedBy, trueValidatedBy, trueDoc,
                   builtinRan, cycleGuardRan>>

\* Hook at `cursor` short-circuits without calling `next.run(ctx)`.
ShortCircuitParsed(d) ==
    /\ pc = "down"
    /\ cursor \in Hooks
    /\ d \in Docs
    /\ ReturnFrame(cursor, "Ok", d, FALSE)
    /\ UNCHANGED <<delegated, validateFlag, builtinRan, cycleGuardRan>>

ShortCircuitValidated(d) ==
    /\ pc = "down"
    /\ cursor \in Hooks
    /\ d \in Docs
    /\ ReturnFrame(cursor, "Ok", d, TRUE)
    /\ UNCHANGED <<delegated, validateFlag, builtinRan, cycleGuardRan>>

ShortCircuitErr(v) ==
    /\ pc = "down"
    /\ cursor \in Hooks
    /\ v \in BOOLEAN
    /\ ReturnFrame(cursor, "Err", "none", v)
    /\ UNCHANGED <<delegated, validateFlag, builtinRan, cycleGuardRan>>

\* Delegating hook at `cursor` returns from `wrap_parse` after `next.run(ctx)` returned.
ReturnPassThrough ==
    /\ pc = "up"
    /\ cursor \in Hooks
    /\ delegated[cursor]
    /\ ReturnFrame(cursor, resKind, resDoc, resValidated)
    /\ UNCHANGED <<delegated, validateFlag, builtinRan, cycleGuardRan>>

ReturnParsed(d) ==
    /\ pc = "up"
    /\ cursor \in Hooks
    /\ delegated[cursor]
    /\ d \in Docs
    /\ ReturnFrame(cursor, "Ok", d, FALSE)
    /\ UNCHANGED <<delegated, validateFlag, builtinRan, cycleGuardRan>>

ReturnValidated(d) ==
    /\ pc = "up"
    /\ cursor \in Hooks
    /\ delegated[cursor]
    /\ d \in Docs
    /\ ReturnFrame(cursor, "Ok", d, TRUE)
    /\ UNCHANGED <<delegated, validateFlag, builtinRan, cycleGuardRan>>

ReturnErr(v) ==
    /\ pc = "up"
    /\ cursor \in Hooks
    /\ delegated[cursor]
    /\ v \in BOOLEAN
    /\ ReturnFrame(cursor, "Err", "none", v)
    /\ UNCHANGED <<delegated, validateFlag, builtinRan, cycleGuardRan>>

\* `parse_request` (executor.rs:2258-2263) + `prepare_operation_parts` (executor.rs:2660-2785).
Prepare ==
    /\ pc = "prepare"
    /\ pc' = "done"
    /\ IF resKind = "Ok" THEN
          /\ builtinRan' = (validateFlag /\ validatedBy = NoHook)
          /\ cycleGuardRan' = (~validateFlag /\ validatedBy = NoHook)
       ELSE
          /\ builtinRan' = FALSE
          /\ cycleGuardRan' = FALSE
    /\ UNCHANGED <<cursor, delegated, validateFlag, resKind, resDoc, resValidated,
                   validatedBy, trueValidatedBy, trueDoc>>

Done ==
    /\ pc = "done"
    /\ UNCHANGED vars

Next ==
    \/ Delegate
    \/ \E d \in Docs : DefaultParseOk(d)
    \/ DefaultParseErr
    \/ \E d \in Docs : ShortCircuitParsed(d)
    \/ \E d \in Docs : ShortCircuitValidated(d)
    \/ \E v \in BOOLEAN : ShortCircuitErr(v)
    \/ ReturnPassThrough
    \/ \E d \in Docs : ReturnParsed(d)
    \/ \E d \in Docs : ReturnValidated(d)
    \/ \E v \in BOOLEAN : ReturnErr(v)
    \/ Prepare
    \/ Done

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Intended safety properties

\* 1. An unvalidated document under `validate: true` MUST run built-in validation.
UnvalidatedRunsBuiltInValidation ==
    (pc = "done" /\ resKind = "Ok" /\ ~resValidated /\ validateFlag) => builtinRan

\* 2. An unvalidated document under `validate: false` MUST run the fragment-cycle guard.
UnvalidatedRunsCycleGuard ==
    (pc = "done" /\ resKind = "Ok" /\ ~resValidated /\ ~validateFlag) => cycleGuardRan

\* 3. Returning `Err` (even with `validated: true`) must never leave `validatedBy` set.
ErrorNeverLatchesValidated ==
    (pc \in {"up", "prepare", "done"} /\ resKind = "Err") => validatedBy = NoHook

\* 4. Attribution matches the exact hook that vouched for the final document.
AttributedValidatorExact ==
    (pc = "done" /\ resKind = "Ok") => (validatedBy = trueValidatedBy)

\* 5. When a hook supplied a validated document, its own `wrap_validate` is skipped
\*    and every other `PerRequest` hook runs its `wrap_validate`.
ValidationHookDispatchExact ==
    (pc = "done" /\ resKind = "Ok" /\ resValidated /\ validateFlag) =>
        /\ validatedBy # NoHook
        /\ ~NeedsCachedValidate(trueValidatedBy, validatedBy, FALSE)
        /\ \A h \in Hooks : h # trueValidatedBy => NeedsCachedValidate(h, validatedBy, TRUE)

\* Reachability probes (each MUST be violated / REACHABLE).
ProbeNormalValidatedHit ==
    ~(pc = "done" /\ resKind = "Ok" /\ resValidated /\ validatedBy = 2 /\ trueValidatedBy = 2)
ProbeNormalUnvalidated ==
    ~(pc = "done" /\ resKind = "Ok" /\ ~resValidated /\ validateFlag /\ builtinRan)
ProbeDowngrade ==
    ~(pc = "done" /\ resKind = "Ok" /\ ~resValidated /\ delegated[0])
ProbeSwapDoc ==
    ~(pc = "done" /\ resKind = "Ok" /\ resValidated /\ delegated[0] /\ trueValidatedBy = 0)
ProbeError ==
    ~(pc = "done" /\ resKind = "Err")
=============================================================================
