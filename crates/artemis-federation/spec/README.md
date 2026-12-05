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
- [`asis/LinkResolutionAsIs.tla`](asis/LinkResolutionAsIs.tla) and
  [`asis/EntitiesAsIs.tla`](asis/EntitiesAsIs.tla) model the code before
  these machines were made explicit, kept as evidence. They report:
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

  All three are reproduced by `tests/implicit_states.rs`.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.11 -continue crates/artemis-federation/spec/LinkResolution.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-federation/spec/Entities.tla \
  | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (all 6 probes in
`LinkResolution.cfg` and all 8 probes in `Entities.cfg` must appear).
Any other name in the list is a bug in the code or in the model; drop the
`grep` to see its shortest counterexample trace. The `asis/` models are
expected to list `NoIgnoredSpecLink` and `LinkNameMatchesNamespace`, and
`ResultTypeMatches`, respectively.

## Rerun when

- `Links::collect`, `classify_application`, `bootstrap_name`, `UrlKind`,
  `split_link_url` or `Link::from_directive` in `src/link.rs` change, or
  `FederationSpec::from_links` / `Linkage` in `src/spec.rs` change, or the
  transform starts using links before checking for diagnostics;
- `EntitiesResolver::resolve`, `route`, `settle`, `BatchEntity::classify`,
  `Slots`, or `JoinAll` in `src/entity.rs` change, a new `SlotEvent` or
  `SlotOutcome` is added, or `_Entity` gains members that are not object
  entities.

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
- The core `ErrorSink` (`artemis-core/src/error.rs`) is not modeled: it has
  one state that accepts writes (shared by reference through
  `ResolveContext<'a>` and guarded by a `Mutex`), and `into_errors(self)`
  consumes it, so the borrow checker rules out a write after the executor
  reads the errors. The executor's own lifecycle is covered by
  `artemis-core/spec`.
