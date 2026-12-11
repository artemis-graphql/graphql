# Model-checked lifecycles

Each lifecycle of `DataLoader` is one explicit state machine with one pure
transition function in `src/lifecycle.rs`, and a TLA+ model here that checks
it against every interleaving of its environment. A unit test in
`src/lifecycle.rs` pins each Rust function to the table in its spec, so change
both together.

| Spec | Machine(s) | Rust table | Pinned by |
| --- | --- | --- | --- |
| `KeyCache.tla` | a key's cache entry, the pending queue, dispatches in flight | `transition` (`NextPhase`, `EvictionEffects`) | `transition` in `src/lifecycle.rs` |
| `BatchWaiters.tla` | a batch from queued to settled; each future's entry in the batch's waiter list | `batch_transition` (`BatchNext`, `BatchFx`), `waiter_transition` (`WaiterNext`, `WaiterFx`) | `batch_transition`, `waiter_transition` in `src/lifecycle.rs` |
| `ChunkedDispatch.tla` | chunked `dispatch_chunked()` storage mode (`Unified` vs `Chunked` vs `Settled`) and prefix flush across chunk groups | `chunk_dispatch_transition` (`ChunkDispatchNext`, `ChunkDispatchFx`) | `chunk_dispatch_transition_agrees_with_the_model_on_every_pair` |
| `LoadManyFuture.tla` | single-enum lifecycle of `LoadManyFuture` (`LoadManyState`) and `LoadManyOrderedFuture` (`LoadManyOrderedState`), including cached errors and `aborted()` unwinds | single-enum state (`Ready`, pending variants, `Completed`) in `src/slot.rs` | regression tests in `tests/implicit_states.rs` |

`KeyCache.tla` covers callers doing `load`, `prime`, `prime_overwrite`,
`clear` and `clear_all` in any order (`caching = true`) while up to two
dispatches are queued, in flight, failing or being cancelled.

`BatchWaiters.tla` covers one queued batch (3 slots across 2 chunks with
`max_batch_size = 2`, so `chunk != slot` and slots 1 and 2 share chunk 0) and
the futures waiting on it: a `LoadFuture` on slot 1 and a single-batch
`LoadManyFuture` on slots `{2, 3}` (the `LoadManyOrderedFuture` single-batch
paths make the same `Waiter` calls). It models shared deduplicated waiter
entries (`id -> (chunk, count, task)`), stale ids after publisher take, task
migration between polls, `Waiter::park` as join / refresh-in-place (`count = 1`)
/ split (`count > 1`), `Batch::unregister` as count decrement, park-time chunk
computation from `Batch::chunk_layout` before `init_chunks` runs, and unwinds
during `Waiter::park`. The dispatch publishes one outcome for the whole batch or
one per chunk (ok or err), and may be cancelled between chunks; the loader may
be dropped while the batch is still queued; futures are polled, woken, polled
spuriously and dropped in any order, and race the publisher on the batch mutex
and the `has_waiters` / `OnceLock` Dekker handshake (modeled sequentially
consistent, which is what the first-waiter `SeqCst` fence under `Batch::state`
in `lock_and_mark_waiters` / `mark_has_waiters_locked` paired with
`has_waiters_after_publish` provides).

`asis/BatchWaitersAsIs.tla` is the model of the code before the batch / waiter
machines were made explicit, kept as evidence. It violates:

- `EveryFutureFinishes` (BW-1): dropping every `DataLoader` handle (or
  replacing a registered loader) with keys still queued left their futures
  pending forever, with nothing able to dispatch or wake them.
- `NoWakerRetainedAfterFinish` (BW-2): a single-batch `load_many` /
  `load_many_ordered` over a chunked dispatch that saw an error in one chunk
  returned `Err` but left its waker registered on a still-unresolved slot in
  another chunk; the batch kept the waker alive and woke the finished task
  when that chunk resolved.

`asis/BatchWaitersSharedParkAsIs.tla` is the model of commit `e747933` (after
waiter deduplication was added, before the panic-safety fix in `Waiter::park`).
It violates:

- `CountMatchesHolders`, `ParkedWaiterPresent`, and `EveryFutureFinishes`
  (BW-3): when re-parking on a shared entry (`count > 1`) with a new waker or
  chunk, `existing.count -= 1` ran before `insert_waiter`. If `insert_waiter`
  unwound (`Waker::clone` panic or id overflow), the future still held the old
  id with its count already decremented; its subsequent drop called
  `unregister` and decremented a second time, deleting the entry a sibling
  future still relied on so the sibling was never woken.
- `EntryChunkMatchesRegSlot`: when refreshing an unshared entry in place
  (`count == 1`), `existing.chunk_idx = chunk_idx` ran before
  `existing.waker.clone_from(waker)`, so an unwind in `clone_from` left the
  entry pointing at the new chunk while `SlotWaiter::slot` still held the old
  slot.

All three are reproduced by `tests/implicit_states.rs`.

`ChunkedDispatch.tla` covers `dispatch_chunked()`, `run_chunk_group()`, and
`poll_group_slots()` across two chunk groups (5 chunks: Group 0 = chunks 1..2,
Group 1 = chunks 3..5) with every combination of `Ok`, `Err`, `Pending`,
`Panic`, and cancellation. `asis/ChunkedDispatchAsIs.tla` is the model before
`chunk_dispatch_transition` and `ChunkDispatchStorage` were introduced; it
violates:

- `InitChunksAtMostOnce` (CD-1): passing `chunks_initialized: bool` by value
  into `run_chunk_group` caused `dispatch_chunked` to call `Batch::init_chunks`
  a second time after `poll_group_slots` already initialized per-chunk storage.
- `PrefixFlushedBeforeLaterChunkPublished` (CD-2): when Group 0 completed
  synchronously (`AllOk` in `unified`) and Group 1 hit `Err` or `Pending`,
  `poll_group_slots` published Group 1's earlier chunks to `Batch::chunked`
  while Group 0 remained unflushed in `unified`.
- `NoSucceededPrefixAbortedAfterLaterChunkPublished` (CD-3): if a subsequent
  chunk in Group 1 panicked inside `poll_group_slots`, `DispatchGuard::drop`
  aborted the unflushed Group 0 chunks even though Group 0 had succeeded and a
  later Group 1 chunk was already published.

`LoadManyFuture.tla` covers constructing and polling `LoadManyFuture` and
`LoadManyOrderedFuture` across cached hits, misses, cached errors, and
`FastOutcome::Aborted` unwinds. `asis/LoadManyFutureAsIs.tla` violates:

- `ImmediateErrorExclusive` (LM-1): storing `immediate_error: Option<E>`
  separately from `results`/`pending`/`state` retained cached values and
  `Arc<Batch>` references alongside an immediate cached error.
- `AbortedUnwindMarksCompleted` (LM-2): panicking via `aborted()` before
  transitioning to `Completed` left cached values and sibling pending wakers
  alive on caught unwinds and did not mark the future completed.

All five are reproduced by `tests/implicit_states.rs`.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.15 -continue crates/artemis-dataloader/spec/KeyCache.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.15 -continue crates/artemis-dataloader/spec/BatchWaiters.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.15 -continue crates/artemis-dataloader/spec/ChunkedDispatch.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.15 -continue crates/artemis-dataloader/spec/LoadManyFuture.tla \
  | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (all nine in
`KeyCache.cfg`, all fifteen in `BatchWaiters.cfg`, all seven in
`ChunkedDispatch.cfg`, and all four in `LoadManyFuture.cfg` must appear). Any
other name in the list is a bug in the code or in the model; drop the `grep` to
see its trace. `BatchWaiters.tla` also checks the temporal property
`EveryFutureFinishes`; a violation prints `Temporal properties were violated`.

## Rerun when

`KeyCache.tla`:

- `transition` in `src/lifecycle.rs` changes, or a phase or eviction is added;
- anything new writes `LoaderState::index` (`KeyIndex`), `pending_keys`,
  `pending_batch`, `pending_may_have_dups`, `cache_mutation_epoch` or
  `has_pending`;
- `extract_batch_values`, `remove_pending_cache_entries`, `DispatchGuard` or
  `BatchTable::clear_keeping` change.

`BatchWaiters.tla`:

- `batch_transition` or `waiter_transition` change, or a phase, event or
  effect is added;
- `Waiter`, `Waiters`, `BatchInner`, `ChunkLayout`,
  `Batch::{is_published, unregister, abort_unresolved}`, the `set_*_outcome`
  publishers, `lock_and_mark_waiters` / `mark_has_waiters_locked` /
  `has_waiters_after_publish` change;
- a future type gains a new way to wait on a `Batch`, or a new place takes a
  batch out of `pending_batch` (anything that owns a batch must apply
  `batch_transition`).

`ChunkedDispatch.tla`:

- `chunk_dispatch_transition` in `src/lifecycle.rs` changes, or a phase, event,
  or effect is added;
- `dispatch_chunked`, `run_chunk_group`, `poll_group_slots`,
  `transition_to_chunked`, `flush_unified_prefix`, or `Batch::init_chunks`
  change.

`LoadManyFuture.tla`:

- `LoadManyState`, `LoadManyOrderedState`, `LoadFuture::poll_outcome`,
  `load_many_cached_warm`, `load_many_ordered_cached_cold`, or
  `load_many_ordered_cached_warm` change.

## What they do not cover

- `KeyCache.tla`: `caching = false`, `max_batch_size` chunking, and panics
  inside user code (`K::clone`, the batch loader's hashing). Bounds: 2 keys,
  5 caller actions, 2 dispatches (117,250 distinct states); also checked once
  at 3 keys, 6 actions and 3 dispatches.
- `BatchWaiters.tla`: one batch, 3 slots across 2 chunks (`max_batch_size = 2`),
  2 futures, 2 tasks, 3 waiter ids (118,699 distinct states, depth 32). It does
  not model weak-memory reorderings beyond the fences, the `Multi` (several
  batches) future variants (they are built from `LoadFuture`s), or inline vs
  heap waiter storage (`Waiters::Empty | NonEmpty { first, extra }` makes
  `first = None, extra != []` unrepresentable in Rust and is covered by unit
  tests). Polls of a finished future panic and are not modeled.
- `ChunkedDispatch.tla`: 2 chunk groups (5 chunks: 2 in Group 0, 3 in Group 1;
  1,211 distinct states, depth 13), abstracting `CHUNK_GROUP_SIZE = 4`. It does
  not model panics inside user `Hash`/`Eq`/`Clone` during `scatter_chunk_group_into`
  or `extract_batch_values`.
- `LoadManyFuture.tla`: 2 keys (19 distinct states, depth 4), abstracting the
  specific single-batch vs multi-batch storage variants into a single `Pending`
  state; waiter registration details are covered by `BatchWaiters.tla`.
