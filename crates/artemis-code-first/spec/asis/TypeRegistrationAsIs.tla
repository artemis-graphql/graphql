------------------------- MODULE TypeRegistrationAsIs -------------------------
\* As-is model of per-type registration, augmentation, and finalization in
\* crates/artemis-code-first/src/registry.rs (before making states explicit).
\*
\* Tracks a single GraphQL type name T across all methods that read or write
\* `seen`, `definitions`, `object_indices`, `pending_augmentations`, and
\* `federation_imports`:
\*   - begin_type(T)                 registry.rs:530-532
\*   - register_object(T, meta)      registry.rs:591-625
\*   - augment_object(T, ...)        registry.rs:632-668  (and add_interface_impl :671-679)
\*   - register_non_object(T, ...)   registry.rs:701-789  (input/enum/union/interface/scalar)
\*   - add_definition(Object(T))     registry.rs:793-795
\*   - add_definition(NonObject(T))  registry.rs:793-795
\*   - register_object_extension(T)  registry.rs:683-697
\*   - into_parts(self)              registry.rs:805-881
\*
\* Bounds: MaxSteps limits total mutating calls before Finalize (model-only).
EXTENDS Naturals

CONSTANTS MaxSteps

VARIABLES
    seen,                  \* T \in self.seen (registry.rs:497)
    hasObjectIdx,          \* T \in self.object_indices (registry.rs:501)
    objectDefCount,        \* # of TypeDefinition::Object(T) in self.definitions (:499)
    nonObjectDefCount,     \* # of non-object TypeDefinition(T) in self.definitions (:499)
    extDefCount,           \* # of TypeExtension::Object(T) in self.definitions (:499)
    liveAugCount,          \* # of augmentations currently stored inside definitions[object_indices[T]]
    liveAugHasFed,         \* whether live object definition currently holds an aug federation directive
    pendingAugCount,       \* # of augmentations queued in pending_augmentations[T] (:503)
    pendingAugHasFed,      \* whether pending_augmentations[T] holds a federation directive
    fedImportRecorded,     \* whether a federation directive from an augmentation was recorded (:639-640)
    totalAugSubmitted,     \* model oracle: total non-empty augmentations submitted for T
    emittedAugCount,       \* augmentations actually present in the document returned by into_parts
    emittedFedDirective,   \* whether an augmentation federation directive is present in final document
    sawPending,            \* model-only probe helper: whether pendingAugCount was ever > 0
    finalized,             \* whether into_parts(self) has run
    steps                  \* model-only step counter

vars == <<seen, hasObjectIdx, objectDefCount, nonObjectDefCount, extDefCount,
          liveAugCount, liveAugHasFed, pendingAugCount, pendingAugHasFed,
          fedImportRecorded, totalAugSubmitted, emittedAugCount,
          emittedFedDirective, sawPending, finalized, steps>>

TypeOK ==
    /\ seen \in BOOLEAN
    /\ hasObjectIdx \in BOOLEAN
    /\ objectDefCount \in 0..MaxSteps
    /\ nonObjectDefCount \in 0..MaxSteps
    /\ extDefCount \in 0..MaxSteps
    /\ liveAugCount \in 0..MaxSteps
    /\ liveAugHasFed \in BOOLEAN
    /\ pendingAugCount \in 0..MaxSteps
    /\ pendingAugHasFed \in BOOLEAN
    /\ fedImportRecorded \in BOOLEAN
    /\ totalAugSubmitted \in 0..MaxSteps
    /\ emittedAugCount \in 0..MaxSteps
    /\ emittedFedDirective \in BOOLEAN
    /\ sawPending \in BOOLEAN
    /\ finalized \in BOOLEAN
    /\ steps \in 0..MaxSteps

Init ==
    /\ seen = FALSE
    /\ hasObjectIdx = FALSE
    /\ objectDefCount = 0
    /\ nonObjectDefCount = 0
    /\ extDefCount = 0
    /\ liveAugCount = 0
    /\ liveAugHasFed = FALSE
    /\ pendingAugCount = 0
    /\ pendingAugHasFed = FALSE
    /\ fedImportRecorded = FALSE
    /\ totalAugSubmitted = 0
    /\ emittedAugCount = 0
    /\ emittedFedDirective = FALSE
    /\ sawPending = FALSE
    /\ finalized = FALSE
    /\ steps = 0

CanAct == ~finalized /\ steps < MaxSteps    \* MaxSteps: model-only bound

\* registry.rs:530-532: `begin_type(T)` inserts into `seen`; returns FALSE if already present.
\* A macro-style caller calls `if !reg.begin_type(T) { return; }` before registering.
BeginType ==
    /\ CanAct
    /\ ~seen                                \* idempotent no-op if already seen
    /\ seen' = TRUE
    /\ steps' = steps + 1
    /\ UNCHANGED <<hasObjectIdx, objectDefCount, nonObjectDefCount, extDefCount,
                   liveAugCount, liveAugHasFed, pendingAugCount, pendingAugHasFed,
                   fedImportRecorded, totalAugSubmitted, emittedAugCount,
                   emittedFedDirective, sawPending, finalized>>

\* registry.rs:591-625: `register_object(ObjectMeta::new(T))`
\* Guard in code: NONE. Does NOT read or write `seen`.
\* Removes `pending_augmentations[T]` and merges into the new ObjectTypeDefinition.
\* If `T \in object_indices`: OVERWRITES `definitions[idx] = def` (:618-619),
\* discarding prior live augmentations!
\* Else: appends to `definitions` and inserts into `object_indices` (:621-624).
RegisterObject ==
    /\ CanAct
    /\ liveAugCount' = pendingAugCount
    /\ liveAugHasFed' = pendingAugHasFed
    /\ pendingAugCount' = 0
    /\ pendingAugHasFed' = FALSE
    /\ hasObjectIdx' = TRUE
    /\ objectDefCount' = IF hasObjectIdx THEN objectDefCount ELSE objectDefCount + 1
    /\ steps' = steps + 1
    /\ UNCHANGED <<seen, nonObjectDefCount, extDefCount, fedImportRecorded,
                   totalAugSubmitted, emittedAugCount, emittedFedDirective,
                   sawPending, finalized>>

\* registry.rs:632-668: `augment_object(T, fields, directives, implements)`
\* (also called by `add_interface_impl` at :671-679).
\* Guard in code: NONE.
\* Immediately records federation imports (:639-640).
\* If `T \in object_indices`: mutates `definitions[idx]` in place (:642-655).
\* Else: appends to `pending_augmentations[T]` (:657-667).
AugmentObject(hasFed) ==
    /\ CanAct
    /\ fedImportRecorded' = (fedImportRecorded \/ hasFed)
    /\ totalAugSubmitted' = totalAugSubmitted + 1
    /\ IF hasObjectIdx THEN
           /\ liveAugCount' = liveAugCount + 1
           /\ liveAugHasFed' = (liveAugHasFed \/ hasFed)
           /\ UNCHANGED <<pendingAugCount, pendingAugHasFed, sawPending>>
       ELSE
           /\ pendingAugCount' = pendingAugCount + 1
           /\ pendingAugHasFed' = (pendingAugHasFed \/ hasFed)
           /\ sawPending' = TRUE
           /\ UNCHANGED <<liveAugCount, liveAugHasFed>>
    /\ steps' = steps + 1
    /\ UNCHANGED <<seen, hasObjectIdx, objectDefCount, nonObjectDefCount, extDefCount,
                   emittedAugCount, emittedFedDirective, finalized>>

\* registry.rs:701-789: `register_input_object`, `register_enum`, `register_union`,
\* `register_interface`, `register_scalar`.
\* Guard in code: NONE. Does NOT read or write `seen`, `object_indices`, or
\* `pending_augmentations`. Unconditionally pushes a TypeDefinition to `definitions`.
RegisterNonObject ==
    /\ CanAct
    /\ nonObjectDefCount' = nonObjectDefCount + 1
    /\ steps' = steps + 1
    /\ UNCHANGED <<seen, hasObjectIdx, objectDefCount, extDefCount,
                   liveAugCount, liveAugHasFed, pendingAugCount, pendingAugHasFed,
                   fedImportRecorded, totalAugSubmitted, emittedAugCount,
                   emittedFedDirective, sawPending, finalized>>

\* registry.rs:793-795: `add_definition(ast::Definition::Type(Object(T)))`
\* Guard in code: NONE. Pushes directly to `definitions`; ignores `seen`,
\* `object_indices`, and `pending_augmentations`.
AddObjectDefinition ==
    /\ CanAct
    /\ objectDefCount' = objectDefCount + 1
    /\ steps' = steps + 1
    /\ UNCHANGED <<seen, hasObjectIdx, nonObjectDefCount, extDefCount,
                   liveAugCount, liveAugHasFed, pendingAugCount, pendingAugHasFed,
                   fedImportRecorded, totalAugSubmitted, emittedAugCount,
                   emittedFedDirective, sawPending, finalized>>

\* registry.rs:683-697: `register_object_extension(T)`
\* Guard in code: NONE. Pushes TypeExtension::Object(T) to `definitions`.
RegisterObjectExtension ==
    /\ CanAct
    /\ extDefCount' = extDefCount + 1
    /\ steps' = steps + 1
    /\ UNCHANGED <<seen, hasObjectIdx, objectDefCount, nonObjectDefCount,
                   liveAugCount, liveAugHasFed, pendingAugCount, pendingAugHasFed,
                   fedImportRecorded, totalAugSubmitted, emittedAugCount,
                   emittedFedDirective, sawPending, finalized>>

\* registry.rs:805-881: `into_parts(self)`
\* Emits `self.definitions`; `self.pending_augmentations` is NEVER read or drained!
Finalize ==
    /\ ~finalized
    /\ finalized' = TRUE
    /\ emittedAugCount' = liveAugCount
    /\ emittedFedDirective' = liveAugHasFed
    /\ UNCHANGED <<seen, hasObjectIdx, objectDefCount, nonObjectDefCount, extDefCount,
                   liveAugCount, liveAugHasFed, pendingAugCount, pendingAugHasFed,
                   fedImportRecorded, totalAugSubmitted, sawPending, steps>>

Terminated == finalized /\ UNCHANGED vars

Next ==
    \/ BeginType
    \/ RegisterObject
    \/ \E f \in BOOLEAN : AugmentObject(f)
    \/ RegisterNonObject
    \/ AddObjectDefinition
    \/ RegisterObjectExtension
    \/ Finalize
    \/ Terminated

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Intended rules (properties)

\* Rule R-1: Once any TypeDefinition for T is registered, `has_type(T)` must be
\* TRUE (so a subsequent macro `begin_type(T)` returns FALSE instead of
\* registering T a second time).
HasTypeMatchesDefined == (objectDefCount + nonObjectDefCount > 0) => seen

\* Rule R-2: At most one TypeDefinition named T may exist in `definitions`
\* (GraphQL rejects duplicate type names).
AtMostOneTypeDef == (objectDefCount + nonObjectDefCount) <= 1

\* Rule R-3a: Live + pending augmentations must never shrink (a second
\* `register_object` call must not overwrite and wipe previously applied
\* augmentations in `definitions[idx]`).
AugmentationsNeverOverwritten ==
    (liveAugCount + pendingAugCount) = totalAugSubmitted

\* Rule R-3b: Every augmentation submitted for a non-conflicting type T must be
\* preserved in the finalized document (neither overwritten by re-registration
\* nor silently dropped from `pending_augmentations` at `into_parts()`).
AugmentationsPreserved ==
    (finalized /\ nonObjectDefCount = 0) => (emittedAugCount = totalAugSubmitted)

\* Rule R-4: A federation import recorded from an augmentation must correspond
\* to an augmentation directive actually emitted in the final document.
NoPhantomFederationImport ==
    (finalized /\ fedImportRecorded) => emittedFedDirective

\* Rule R-5: `object_indices` and `pending_augmentations` are never both active
\* for T, and `hasObjectIdx` implies an object definition exists.
ObjectIndexConsistent ==
    /\ hasObjectIdx => objectDefCount >= 1
    /\ ~(hasObjectIdx /\ pendingAugCount > 0)

\* Reachability probes (every probe must be REACHABLE).
ProbeAugThenRegister == ~(finalized /\ hasObjectIdx /\ emittedAugCount > 0 /\ sawPending /\ seen)
ProbeRegisterThenAug == ~(finalized /\ hasObjectIdx /\ emittedAugCount > 0 /\ ~sawPending /\ seen)
ProbeOrphanPending == ~(finalized /\ pendingAugCount > 0 /\ ~hasObjectIdx)
ProbeExtensionOnly == ~(finalized /\ extDefCount > 0 /\ objectDefCount = 0)
ProbeNonObject == ~(finalized /\ nonObjectDefCount = 1 /\ objectDefCount = 0 /\ seen)
ProbeAddRawObject == ~(finalized /\ objectDefCount = 1 /\ ~hasObjectIdx /\ seen)
=============================================================================
