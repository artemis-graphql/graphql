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
generated traits' `resolver_impl`, `list_stream_impl`,
`entity_impl`, `resolver`) over
the same typed store and dataloaders; the generated side is the
checked-in `tests/snapshots/bench_runtime.rs`. The difference is the
typed layer:

- **Typed parents.** Generated object structs implement `TypedObject` and
  `IntoValue` (`Value::Typed(Arc<T>)`), just like `#[derive(SimpleObject)]`
  and `Config::map_type` bindings. Default property fields read directly
  from the struct with zero intermediate `Value::Object` map allocation,
  and resolver methods receive `parent: &T` in O(1) via `Ctx::parent::<T>()`.
- **Unboxed async futures.** Every async trait method returns
  `impl Future<Output = Result<T, Error>> + Send` (implemented as plain
  `async fn` borrowing `&self`, `ctx: &Ctx<'_>`, and `parent: &T` across
  `.await` with no `use<'a>` or `Box::pin`). On the `resolve_owned` path,
  the executor hands ownership of the cloned `Arc` parent and context into
  a single boxed future per pending field, saving hundreds of map-building
  allocations per request over hand-written dynamic registrations
  (−300 allocs on `dataloader fields (async)`, −450 on
  `parent-heavy list (async)`, −4 on `async root + loader`, and −200 on
  `_entities (50, loader)`).
- **Arguments and results** decode and encode through structs instead of
  raw `Value`s; generated input structs apply input defaults directly via
  `input_field_or_else`, and generated output structs avoid building
  intermediate `Value::Object` maps altogether.
- **Unboxed item streams.** An async-list method (`Config::list_stream`
  or `Config::list_stream_async`) returns
  `Result<impl Stream<Item: StreamItem<Item>> + Send + use<Self>, Error>`
  (or a `Future` resolving to one), accepting infallible `Item` values as
  well as `Result<Item, E>` without `Box::pin` or `EventStream`.

## Async lists

Three workloads cover `list_stream` / `list_stream_async`: a root list
of 100 products with sync setup, collected (`productStream(first: 100)`)
and under `@stream(initialCount: 10)` through `execute_incremental`
(every payload collected; both sides' payloads compared byte for byte),
and a per-parent list with async setup (`products(first: 20) {
related(first: 5) }`, 20 calls). Recorded with `cargo +1.100.0 bench`
(generated minus dynamic):

| Workload | Δ allocs | Δ bytes | dynamic | generated |
| --- | ---: | ---: | ---: | ---: |
| async list (collected) | −100 | +1,900 | 18.7 µs | 14.5 µs |
| async list (@stream) | −100 | +1,900 | 41.7 µs | 38.1 µs |
| async list per parent (async) | −398 | −3,839 | 36.3 µs | 25.9 µs |

With `TypedObject` structs and unboxed RPITIT item streams, the generated
tier eliminates the per-item `Value::Object` map allocation and the
per-call stream box, beating the dynamic hand-written registration on
every async-list workload in both allocation count and latency.
