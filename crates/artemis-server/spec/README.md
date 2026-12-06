# Model-checked state machines

TLA+ specifications for the state machines in `artemis-server`.

- [`Build.tla`](Build.tla) models `ServerBuilder::build` (`src/builder.rs`).
  The build's state is one `Stage` (`src/lifecycle.rs`): `Loading`, then
  `Incomplete(federation)` (a source unreadable or with a syntax error, or
  none added; terminal), or `Plain` / `Subgraph` once every source parsed;
  a subgraph goes to `Linked` or `Unlinked` (terminal) through the
  federation transform; `Plain` and `Linked` end `Built` or `Rejected`. It
  only moves through `lifecycle::transition` (`Transition`). Federation is
  decided by `decide_federation(mode, detection)` (`Decide`), where detection
  is `Detected` (a marker in what parsed), `NotDetected` (all parsed, none)
  or `Unknown` (something did not parse and the rest has no marker). Every
  check asks the stage what is known: `federation`, `index_complete`,
  `entities_known`, `builds_schema`, `directives` (`FederationOf`,
  `IndexComplete`, `EntitiesKnown`, `BuildsSchema`, `DirectivesOf`).
  A build is abstracted to two SDL sources (each ok, unreadable or with a
  syntax error), a federation marker in the second (none, `@link`, a renamed
  link spec with `@key` imported under another name, or federation v1
  `@key`), the `FederationMode`, a semantic schema error, a failing
  federation transform, and one registration of each schema-dependent kind:
  a resolver on a type of the second source, an entity resolver (`entity_fn`,
  or `entity_loader_named` whose named loader has the right or other types),
  and a directive wiring (built-in, declared, undeclared). It checks that an
  incomplete SDL only reports schema-independent problems
  (`NoNoiseOnIncompleteSdl`), that `FEDERATION_DISABLED` and
  `UNKNOWN_DIRECTIVE` are only reported when true, that a server that builds
  is a subgraph exactly when its SDL is one (`ServesWhatTheSdlIs`), that an
  entity resolver's named loader is verified with its types
  (`EntityLoaderVerified`), that a complete SDL still gets every check
  (`UndeclaredWiringReported`, `SchemaErrorsReported`, `EntitiesChecked`),
  that no step is an undefined transition, and that the build finishes.
  Pinned by `lifecycle::tests::decide_federation_agrees_with_the_model`
  (9 rows), `lifecycle::tests::transition_agrees_with_the_model_on_every_pair`
  (all 12 × 9 `(Stage, BuildEvent)` pairs) and
  `lifecycle::tests::stage_queries_agree_with_the_model` (12 stages), plus
  `builtin_directives_match_core`.
- [`RequestScope.tla`](RequestScope.tla) models the per-request dataloader
  wiring of `Server::execute` (`src/server.rs`, `RequestScope` in
  `src/context.rs`) composed with `artemis-core`'s `DispatchDriver` and
  `artemis-dataloader`'s abort-on-last-drop: two requests interleaved on one
  task, each with a fresh registry; field and entity loads (enqueued eagerly
  by `LoaderEntity`) in one wave; a nested key enqueued while a wave
  completes; a request future dropped mid-flight; a load on a loader outside
  the request's registry. It checks that waves only run for live requests,
  that a finished request has nothing it awaited unresolved, that every load
  on the request's own registry resolves unless the request is dropped
  (`OwnLoadsResolve`, the property PR #12 established for the dataloader,
  lifted to the server) and that requests finish. It found no bug; the code
  was not changed. Its probe `ProbeForeignLoaderStuck` shows the one way a
  request can wait forever: a resolver awaiting a `DataLoader` that is not in
  the request's registry (injected as app or request data, kept from another
  request, or used by a spawned task after the request ended). That is
  accepted and documented on `Ctx::loader`.
- [`asis/BuildAsIs.tla`](asis/BuildAsIs.tla) models `build` before its state
  was made explicit (`read_errors`, `syntax_ok`, `schema_known`,
  `index.federation_detected`, `federated`, `transform_ok`, `metadata` and
  the `built` option), kept as evidence. It reports:
  - `NoNoiseOnIncompleteSdl` (S-1): a read error did not make the schema
    unknown (`schema_known = syntax_ok && !docs.is_empty()`), so with an
    unreadable `sdl_file` the registrations were checked, and the schema
    built, against the other sources: `UNKNOWN_TYPE` for types in the
    unread file, `INVALID_SCHEMA` for references to them, `UNKNOWN_DIRECTIVE`
    for directives it declares.
  - `FederationDisabledIsTrue` (S-2): in `Auto` mode federation was decided
    from the sources that parsed, so a syntax error in the source that links
    federation turned entity resolvers into `FEDERATION_DISABLED`.
  - `UnknownDirectiveIsTrue` (S-3): built-in directives were only known
    from the built schema, so a wiring for `@deprecated` was reported unknown
    whenever the schema failed to build for another reason.
  - `ServesWhatTheSdlIs` (S-4): detection only recognised a federation link
    applied as `@link`, so a federation v2 subgraph whose link spec is
    renamed (`as: "lk"`, federation linked with `@lk`) built as a plain
    schema without `_service` / `_entities` (or failed with a misleading
    `FEDERATION_DISABLED` when it had entity resolvers).
  - `EntityLoaderVerified` (S-5): `entity_loader_named` was checked by
    loader name only, so a loader registered under that name with other
    types passed startup and every `_entities` call for the type failed
    with "Internal server error".

  All five are reproduced by `tests/implicit_states.rs`.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.11 -continue crates/artemis-server/spec/Build.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-server/spec/RequestScope.tla \
  | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (all 11 probes in
`Build.cfg` and all 6 in `RequestScope.cfg` must appear). Any other name in
the list is a bug in the code or in the model; drop the `grep` to see its
shortest counterexample trace. A temporal violation prints `Temporal property
... was violated`. `asis/BuildAsIs.tla` is expected to list
`NoNoiseOnIncompleteSdl`, `FederationDisabledIsTrue`, `UnknownDirectiveIsTrue`,
`ServesWhatTheSdlIs` and `EntityLoaderVerified`. `Build.tla` and
`asis/BuildAsIs.tla` take about three minutes each (82,944 distinct states:
every combination of inputs times six build steps); `RequestScope.tla` takes
seconds (5,476 distinct states).

## Rerun when

- `Build.tla`: `transition`, `decide_federation` or a `Stage` query in
  `src/lifecycle.rs` changes, or a stage or event is added; `build` gains a
  step, or a check starts or stops depending on the stage; federation
  detection (`SchemaIndex`, `is_federation_link`, `has_key` in `src/sdl.rs`)
  changes; a registration kind gains a schema-dependent check; or
  `artemis-core` declares a new built-in directive (`BUILTIN_DIRECTIVES`,
  pinned by `builtin_directives_match_core`).
- `RequestScope.tla`: `Server::execute`, `Server::subscribe` or
  `EventLoaders` (per-event scopes), `Shared::new_loader_registry`,
  `RequestScope`'s `BatchDispatcher` impl, `LoaderEntity`, or `Ctx::loader`
  change; loaders become creatable during execution; or `artemis-core`'s
  `DispatchDriver` / `artemis-dataloader`'s drop behaviour change (rerun their
  own specs too).

## What they do not cover

- `Build.tla` uses one registration of each schema-dependent kind over two
  sources. Duplicate registrations, the per-kind target checks (unknown
  field, wrong type kind, reserved fields, required resolvers, scalars) and
  diagnostic wording are covered by `tests/verification.rs`; the model
  checks *when* they run. It does not model `@external` under a renamed
  import when the federation transform fails (`Unlinked`): the required-
  resolver check then falls back to the name `external`.
- In a subgraph that did not build (`Unlinked`, `Rejected { federated: true }`)
  wirings are not checked against the schema's directives, since its linked
  directives are unknown: an undeclared wiring is reported once the other
  problems are fixed.
- `RequestScope.tla` abstracts the executor to "a wave starts when the tree
  is pending with keys queued" (`DispatchDriver.tla` checks that driver
  exhaustively) and uses two requests and three keys. It does not model
  resolver or mapper panics (nothing in the stack catches unwinds; a panic
  aborts the request future) or chains of nested waves longer than one.
- Subscriptions (`Server::subscribe`) are not modelled separately: they
  reuse the same scope in two places. The subscription itself gets one
  `RequestScope` exactly as `Server::execute` builds it (and skipped under
  the same condition); it serves loads made by the subscribe resolver and
  lives until the response stream is dropped. Each source event is then
  executed as its own request: `EventLoaders` (`src/subscription.rs`) builds
  a fresh `RequestScope` (new registry from `new_loader_registry`, the
  subscription's extensions) that becomes that event's request data and
  `BatchDispatcher`, and is dropped when the event's response is produced.
  An event's execution is therefore one "request" of this model, and events
  of one subscription run one after another, never interleaved; two
  subscriptions interleave like the model's two requests. A loader kept
  from the subscribe-time scope and awaited in an event is the
  `ProbeForeignLoaderStuck` case. Covered by `tests/subscriptions.rs`
  (`every_event_gets_fresh_dataloaders`,
  `concurrent_subscriptions_do_not_share_loaders_or_data`).
- Not modelled because they hold no state: the error-mapping pipeline
  (`ErrorPolicy::map` is a pure fold over the cause chain: `FieldError` /
  `GraphQLError`, then mappers in registration order, per error from the
  outermost; the hook runs only for unmapped errors; the error's own
  extensions override the mapped ones; covered by `error::tests` and
  `tests/errors.rs`), scalar coercion (`FnScalar` maps errors through the
  same policy), and directive application (a fold: field-level applications
  wrap first, then object-level ones, in document order; covered by
  `tests/scalars_directives.rs`).
