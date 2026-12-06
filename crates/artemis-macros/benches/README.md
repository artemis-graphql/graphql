# artemis-macros benches

Four harnesses, all built in CI by
`cargo check --workspace --benches --profile profiling`:

| Bench | What it measures | Run |
| --- | --- | --- |
| `expand` | Expansion time of `#[resolvers]`, free `#[query]`, the three `#[entity]` forms, the derives, and 100/300-item crate workloads on `proc_macro2` token streams through `artemis-macros-impl` (with and without SDL checks), plus parsing the library, medium and large SDLs | `cargo bench -p artemis-macros --bench expand` |
| `expand_allocs` | Deterministic allocation counts (allocs, bytes, peak live) and emitted-code size (token count and printed bytes) for the same expansion workloads | `cargo bench -p artemis-macros --bench expand_allocs` |
| `runtime` | Startup and request latency of the same schema and resolvers registered by hand and with the macros (`support/mod.rs`) | `cargo bench -p artemis-macros --bench runtime` |
| `runtime_allocs` | Deterministic allocation counts (bytes, peak live) for the same, with the per-operation delta; the target is 0 | `cargo bench -p artemis-macros --bench runtime_allocs` |

The runtime benches assert, before measuring, that both servers return
byte-identical responses without errors for every workload.

## Compile time: `cargo build --timings`

Expansion time is only part of what the macros cost in a build: rustc
must also load the proc-macro dylib and type-check the generated code.
To measure that end to end, time the macro-based subgraph
(`examples/subgraph-macros`, whose library is only the registrations; its
store and loaders come from the hand-written `examples/subgraph`) and the
proc-macro crates themselves, in a non-incremental debug build:

```sh
# 1. Remove the measured crates' artifacts (dependencies stay built).
cargo clean -p artemis-macros -p artemis-macros-impl \
  -p artemis-example-subgraph -p artemis-example-subgraph-macros

# 2. Rebuild them with timings.
CARGO_INCREMENTAL=0 cargo build -p artemis-example-subgraph-macros --lib --timings

# 3. Open the report and read the `artemis-macros-impl`, `artemis-macros`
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
