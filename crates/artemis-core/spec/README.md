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

- [`Publisher.tla`](Publisher.tla) models the incremental delivery
  publisher (`src/incremental/publisher.rs`): the graph of deferred
  fragments, deferred grouped field sets and streams, the payload loop
  (`publish`) and the consumer, under every order in which execution units
  finish, fail (null bubbling to a fragment's root, a stream item or
  source error) or are cancelled, and with the consumer dropping the stream
  at any point. The graph operations are recursive operators mirroring the
  Rust functions one to one; `RT(p, e)` is `record_transition`
  (`src/incremental/lifecycle.rs`), pinned on every row by
  `lifecycle::tests::record_table_is_pinned`. Six query shapes are chosen
  in `Init` (nested defers with the child listed first, sibling defers
  sharing a grouped field set, a stream inside two defers, a shared set at
  a deeper path, a stream inside a defer and a defer inside a stream, a
  stream orphaned by its parent's failure). It checks: every `pending` id
  announced once and before use (`AnnouncedOnce`, `AnnouncedBeforeUse`);
  one `completed` per id (`CompletedOnce`), for every announced id unless
  dropped (`EveryAnnouncedCompletes`); no `incremental` entry in a payload
  after its id's `completed` (`NoDataAfterCompleted`; in the same payload,
  shared data followed by a failure is allowed, as in graphql-js); every
  field delivered once (`DataOnce`, `NoGaps`); a parent before its children
  (`ParentFirst`); a failure reported on every fragment it hit
  (`FailureReported`); `hasNext: false` only on the last payload, which is
  not empty, and none after it (`HasNextLastOnly`, `EndedMeansLast`,
  `NoEmptyPayload`, `LastPayloadNotEmpty`); only live records run, and a
  cancelled or dropped one holds no task (`RunningAreLive`,
  `CancelledHoldsNothing`, `DroppedOwnsNothing`); no panic (`NoPanic`); and
  that the stream ends (`Terminates`). Re-derived for PR #42's inline
  paths (PR #43): `start_and_poll_task` starts a released unit and polls
  it once in the same poll, where resolver-free grouped field sets and
  synchronous stream batches finish without a future; the poll handles
  the running units' completions first, then the started ones in order,
  and an inline unit never enters `running`. That is the model's
  `StartAndPoll` (`ProbeFinishedWhenStarted` shows it happens).
  `Emitter::emit_with` changes the publisher phase and hands the payload
  over under one lock: the model now carries the phase, `PT(p, e)` is
  `publisher_transition`, pinned row by row by
  `lifecycle::tests::publisher_table_is_pinned`, and `PhaseAgrees` checks
  it against the loop (Draining once the last payload is out, Completed
  once taken, Cancelled once dropped). The dense fragment table
  (`Vec<Option<Fragment>>` by discovery key, filled out of key order when
  a unit that recorded a fragment finishes after a later one) is keyed by
  name in the model and pinned by `tests/incremental_equivalence.rs`
  `fragments_recorded_out_of_key_order`. 89,694 distinct states with
  `MaxBatches = 2` (items per stream; 59,769 before the phase and the
  inline flag), all 12 probes reached.
  [`asis/PublisherAsIs.cfg`](asis/PublisherAsIs.cfg) runs the same module
  with `Fixes = FALSE` (PR #39's code); 89,366 states (59,554 before PR #43 added the phase). It violates:
  - `NoPanic` (I-1): a fragment failing in the poll that released it
    cancelled one of its grouped field sets after the loop had queued it to
    start; `task_future` panicked on the missing record. Reproduced by
    `tests/incremental_states.rs::a_group_cancelled_in_the_poll_that_started_it_is_not_run`.
    Fixed: the loop only starts tasks whose record is still live.
  - `EveryAnnouncedCompletes` (I-2): a stream found in a set shared by two
    fragments was announced when one completed; the other then failed and
    `cancel_descendants` cancelled the announced stream, which never got
    its `completed` (the response ended with it pending). Reproduced by
    `an_announced_stream_outlives_the_failure_of_a_sibling_parent`. Fixed:
    only streams not yet announced are cancelled with a parent.
  - `NoDataAfterCompleted` (I-3): shared data went under the id of the
    deepest fragment even when that fragment had already completed with
    errors. Reproduced by
    `shared_data_is_not_delivered_under_a_completed_fragment`. Fixed: the
    best id is a fragment still executing (graphql-js
    `_getBestIdAndSubPath` skips released records).
  - `ParentFirst` (I-4): a nested fragment whose fields come before its
    parent's in the selection was attached before the parent's grouped
    field set was linked, so it was promoted to the root: announced with
    its parent and delivered before it, and not cancelled with it.
    Reproduced by `a_nested_fragment_listed_first_still_waits_for_its_parent`
    and `a_nested_fragment_listed_first_is_cancelled_with_its_parent`.
    Fixed: `add_records` links every grouped field set before attaching
    any fragment.
  - `FailureReported` (I-5): a fragment that failed before it was announced
    vanished; graphql-js announces it when its parent completes and
    completes it with the errors ("Announces a nested fragment before
    completing its shared failure"). Reproduced by
    `a_fragment_that_failed_before_it_was_announced_reports_the_failure`.
    Fixed with `RecordPhase::Failed` (`Pending --Fail--> Failed
    --Release--> Errored`).
  The probe `ProbeNestedAnnouncedLater` is unreachable as is (I-4: the
  nested fragment was never announced after its parent).
- [`IncrementalDispatch.tla`](IncrementalDispatch.tla) models dataloader
  dispatch for incremental work: the `publish` loop, the request's
  `BatchDispatcher` driven by `DispatchDriver` (`drive(NextCompletions)`),
  a deferred grouped field set waiting on a load, and a stream whose next
  item may be ready at every poll, with a consumer that polls, holds a
  payload, or drops the stream. It checks that no wake-up is lost
  (`NoLostWakeup`) and that the deferred load is dispatched and the unit
  delivered unless the stream is dropped (`DeferredLoadResolves`). 270
  distinct states, all 5 probes reached.
  [`asis/IncrementalDispatchAsIs.cfg`](asis/IncrementalDispatchAsIs.cfg)
  (`Fixes = FALSE`, 352 states) violates `DeferredLoadResolves` (I-6): a
  stream with a ready item resumes in every iteration, so the units are
  never all pending at once and the driver never starts the wave; the
  deferred load starves as long as the stream produces. Reproduced by
  `tests/dataloader_integration.rs::a_ready_stream_does_not_starve_a_deferred_load`.
  Fixed: before resuming streams, the loop runs a wave if units are
  running and keys are queued.

  Behaviour verified outside the models: `tests/incremental_states.rs::a_running_group_cancelled_by_failures_closes_its_hooks`
  (a running unit cancelled by failures has its future dropped at once and
  its execute hooks closed with `on_execute_cancelled`, exactly once per
  unit).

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

The incremental delivery models print every violating state under
`-continue` (the as-is publisher run prints gigabytes); run them through
the `fix-implicit-states` checker, which prints one shortest trace per
property and REACHABLE/UNREACHABLE per probe (it needs an absolute
`-config` path):

```bash
for m in Publisher.cfg asis/PublisherAsIs.cfg IncrementalDispatch.cfg asis/IncrementalDispatchAsIs.cfg; do
  TLA_VERSION=0.0.11 node ~/.claude/skills/fix-implicit-states/scripts/check.mjs \
    "$PWD/crates/artemis-core/spec/$(basename ${m%.cfg} | sed 's/AsIs$//').tla" \
    -config "$PWD/crates/artemis-core/spec/$m"
done
```

or, with `npx` alone, `npx --yes tla@0.0.11 -config "$PWD/crates/artemis-core/spec/Publisher.cfg" crates/artemis-core/spec/Publisher.tla`
(stops at the first violation). Expected: `Publisher.cfg` and
`IncrementalDispatch.cfg` pass with every probe reached;
`PublisherAsIs.cfg` violates `NoPanic`, `EveryAnnouncedCompletes`,
`NoDataAfterCompleted`, `ParentFirst` and `FailureReported` (and leaves
`ProbeNestedAnnouncedLater` unreached); `IncrementalDispatchAsIs.cfg`
violates `DeferredLoadResolves`.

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
- anything in `src/incremental/publisher.rs` or `record_transition` /
  `RecordPhase` in `src/incremental/lifecycle.rs` changes (rerun
  `Publisher.tla`), the executor starts recording fragments, groups or
  streams in a different order (`Disc` in the model), or the loop's
  dispatch (`drive`, the top-of-loop wave) changes (rerun
  `IncrementalDispatch.tla`).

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
- `Publisher.tla` abstracts execution: a unit finishes, fails (null
  bubbling to its fragments' roots) or is cancelled, without modelling the
  fields inside it; each stream item is one batch (`MaxBatches = 2`, also
  checked with 3); the six query shapes are chosen to exercise nested,
  shared, streamed and orphaned records, not every document. Dataloader
  waves are `IncrementalDispatch.tla`'s, which models one deferred unit
  and one stream (one load each).
