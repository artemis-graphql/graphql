# Model-checked lifecycles

Each lifecycle of `DataLoader` is one explicit state machine with one pure
transition function in `src/lifecycle.rs`, and a TLA+ model here that checks
it against every interleaving of its environment. A unit test in
`src/lifecycle.rs` pins each Rust function to the table in its spec, so change
both together.

| Spec | Machine(s) | Rust table | Pinned by |
| --- | --- | --- | --- |
| `KeyCache.tla` | a key's cache entry, the pending queue, dispatches in flight | `transition` (`NextPhase`, `EvictionEffects`) | `transition_agrees_with_the_model_on_every_pair` |
| `BatchWaiters.tla` | a batch from queued to settled; each future's entry in the batch's waiter list | `batch_transition` (`BatchNext`, `BatchFx`), `waiter_transition` (`WaiterNext`, `WaiterFx`) | `batch_transition_agrees_with_the_model_on_every_pair`, `waiter_transition_agrees_with_the_model_on_every_pair` |

`KeyCache.tla` covers callers doing `load`, `prime`, `prime_overwrite`,
`clear` and `clear_all` in any order (`caching = true`) while up to two
dispatches are queued, in flight, failing or being cancelled.

`BatchWaiters.tla` covers one queued batch and the futures waiting on it: a
`LoadFuture` on one slot and a single-batch `LoadManyFuture` on two (the
`LoadManyOrderedFuture` single-batch paths make the same `Waiter` calls). The
dispatch publishes one outcome for the whole batch or one per chunk (ok or
err), and may be cancelled between chunks; the loader may be dropped while the
batch is still queued; futures are polled, woken, polled spuriously and
dropped in any order, and race the publisher on the batch mutex and the
`has_waiters` / `OnceLock` Dekker handshake (modeled sequentially consistent,
which is what the paired `SeqCst` fences provide).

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

Both are reproduced by `tests/implicit_states.rs`.

## Run them

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.11 -continue crates/artemis-dataloader/spec/KeyCache.tla \
  | grep "is violated" | sort | uniq -c

npx --yes tla@0.0.11 -continue crates/artemis-dataloader/spec/BatchWaiters.tla \
  | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation (all nine in
`KeyCache.cfg` and all ten in `BatchWaiters.cfg` must appear). Any other name
in the list is a bug in the code or in the model; drop the `grep` to see its
trace. `BatchWaiters.tla` also checks the temporal property
`EveryFutureFinishes`; a violation prints `Temporal properties were violated`.

## Rerun when

`KeyCache.tla`:

- `transition` in `src/lifecycle.rs` changes, or a phase or eviction is added;
- anything new writes `cache`, `pending_keys`, `pending_batch`,
  `pending_may_have_dups`, `cache_mutation_epoch` or `has_pending`;
- `extract_batch_values`, `remove_pending_cache_entries`, `DispatchGuard` or
  `BatchTable::clear_keeping` change.

`BatchWaiters.tla`:

- `batch_transition` or `waiter_transition` change, or a phase, event or
  effect is added;
- `Waiter`, `Batch::{is_published, unregister, abort_unresolved}`, the
  `set_*_outcome` publishers, `mark_has_waiters` / `has_waiters_after_publish`
  change;
- a future type gains a new way to wait on a `Batch`, or a new place takes a
  batch out of `pending_batch` (anything that owns a batch must apply
  `batch_transition`).

## What they do not cover

- `KeyCache.tla`: `caching = false`, `max_batch_size` chunking, and panics
  inside user code (`K::clone`, the batch loader's hashing). Bounds: 2 keys,
  5 caller actions, 2 dispatches; also checked once at 3 keys, 6 actions and
  3 dispatches.
- `BatchWaiters.tla`: one batch, 2 slots (2 chunks when chunked), 2 futures
  (13,763 distinct states). It does not model weak-memory reorderings beyond
  the fences, the `Multi` (several batches) future variants (they are built
  from `LoadFuture`s), or more than one waiter per future. Polls of a finished
  future panic and are not modeled.
