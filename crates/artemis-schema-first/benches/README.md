# artemis-schema-first benches

Four harnesses, all built in CI by
`cargo check --workspace --benches --profile profiling`:

| Bench | What it measures | Run |
| --- | --- | --- |
| `expand` | Expansion time of `#[resolvers]`, free `#[query]`, the three `#[entity]` forms, the derives, and 100/300-item crate workloads on `proc_macro2` token streams through `artemis-macros-impl` (with and without SDL checks), plus parsing the library, medium and large SDLs | `cargo bench -p artemis-schema-first --bench expand` |
| `expand_allocs` | Deterministic allocation counts (allocs, bytes, peak live) and emitted-code size (token count and printed bytes) for the same expansion workloads | `cargo bench -p artemis-schema-first --bench expand_allocs` |
| `runtime` | Startup and request latency of the same schema and resolvers registered by hand and with the macros (`support/mod.rs`) | `cargo bench -p artemis-schema-first --bench runtime` |
| `runtime_allocs` | Deterministic allocation counts (bytes, peak live) for the same, with the per-operation delta; the target is 0 | `cargo bench -p artemis-schema-first --bench runtime_allocs` |

The runtime benches assert, before measuring, that both servers return
byte-identical responses without errors for every workload.

## Async lists

Three workloads compare `stream` resolvers (`#[query(stream)]`,
`#[resolver(Product, stream)]`) with hand-written `list_stream` /
`list_stream_async` registrations: a root list of 100 products with sync
setup, collected (`productStream(first: 100)`) and under
`@stream(initialCount: 10)` through `execute_incremental` (every payload
collected and compared byte for byte), and a per-parent list with an
`async fn` setup (`products(first: 20) { related(first: 5) }`, 20 calls).
Recorded with `cargo +1.100.0 bench` on an Apple M1 Max (latency:
criterion median, 3 s measurement):

| Workload | Δ allocs | Δ bytes | hand | macros |
| --- | ---: | ---: | ---: | ---: |
| async list (collected) | 0 | 0 | 27.5 µs | 27.6 µs |
| async list (@stream) | 0 | 0 | 102.2 µs | 101.3 µs |
| async list per parent (async) | 0 | +1,600 | 52.8 µs | 52.8 µs |

The one difference: an `async fn` stream resolver's setup future awaits
the function's own future, so the boxed setup future is 80 bytes larger
per call (20 calls) than a hand-written `async move` block that does the
work inline; there is no `try_list_stream_async` to hand the function's
future over directly, as `#[query] async fn` does with
`try_resolver_async`. The other workloads' allocation counts are
unchanged by the new fields and by `incremental_delivery(true)`; startup
grows equally on both sides with the larger schema (Δ 0).

## Compile time: `cargo build --timings`

Expansion time is only part of what the macros cost in a build: rustc
must also load the proc-macro dylib and type-check the generated code.
To measure that end to end, time the macro-based subgraph
(`examples/subgraph-macros`, whose library is only the registrations; its
store and loaders come from the hand-written `examples/subgraph`) and the
proc-macro crates themselves, in a non-incremental debug build:

```sh
# 1. Remove the measured crates' artifacts (dependencies stay built).
cargo clean -p artemis-schema-first -p artemis-macros-impl \
  -p artemis-example-subgraph -p artemis-example-subgraph-macros

# 2. Rebuild them with timings.
CARGO_INCREMENTAL=0 cargo build -p artemis-example-subgraph-macros --lib --timings

# 3. Open the report and read the `artemis-macros-impl`, `artemis-schema-first`
#    and `artemis-example-subgraph-macros` units (frontend = expansion
#    and type checking, codegen = LLVM).
open target/cargo-timings/cargo-timing.html
```

`cargo clean -p` also removes the crates the measured ones depend on in
the workspace (`artemis-core`, `artemis-server`, ...), so those rebuild
too; they are listed separately in the report. `syn`, `quote` and
`proc-macro2` are usually already built for other dependencies, so they
are not in the measured set; add `-p syn` to step 1 to include them.

To see where rustc spends its time inside one crate, use nightly's
self-profiler
(`cargo +nightly rustc -p artemis-example-subgraph-macros --lib -- -Z self-profile`)
and summarise the output with `measureme`'s `summarize`; the
`expand_proc_macro` query is the macros' share.
