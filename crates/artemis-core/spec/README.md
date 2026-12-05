# Model-checked state machines

This directory holds TLA+ specifications for the explicit state machines in
`artemis-core`.

- [`DispatchDriver.tla`](DispatchDriver.tla) models `DispatchDriver` and
  `JoinAll` (`src/dispatch.rs`) driven by an async runtime, concurrent sibling
  resolvers (mixing `DataLoader` waves and external I/O), and a hostile
  `BatchDispatcher` (sync waves, async waves, stalling 0-key waves, spurious
  wakeups). `Transition(p, ev)` is the exact transition table of
  `driver_transition` in `src/dispatch.rs`, pinned across all 28
  `(DriverPhase, DriverEvent)` pairs by the unit test
  `dispatch::tests::driver_transition_agrees_with_spec_on_every_pair`.
- [`DefaultCoercion.tla`](DefaultCoercion.tla) models the 3-state DFS
  topological default-value coercer (`DefaultCoercionState` +
  `resolve_input_field_default` in `src/schema_builder.rs`), verifying O(V + E)
  single-evaluation per field, exact circular-default rejection, and
  independence from unrelated `InputObject` definitions.
- [`FieldTiming.tla`](FieldTiming.tla) models one `FieldTimingInstrumentation`
  shared by concurrent executions (any interleaving of their hooks, plus
  cancellation). Each execution owns a session keyed by its `ExecutionId`;
  `Transition(p, ev)` is the exact table of `timing_transition` in
  `src/instrumentation.rs`, pinned on all 8 `(TimingPhase, TimingEvent)` pairs
  by `instrumentation::tests::timing_transition_agrees_with_spec_on_every_pair`.
  [`asis/FieldTimingAsIs.tla`](asis/FieldTimingAsIs.tla) is the model of the
  old single shared buffer, kept as evidence: it violates `NoForeignSamples`
  and `NoLostSamples` (reproduced by `tests/implicit_states.rs`
  `field_timing_sessions::*`).

Not yet modelled:

- The subscription response stream (`SubscriptionPhase`,
  `subscription_transition` and `SourceEventMapper` in
  `src/subscription.rs`): created → streaming ⇄ executing → completed /
  errored / cancelled. It is written as one explicit state type whose every
  change goes through the transition table, pinned on all 36
  `(SubscriptionPhase, SubscriptionEvent)` pairs by
  `subscription::tests::transition_table_is_exactly_the_lifecycle`; the
  TLA+ model (source events, consumer polls, closes and drops interleaved
  with in-flight event executions) is the next model-checking pass.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.11 -continue crates/artemis-core/spec/DispatchDriver.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-core/spec/DefaultCoercion.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-core/spec/FieldTiming.tla \
  | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (all 5 probes in
`DispatchDriver.cfg`, all 4 probes in `DefaultCoercion.cfg`, and all 4 probes
in `FieldTiming.cfg` must appear).
Any other name in the list is a bug in the code or in the model; drop the
`grep` to see its shortest counterexample trace.

## Rerun when

- `driver_transition`, `DriverStorage`, `DispatchDriver::poll`, or `JoinAll`
  in `src/dispatch.rs` changes, or a new phase/event is added;
- `DefaultCoercionState`, `resolve_input_field_default`, or
  `coerce_schema_defaults` in `src/schema_builder.rs` changes;
- `timing_transition`, `TimingSessions`, or the `FieldTimingInstrumentation`
  hooks in `src/instrumentation.rs` change, or `ExecuteHooks` /
  `ExecutionId` handling in `src/executor.rs` changes (e.g. a new place that
  runs execute hooks).

## What they do not cover

- `DispatchDriver.tla` does not model future cancellation (`Drop`) mid-wave,
  panics inside user resolvers or `BatchDispatcher`, or unbounded chains of
  spurious empty waves (`MaxEmptyWaves = 1` in `.cfg`, also checked with 3
  resolvers and `MaxEmptyWaves = 2`).
- `DefaultCoercion.tla` models single-dependency edges per field over 2 fields
  (`Fields = {1, 2}`, `MaxExtraInputs = 2`, also checked at 3 fields); scalar
  and enum coercion rules themselves are covered by Rust unit and conformance
  tests.
- `FieldTiming.tla` checks 2 executions (execution 1 resolving 2 fields) —
  49 distinct states — and was also checked with 3 executions (307 states).
  It assumes `ExecutionId`s are unique per execution (a process-wide atomic
  counter) and that hooks for one execution are serialized by the shared
  `Mutex`; it does not model `timings()` readers racing a publish.
