# Model-checked state machines

TLA+ specifications for the decisions and lifecycles of
`artemis-codegenerator`. A code generator is mostly a pure transformation
(SDL in, Rust out); what is modelled here is where it keeps state or makes
a decision that another component must agree with: which fields need
resolvers (the server checks the same thing at startup), how type names are
chosen when renames and generated names collide, what each configuration
option does to each kind of type, and how the output file is replaced while
other builds read it.

- [`ModelBuild.tla`](ModelBuild.tla): `Model::build` federation detection and
  root-operation resolution (`src/model.rs`: `FederationMode`, `RootState`,
  `RootEvent`, `detect_federation`, `Model::build`). Upfront federation
  detection classifies every document into `Plain`, `V1` (`@key` / `@extends`),
  or `V2` (`@link`) before any type is merged; root resolution is a 3-state
  machine (`Implicit`, `Explicit`, `Resolved`) where `schema { ... }` enters
  `Explicit`, `extend schema { op: T }` records bindings without leaving
  `Implicit`, and `Finish` fills only unbound `None` slots when `Implicit`;
  `Model::roots` is the single source of truth for root operations. Rules:
  federation built-in types (`_Any`, `_Service`, ...) are never added in a
  federated subgraph regardless of definition order
  (`FederationTypesAlwaysSkipped`), `extend schema { mutation: ... }` never
  drops implicit `Query` (`ImplicitQueryPreserved`) nor is overwritten by
  default `type Mutation` (`SchemaExtensionRootPreserved`), explicit `schema`
  ignores default names (`ExplicitSchemaIgnoresDefaults`), a shared root type
  is recognized for both operations (`SharedRootRecognizedForBothOps`),
  `_service` is stripped from `Query` (`ServiceFieldStripped`), and `@external`
  is never true outside federation (`ExternalOnlyInFederation`). Pinned by
  `model::tests::root_state_transitions_agree_with_the_model`,
  `model::tests::model_build_agrees_with_the_model_across_all_orders`, and
  `tests/implicit_states.rs`.
- [`Classification.tla`](Classification.tla): per field, what the
  generator emits and which builder call the generated registration makes,
  against what `artemis-server`'s startup verification requires with the
  default `ResolverRequirements` (`check_required`, `is_external`). One row
  per field: its parent (no root, the query, mutation or subscription
  root), arguments, the `@external` directive, whether the schema is a
  federation subgraph, the configured mode (`resolver`, `resolver_async`,
  `property`, `list_stream`, `list_stream_async` or none), the type's shape (`T!`, `T`, `[T!]!`, `[T]`) and
  whether it closes a by-value cycle. Rules: the registration satisfies
  every requirement (`RequiredIsRegistered`), every configured mode is
  honoured or rejected, async exactly when configured, a list-stream option
  is honoured exactly on a list field outside the subscription root and
  rejected elsewhere (`StreamAccepted`, `StreamOnlyConfigured`), one registration
  per field, struct fields only below a parent, and a field is boxed
  exactly when it closes a by-value cycle. Pinned by
  `classify::tests::classification_agrees_with_the_model` (the decision,
  `src/classify.rs`) and `tests/requirements.rs` (all 768 rows generated,
  their registrations made on a real `ServerBuilder`, which must build;
  method or struct field, sync or async, stream or value, and return type
  checked per row; a list stream registers `list_stream` / `list_stream_async`,
  and a rejected one is a single diagnostic located in the SDL).
  A subscription field's optional per-event step
  (`Config::subscription_event`) does not change its role: it adds a
  `subscription_event` registration next to the subscribe resolver, which
  `tests/requirements.rs` replays too (`event_steps_pass_the_server_startup_check`:
  the server accepts the pair and refuses an event step alone).
  The boxing rule rests on `plan::tests::components_are_exactly_the_mutually_reachable_nodes`
  (Tarjan's marking against reachability on every directed graph of up to
  4 nodes) and `boxes_only_by_value_cycles`.
- [`Naming.tla`](Naming.tla): Rust type names (`decide_type_names`,
  `src/naming.rs`). Three types, each with one of two generated names (two
  can collide after case conversion) and a rename (none, another type's
  name, a suffixed name, a fresh name, a reserved name, a keyword), claimed
  in every order. Rules: whether the configuration is accepted and every
  chosen name do not depend on the order (`OrderIndependent`), an accepted
  rename is the type's name, a type that is not renamed gets a suffix only
  for colliding with another generated name (`NoSilentSuffixFromRename`),
  names are distinct and never keywords or reserved. Pinned by
  `naming::tests::type_names_agree_with_the_model` (2,744 rows, each in all
  6 orders).
- [`Options.tla`](Options.tla): each `Config` option (`scalar`,
  `map_type`, `rename_type`, a field mode, `extra_field`, `type_attribute`,
  `subscription_event`, `list_stream`, `field_type`, `arg_type`, with
  duplicate settings for `extra_field` / `field_type` / `arg_type` and
  `propertyArg` for `arg_type` on a `Config::property` field) on each kind of
  type (missing, built-in scalar, custom scalar, enum, input, mapped input,
  interface, union, object, mapped object property field, mapped object
  resolved field, root with and without a struct, subscription root). Rules:
  no option is accepted and dropped (`NoOptionIgnored`), and an option given
  twice replaces the earlier setting (`LaterReplacesEarlier`). Pinned by
  `tests/implicit_states.rs` `options_agree_with_the_model`, which renders
  all 188 rows with and without the option and compares (`subscription_event`
  has an effect only on a subscription root field, `list_stream` only on a
  list field of an object that is not the subscription root, `field_type` on
  unmapped input objects, non-mapped objects, roots, and mapped-object
  resolver/entity-key fields, and `arg_type` on object resolver methods).
- [`Output.tla`](Output.tla): one build-script run (`generate`,
  `src/output.rs`): generate, print `cargo:rerun-if-changed`, compare with
  the file, write a temporary file of this process, rename it over the
  file. The environment runs two builds at once on one `write_to` path
  (cargo and rust-analyzer), lets rustc read the file at any moment, kills
  a run at any step and fails writes. Rules: readers only ever see a whole
  output (`ReadersSeeWhole`), at rest the file is a whole output
  (`WholeAtRest`), every run that ended printed its rerun lines, unchanged
  content is not rewritten (`NoChurn`), successful runs leave their output,
  and only a killed run leaves a temporary file. Pinned by
  `output::tests::transitions_agree_with_the_model` and the `write_to`
  tests in `tests/generator.rs` and `tests/implicit_states.rs`.

The as-is models in [`asis/`](asis/) are kept as evidence:

- `asis/ModelBuildAsIs.tla` violates `FederationTypesAlwaysSkipped` (12
  states: in a Federation v1 schema without `@link`, `scalar _Any` /
  `type _Service` placed before the first `@key`/`@extends` was added before
  `note_federation` set `federated = true`), `ImplicitQueryPreserved` (32
  states: `extend schema { mutation: ... }` set `explicit_roots = true`,
  dropping the default `Query` root), and `RootOpAgreesWithRoots` (16 states:
  `Model::root_operation` returned `Query` while `TypeDef::root_op` held
  `Mutation` when one type served both operations).
- `asis/ClassificationAsIs.tla` violates `RequiredIsRegistered` (160 rows)
  and `ModeHonoured`: the subscription root was skipped entirely, but the
  server requires its fields' resolvers (it executes a subscription
  operation like a query, once; since milestone 7 it requires a subscribe
  resolver instead, which the generated code now registers), so generated
  code for any schema with a `Subscription` root failed at startup and every option on it was
  ignored; and `@external` counted outside a federation subgraph (a schema
  declaring the directive itself), where the server treats it as any other
  directive, so a field with arguments got neither a resolver nor
  `default_resolver`. `tests/requirements.rs` fails on 104 of its 512 rows
  against PR #26.
- `asis/NamingAsIs.tla` violates `OrderIndependent`,
  `NoSilentSuffixFromRename` and `ValidIdent`: `rename_type("Apple",
  "Banana")` silently renamed the schema's `Banana` to `Banana2`, while
  `rename_type("Banana", "Apple")` was an error, only because `Apple`
  sorts first; a rename to a keyword generated `pub struct type`.
- `asis/OptionsAsIs.tla` violates `NoOptionIgnored` (11 rows:
  `type_attribute` on a missing type, a scalar, a mapped type or a root
  without a struct, and options on the subscription root) and
  `LaterReplacesEarlier` (`extra_field` given twice emitted `k` and `k_2`,
  both written to key `k`).
- `asis/OutputAsIs.tla` violates `ReadersSeeWhole` and `WholeAtRest`:
  `std::fs::write` truncates, then writes, so another build's rustc could
  read the committed file empty or half written, and a run killed in
  between, or a write failing with a full disk, left it truncated.

Every violation is reproduced by a test that fails on PR #26's code:
`tests/implicit_states.rs` (7 tests), `tests/requirements.rs` (104 rows),
`tests/options.rs` (14 rows) and, for the subscription root,
`tests/behaviour.rs` `parents_are_typed_and_property_fields_need_no_resolver` (its schema
gained a `Subscription`).

One more bug was found outside the models, in the emitter's formatting
state: the module wrapper re-indented the rendered body line by line, which
also indented the lines of multi-line string literals (the embedded SDL of
`schema_str` sources) and pushed lines laid out for 100 columns to 104. Its
indentation counter itself is balanced on every path (as the parser's
nesting counter was, PR #13); `Code` now checks it instead of underflowing.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by
`npx`.

```bash
cd crates/artemis-codegenerator/spec
for spec in ModelBuild Classification Naming Options Output \
            asis/ModelBuildAsIs asis/ClassificationAsIs asis/NamingAsIs asis/OptionsAsIs asis/OutputAsIs; do
  echo "== $spec"
  npx --yes tla@0.0.15 -continue $spec.tla | grep -E "is violated" | sort | uniq -c
done
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (every probe in each
fixed model's `.cfg` must appear). Any other name is a bug in the code or
in the model; drop the `grep` to see its shortest counterexample. The
as-is models must list the rules above. Sizes: ModelBuild 1,716 states
(as-is 1,818), Classification 1,536 rows, Naming 2,744, Options 188,
Output 1,044 states (as-is 5,206) with two runs; each runs in seconds.

## Limits

- Output: two concurrent runs and one reader, each write cut in two
  halves. `rename` is assumed atomic, as POSIX and Windows' `MoveFileEx`
  make it for a file in the same directory; power loss (no `fsync`) is not
  modelled. A run killed between writing and renaming its temporary file
  leaves `.{file}.{pid}.tmp` next to the output.
- Naming: three types, two generated names, suffixes up to 4; the
  generated names of argument structs, keys and traits (claimed after
  every schema type, so they take suffixes, never the schema's names) are
  not in the model.
- Classification: the default `ResolverRequirements`; a server configured
  with fewer requirements accepts a superset. Entity resolvers (one per
  type with a resolvable `@key`, on both sides) are checked by
  `tests/requirements.rs` only through the federated rows.

## Rerun when

- `ModelBuild.tla`: `detect_federation`, `RootState::transition`,
  `Builder::add_document`, `Builder::entry`, `Builder::finish`, or
  `Model::is_root` / `is_root_op` (`src/model.rs`) change.
- `Classification.tla`: `classify` (`src/classify.rs`), how `model.rs`
  sets `external` or the roots, the `properties` loop in `plan.rs`, or
  `artemis-server`'s `check_required` / `ResolverRequirements` or its
  list-stream verification (`NotAListField`) change.
- `Naming.tla`: `decide_type_names`, `Namer::claim`, the reserved names in
  `name_types`, or the keyword list change.
- `Options.tla`: a `Config` option is added, or `validate_config` /
  `check_attribute_targets` changes what it accepts.
- `Output.tla`: `write_if_changed` / `advance` (`src/output.rs`) or the
  order of printing and writing in `Generator::generate` change.
