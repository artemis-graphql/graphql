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

- [`SubscriptionStream.tla`](SubscriptionStream.tla) models a subscription's
  response stream (`SourceEventMapper` wrapped in `ResponseStream`,
  `src/subscription.rs`) driven by an async runtime and a hostile
  environment: the producer queues up to `N` events then completes or fails;
  each event's execution finishes at once or later, and may panic; the source
  may await a load on the subscription's own dataloader before each event;
  the consumer polls when woken (or spuriously), abandons a pending `next()`
  (a lost `select!`), catches a panic and polls again, drops or closes the
  stream at any time. `Transition(p, e)` is `subscription_transition`, pinned
  on all 36 `(SubscriptionPhase, SubscriptionEvent)` pairs by
  `subscription::tests::transition_table_agrees_with_the_model`; every phase
  change of the model goes through it. It checks one response per source
  event in order (`InOrderExactlyOnce`), nothing lost at completion or error
  and the error response last and once (`NoneLost`), at most one event held
  by the stream (`AtMostOneEventHeld`: the source is not polled while an
  event executes), that a finished or dropped stream owns no source,
  execution, queued key or waker (`TerminalOwnsNothing`,
  `DroppedOwnsNothing`), that each event's execute hooks run once
  (`HooksBalanced`), fused polls (`FusedAfterTerminal`), that a poll that
  unwound leaves the stream finished (`UnwoundOwnsNothing`,
  `PollAfterPanicIsNone`), no response after the end
  (`NothingAfterTerminal`), and no lost wake-up: a pending `next()` is
  always answered (`NextResolves`). Since PR #34 a subscription whose
  selection is resolver-free and uninstrumented runs each event on a
  `CompiledSubPlan` inline in the poll that received it (`Inline` in the
  model: EventReceived and ResponseReady in one step, never pending, but
  able to panic); `InlineNeverExecuting` checks that `executing` is then
  never observable between polls, and every property above holds for both
  paths. The stream keeps the request's dispatcher only if
  `BatchDispatcher::is_active()` after the subscribe step, which the
  model's `srcLoads => hasDispatcher` still assumes (see the module
  comment). 4,632 distinct states with `N = 2` (also checked with `N = 3`:
  7,872).
  [`asis/SubscriptionStreamAsIs.tla`](asis/SubscriptionStreamAsIs.tla) is
  the model of the code before this pass (PR #32), kept as evidence. It
  violates (TLC reports the first violated invariant of each state, so a
  probe listed after them can show as unreached):
  - `NextResolves` (S-1): a source stream that awaits a load through a
    loader taken from the subscribe resolver's context (the subscription's
    own scope, `ExecutionRequest::dispatcher`) waited forever: that
    dispatcher was only driven during the subscribe step. Reproduced by
    `artemis-server`'s
    `tests/subscription_states.rs::a_source_awaiting_the_subscriptions_loader_is_dispatched`.
    Fixed by pulling from the source through a `DispatchDriver` with the
    request's dispatcher (`NextEvent`).
  - `UnwoundOwnsNothing` and `PollAfterPanicIsNone` (S-2): a panicking
    resolver (or source) left the stream `Executing` with a poisoned
    execution and its source alive; polling again panicked again.
    Reproduced by `tests/subscription_states.rs`
    (`a_panicking_event_leaves_the_stream_finished`,
    `a_panicking_source_leaves_the_stream_finished`). Fixed in
    `ResponseStream::poll_next`, which moves the inner stream out for the
    poll and only puts it back if the poll returned.

  With the source not loading through the subscription's loaders, the
  as-is model passes `NextResolves` and every other property but the two
  panic ones: the rest of the lifecycle (order, buffering, fusing,
  cancellation in every phase, wake-ups) was already right.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.11 -continue crates/artemis-core/spec/DispatchDriver.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-core/spec/DefaultCoercion.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-core/spec/FieldTiming.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-core/spec/SubscriptionStream.tla \
  | grep "violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-core/spec/asis/SubscriptionStreamAsIs.tla \
  | grep "violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (all 5 probes in
`DispatchDriver.cfg`, all 4 probes in `DefaultCoercion.cfg`, all 4 probes
in `FieldTiming.cfg` and all 14 probes in `SubscriptionStream.cfg` must
appear). `asis/SubscriptionStreamAsIs.tla` is expected to list
`UnwoundOwnsNothing`, `PollAfterPanicIsNone` and the temporal
`NextResolves`.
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
  runs execute hooks);
- `subscription_transition`, `SubscriptionState`, `SourceEventMapper`,
  `SubscriptionRunner`, `NextEvent`, `PullEvent` or
  `ResponseStream::poll_next` in `src/subscription.rs` change, a phase or
  event is added, the source starts being polled while an event executes,
  the compiled plan stops completing an event within one poll, or
  `DispatchDriver` changes (rerun `DispatchDriver.tla` too).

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
- `SubscriptionStream.tla` abstracts an event's execution to "finishes now,
  later, or panics" (its own dataloader waves are `DispatchDriver.tla`'s, its
  scope `artemis-server`'s `SubscriptionScope.tla`) and the source's loads
  to one load before each event; the dispatch wave around the source is
  abstracted to "finishes in the same poll or later" (the driver's empty
  waves are `DispatchDriver.tla`'s). It models one subscription: separate
  subscriptions share nothing in `artemis-core` (each has its own
  `Subscription` and state). It assumes the consumer's executor polls a
  woken task eventually (fairness), not that it ever polls an idle one.
