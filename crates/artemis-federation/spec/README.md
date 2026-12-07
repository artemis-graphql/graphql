# Model-checked state machines

TLA+ specifications for the state machines in `artemis-federation`.

- [`LinkResolution.tla`](LinkResolution.tla) models `@link` resolution:
  `Links::collect` in `src/link.rs` and `FederationSpec::from_links` in
  `src/spec.rs`. A schema is abstracted to up to 3 schema-level directive
  applications, each a `(name, url kind, as:)` triple. The bootstrap pass
  names the link directive after the `as:` of the first application that
  links the link spec (default `link`). The collection pass sends every
  application through one table, `link::classify_application` (`Classify`):
  an application named like the link directive is a link; an application of
  the link or federation spec under any other name is an error
  (`INVALID_LINK_DIRECTIVE_USAGE`); anything else is the user's own directive.
  The outcome is a `Linkage` (`V1`, `V2 { version, link }`) or an error.
  It checks that no link-spec or federation application is dropped silently
  (`NoIgnoredSpecLink`), that the link directive's name is the link spec's
  namespace (`LinkNameMatchesNamespace`), and that resolution finishes.
  Pinned by `link::tests::classify_application_agrees_with_the_model` (all
  6 rows) and `link::tests::bootstrap_and_url_kind_agree_with_the_model`
  (the abstraction of a real application to the model's triple).
- [`Entities.tla`](Entities.tla) models one `Query._entities` call
  (`EntitiesResolver::resolve` in `src/entity.rs`) over 3 representations of
  an object entity `A`, an entity interface `I` (implemented by `C`), or a
  representation that fails routing, with hostile entity resolvers: a batch
  may fail, return the wrong number of results, or return per item `null`,
  an error, a non-object, an object without `__typename`, an object of a
  possible type, or an object of another entity type (`X`). Batches complete
  in any order through `JoinAll` (`Polling { slots: [Pending | Ready],
  remaining }`, then `Done`). `Slots`, the only writer of the response list,
  settles each batched slot exactly once through the table
  `entity::settle(EntityKind, SlotEvent) -> SlotOutcome` (`SlotTable`).
  It checks that every slot ends as exactly one of entity / `null` /
  `null` with one error, that an entity always has a possible type of its
  representation's type (`ResultTypeMatches`), that slots settle only after
  every batch is in, that `remaining` counts pending batches, and that the
  call finishes. Pinned by `entity::tests::settle_agrees_with_the_model`
  (all 16 `(EntityKind, SlotEvent)` pairs) and `entity::tests::classify_items`.
- [`TraceLifecycle.tla`](TraceLifecycle.tla) models one request's Apollo
  federated trace (`ftv1`, `src/tracing/mod.rs`) from `on_request_start` to
  `on_request_end` / `on_request_cancelled`, for a query, an incremental
  (`@defer` / `@stream`) request and a subscription, with request errors,
  source errors, cancellation, an instrumentation registered outside ftv1
  that answers `wrap_subscribe` itself (`outer`), and, with `Hostile`, core
  breaking its one-end contract (a second end, a field hook after the end).
  `TraceState` holds one `TracePhase` (`Recording`, `Streaming`,
  `Finished`) and every hook sends a `TraceEvent` through
  `lifecycle::transition` (`Step`). It checks that a trace is emitted at
  most once and only on a single response (`EmitAtMostOnce`,
  `EmitOnlyOnSingleResponses`), that no subscription event and nothing
  after the end is recorded (`NoEventRecording`, `NoRecordingAfterEnd`),
  that a closed request's trace is `Finished` and stays so, and that it is
  always released (`Releases`). 98 distinct states, `MaxEvents = 2`.
  Pinned by `tracing::lifecycle::tests::transition_agrees_with_the_model`
  (all 3 x 7 pairs).
- [`TraceTree.tla`](TraceTree.tla) models the trace tree (`TraceTree`)
  under the field events core delivers for `{ a l { x y } }` over a list of
  two items: siblings and list items start and end in any order, children
  start after their parent field ends, fields under a null are never
  started. It checks that every end lands on its own field's node
  (through the `last_started` hint or `ensure_node`) and never creates a
  node, that no emitted field node lacks an end, that list index nodes carry
  no field data, and that a child's arena index exceeds its parent's (the
  encoder's assumption). 1,843 distinct states. Pinned by
  `tracing::tests::end_field_matches_every_interleaving`, which drives the
  real `TraceTree` through every interleaving of the model's events
  (including partial ones), plus
  `tracing::tests::ensure_node_agrees_with_a_map_in_every_lookup_mode`
  (the child lookup's linear, sequential-index and indexed modes) and
  `tracing::tests::field_cache_collisions_keep_names_and_types_apart` (the
  32-slot direct-mapped metadata cache).
- [`TraceEncoder.tla`](TraceEncoder.tla) models `encode_trace`
  (`src/tracing/proto.rs`) over every tree of 8 arena nodes: pass 1's
  reverse scan of the arena, and pass 2's pre-order emission with its
  pending-sibling stack split into an inline array (64 slots in the code, 1
  in the model) and an overflow `Vec`. It checks that pass 1 never reads a
  child's length before computing it and ends with every length right, that
  pass 2 emits exactly the pre-order, and that the overflow holds entries
  only while the inline array is full. 86,554 distinct states.
  [`TraceEncoderUnordered.cfg`](TraceEncoderUnordered.cfg) drops the
  assumption that a child's index exceeds its parent's and the checker
  shows pass 1 reading stale lengths (`NoStaleRead`, `LengthsRight`): the
  assumption holds because `TraceTree::push_child` only appends, which
  `TraceTree.tla` checks (`ChildAfterParent`); the types do not enforce it.
  `tests/ftv1.rs::traces_deeper_than_the_inline_encoder_stack_round_trip`
  crosses the 64-slot boundary with real traces.
- [`asis/LinkResolutionAsIs.tla`](asis/LinkResolutionAsIs.tla),
  [`asis/EntitiesAsIs.tla`](asis/EntitiesAsIs.tla) and
  [`asis/TraceLifecycleAsIs.tla`](asis/TraceLifecycleAsIs.tla) model the
  code before these machines were made explicit, kept as evidence. They
  report:
  - `NoIgnoredSpecLink` (L-1): an application of the federation spec under a
    name other than the link directive was skipped without a diagnostic, so
    `@lk(url: ".../link/v1.0", as: "lk") @link(url: ".../federation/v2.3", ...)`
    or a lone `@lk(url: ".../federation/v2.3", ...)` built as a federation v1
    subgraph (its imports and renames ignored, so `@primaryKey` keys were not
    keys).
  - `LinkNameMatchesNamespace` (L-2): the link directive took the name of the
    application that linked the link spec, ignoring its `as:`, so
    `@link(url: ".../link/v1.0", as: "lk")` kept `@link` (and then skipped a
    federation link written `@lk`), and `@lk(url: ".../link/v1.0")` produced
    `directive @lk(..., for: link__Purpose)`.
  - `ResultTypeMatches` (E-1): a batch result was slotted back without
    checking its `__typename`, so a representation of `P` could resolve to a
    `U` (or a representation of an entity interface to a non-implementation)
    with no error.

  - `EmitOnlyOnSingleResponses` and `NoEventRecording` (T-1, with
    `Hostile = FALSE`): ftv1 learned that a subscription stream started
    only from its own `wrap_subscribe`. When an instrumentation registered
    before it answered `wrap_subscribe` without calling the inner layers,
    every event's fields were recorded into the request's trace, and a
    source error after the first event was answered with an `ftv1` trace of
    those events.
  - `EmitAtMostOnce` and `NoRecordingAfterEnd` (TL-2, TL-3, latent, only
    with `Hostile = TRUE`): `on_request_end` did not mark the trace done, so
    a second end would record the response errors again and emit a second
    trace, and field hooks after the end still recorded. Core's
    `RequestHooks` / `OwnedRequestHooks` close a request exactly once, so
    this is unreachable today; the types do not rule it out.

  The first three are reproduced by `tests/implicit_states.rs`, T-1 by
  `tests/ftv1.rs::subscription_answered_by_an_outer_instrumentation_gets_no_trace`,
  and TL-2 / TL-3 by `tracing::tests::step_emits_once_and_records_nothing_after_the_end`.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.11 -continue crates/artemis-federation/spec/LinkResolution.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-federation/spec/Entities.tla \
  | grep "is violated" | sort | uniq -c

for m in TraceLifecycle TraceTree TraceEncoder; do
  npx --yes tla@0.0.11 -continue crates/artemis-federation/spec/$m.tla \
    | grep "is violated" | sort | uniq -c
done

# Expected to report NoStaleRead and LengthsRight (see above).
npx --yes tla@0.0.11 -continue \
  -config crates/artemis-federation/spec/TraceEncoderUnordered.cfg \
  crates/artemis-federation/spec/TraceEncoder.tla | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (all 6 probes in
`LinkResolution.cfg`, all 8 in `Entities.cfg`, all 8 in
`TraceLifecycle.cfg`, all 6 in `TraceTree.cfg` and all 4 in
`TraceEncoder.cfg` must appear).
Any other name in the list is a bug in the code or in the model; drop the
`grep` to see its shortest counterexample trace. The `asis/` models are
expected to list `NoIgnoredSpecLink` and `LinkNameMatchesNamespace`, and
`ResultTypeMatches`, respectively; `asis/TraceLifecycleAsIs.tla` lists
`EmitOnlyOnSingleResponses`, `EmitAtMostOnce`, `NoEventRecording` and
`NoRecordingAfterEnd` (set `Hostile = FALSE` in its `.cfg` to see the two
that need no contract breach).

## Rerun when

- `Links::collect`, `classify_application`, `bootstrap_name`, `UrlKind`,
  `split_link_url` or `Link::from_directive` in `src/link.rs` change, or
  `FederationSpec::from_links` / `Linkage` in `src/spec.rs` change, or the
  transform starts using links before checking for diagnostics;
- `EntitiesResolver::resolve`, `route`, `settle`, `BatchEntity::classify`,
  `Slots`, or `JoinAll` in `src/entity.rs` change, a new `SlotEvent` or
  `SlotOutcome` is added, or `_Entity` gains members that are not object
  entities;
- `lifecycle::transition`, `TraceState::step` or any
  `FederatedTracingInstrumentation` hook in `src/tracing/` changes, the
  instrumentation starts using another phase, or core changes when it calls
  `on_request_end` / `on_request_cancelled`, `wrap_subscribe` or the field
  hooks (for example field hooks during subscribe, or `on_field_end` after
  children complete);
- `TraceTree::start_field`, `end_field`, `ensure_child`,
  `ensure_field_child_span`, `push_child`, `node_matches_path` or
  `resolve_field_meta` change;
- `encode_trace`'s passes change, or anything starts creating or reordering
  arena nodes other than `push_child`.

## What they do not cover

- `LinkResolution.tla` checks every sequence of up to 3 applications
  (15,620 distinct states) over two names and two aliases. URL parsing,
  `Link::from_directive` argument errors, import validation and version
  ranges are covered by unit tests, not by the model; the model treats a
  collected link as well-formed.
- `Entities.tla` checks 3 representations and 2 entity types (6,348 distinct
  states, counting every representation mix and resolver answer). It does
  not model the executor's own completion of `_Entity` values (sub-selection
  errors, null bubbling inside an entity), resolver panics, or cancellation
  of the `_entities` future.
- `TraceLifecycle.tla` abstracts field events to "a field hook from the
  operation or from a subscription event"; their order and timing are
  `TraceTree.tla`'s. It takes core's word that field hooks do not run during
  `CreateSourceEventStream` (checked by reading `subscription.rs`, not by a
  model).
- `TraceTree.tla` checks one query shape (5 fields, 2 list items, 2
  levels). Wide parents (16 or more children, where the lookup map is
  built), the string table, and the direct-mapped cache are covered by the
  unit tests named above, not by the model. Times are abstract, so it says
  nothing about timing accuracy (see `docs/known-limitations.md` for a core
  issue that delays `on_field_end`).
- `TraceEncoder.tla` checks trees of 8 nodes with a 1-slot inline stack and
  abstracts encoded lengths to subtree sizes; varint widths and the byte
  layout are covered by the decoder tests in `tests/ftv1.rs`.
- The core `ErrorSink` (`artemis-core/src/error.rs`) is not modeled: it has
  one state that accepts writes (shared by reference through
  `ResolveContext<'a>` and guarded by a `Mutex`), and `into_errors(self)`
  consumes it, so the borrow checker rules out a write after the executor
  reads the errors. The executor's own lifecycle is covered by
  `artemis-core/spec`.
