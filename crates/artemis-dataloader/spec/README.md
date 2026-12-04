# Model-checked lifecycle

`KeyCache.tla` models the key / pending-queue / cache lifecycle of `DataLoader`
(`caching = true`): callers doing `load`, `prime`, `prime_overwrite`, `clear` and
`clear_all` in any order while up to two dispatches are queued, in flight,
failing or being cancelled.

The per-key eviction rules in it (`NextPhase`, `EvictionEffects`) are the
transition table of `src/lifecycle.rs`. The unit test
`transition_agrees_with_the_model_on_every_pair` pins the Rust function to that
table, so change both together.

## Run it

Needs Node only; the checker (`tla`, a TLC reimplementation) is fetched by `npx`.

```bash
npx --yes tla@0.0.11 -continue crates/artemis-dataloader/spec/KeyCache.tla \
  | grep "is violated" | sort | uniq -c
```

Invariants named `Probe*` are reachability probes and are *supposed* to be
listed: each proves the model reaches that situation, and all nine in
`KeyCache.cfg` must appear. Any other name in the list is a bug in the code or
in the model; drop the `grep` to see its trace.

## Rerun when

- `transition` in `src/lifecycle.rs` changes, or a phase or eviction is added;
- anything new writes `cache`, `pending_keys`, `pending_batch`,
  `pending_may_have_dups`, `cache_mutation_epoch` or `has_pending`;
- `extract_batch_values`, `remove_pending_cache_entries`, `DispatchGuard` or
  `BatchTable::clear_keeping` change.

## What it does not cover

`caching = false`, `max_batch_size` chunking, the waiter/waker protocol in
`src/slot.rs`, and panics inside user code (`K::clone`, the batch loader's
hashing). Bounds: 2 keys, 5 caller actions, 2 dispatches; also checked once at
3 keys, 6 actions and 3 dispatches.
