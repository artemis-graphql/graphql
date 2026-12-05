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

Both sides make the same builder calls (`resolver`, `resolver_async`,
`entity_fn_async`) over the same typed store and dataloaders; the
generated side is the checked-in `tests/snapshots/bench_runtime.rs`. The
difference is the typed layer, and it is not zero:

- **Typed parents.** A resolver method receives its parent decoded into
  the generated struct, every field of it: for `Product.label` that is
  4 fields (3 strings) where the dynamic resolver reads the 2 it needs.
  Per call: +2 allocations here.
- **Boxed async futures.** An async method returns `ResolverFuture<T>`,
  a `Pin<Box<dyn Future>>` (see the crate docs for why): +1 allocation
  per async call.
- **Arguments and results** decode and encode through structs instead of
  values; for root fields this is at parity (the dynamic side clones the
  filter value, the generated side decodes it into `ProductFilter`).

A resolver that needs to avoid the parent decode on a hot path can keep
the field dynamic (`Config::property`, or not generating a method) and
register a hand-written resolver for it.
