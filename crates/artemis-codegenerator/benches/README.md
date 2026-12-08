# artemis-codegenerator benches

Four harnesses, all built in CI by
`cargo check --workspace --benches --profile profiling`:

| Bench | What it measures | Run |
| --- | --- | --- |
| `generate` | Generation latency (`Generator::render`: parse, model, plan, emit) for the small, medium and large corpora of `artemis-bench` | `cargo bench -p artemis-codegenerator --bench generate` |
| `generate_allocs` | Deterministic allocation count, bytes and peak live heap of the same, with the output size | `cargo bench -p artemis-codegenerator --bench generate_allocs` |
| `runtime` | Startup and request latency of one schema served through the generated traits and through hand-written dynamic registrations (`support/mod.rs`) | `cargo bench -p artemis-codegenerator --bench runtime` |
| `runtime_allocs` | Deterministic allocation counts for the same, with the per-request delta | `cargo bench -p artemis-codegenerator --bench runtime_allocs` |

The runtime benches assert, before measuring, that both servers return
byte-identical responses without errors for every workload.

## What the runtime comparison measures

Both sides make the same builder calls (hand-written closures vs the
generated traits' `async_resolver`, `detached_async_resolver`,
`async_entity`, `list_stream`, `async_list_stream`) over
the same typed store and dataloaders; the generated side is the
checked-in `tests/snapshots/bench_runtime.rs`. The difference is the
typed layer:

- **Borrowed typed parents.** A resolver method receives a lightweight
  `Copy` view (`{Type}Ref<'_>`) wrapping the parent `OrderedMap`, reading
  fields on demand — borrowing `&str`/`&Value` via `input_field_ref` with
  zero allocations, decoding primitives/enums in place, and avoiding
  decoding unused fields (or `TryFrom<{Type}Ref<'_>>` when the full
  owned struct is needed).
- **Unboxed async futures.** Async trait methods return
  `impl Future<Output = Result<T, Error>> + Send` (or `+ use<'a, Self>`
  for detached non-root field resolvers) instead of a boxed trait object,
  so generated async resolvers add zero future-boxing allocations over
  hand-written registrations (0 Δ allocs on `dataloader fields (async)`,
  `parent-heavy list (async)` and `async root + loader`, and −50 allocs on
  `_entities (50, loader)`).
- **Arguments and results** decode and encode through structs instead of
  raw `Value`s; generated structs build `Value::Object` via
  `Value::object_unique` (skipping per-field duplicate-key scans) and
  apply input defaults directly via `input_field_or_else`.
- **Boxed item streams.** An async-list method (`Config::list_stream`)
  returns `EventStream<Item>`, a `Pin<Box<dyn Stream>>`: +1 allocation
  per call (including `list_stream_async`, whose setup future is now
  unboxed), and its items are `Result<Item, Error>` until the server
  converts them.

## Async lists

Three workloads cover `list_stream` / `list_stream_async`: a root list
of 100 products with sync setup, collected (`productStream(first: 100)`)
and under `@stream(initialCount: 10)` through `execute_incremental`
(every payload collected; both sides' payloads compared byte for byte),
and a per-parent list with async setup (`products(first: 20) {
related(first: 5) }`, 20 calls). Recorded with `cargo +1.100.0 bench`
on an Apple M1 Max (latency: criterion median, 3 s measurement):

| Workload | Δ allocs | Δ bytes | dynamic | generated |
| --- | ---: | ---: | ---: | ---: |
| async list (collected) | +1 | +2,416 | 30.4 µs | 27.7 µs |
| async list (@stream) | +1 | +2,416 | 107.6 µs | 104.1 µs |
| async list per parent (async) | +40 | +3,496 | 53.8 µs | 50.9 µs |

The allocations are the boxed stream (and, per parent, the boxed setup
future) per call; the bytes are the `Vec<Result<Product, Error>>` of
typed items and the boxes. The other workloads' allocation counts are
unchanged by the new fields and by `incremental_delivery(true)`; startup
grows on both sides with the larger schema (Δ 13 allocations, as before
plus the two registrations).
