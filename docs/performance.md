# Performance and profiling

Every crate has a latency and profiling harness under `benches/`. The
shared, unpublished `artemis-bench` crate (`bench/`) provides the corpora
(small, medium and large SDLs, query suites, entity batches), a counting
global allocator and percentile tables. The benches use dev-dependencies
only, so the runtime crates' dependencies stay the same.

| Kind | Benches | Measures |
|---|---|---|
| Latency | `core`, `parser`, `server`, `axum`, `dataloader`, `federation`, `generate`, `expand`, `runtime`, `incremental`, `subscription`, `json`, `overhead` | criterion wall-clock with saved baselines |
| Allocations | every `*_allocs` bench, plus `allocs` | deterministic alloc count, bytes and peak heap per operation |
| Tail latency | `tail_latency` (dataloader, server, axum), `subscription_latency` | `hdrhistogram` p50/p95/p99/p99.9 under concurrency |

CI only checks that the benches compile in the profiling profile
(`cargo check --workspace --benches --profile profiling`). It never runs
them. Numbers in pull requests come from developer machines.

## The workflow

Each optimisation pass follows the same loop:

1. Record a baseline on the unchanged code:
   `cargo bench -p artemis-core --bench core -- --save-baseline before`.
   The allocation benches print deterministic counts, so save their output
   too.
2. Profile the target harness. The workspace `[profile.profiling]`
   inherits `release` with debug info and no stripping, so any bench runs
   under `samply`, Instruments, `perf` or `cargo flamegraph`:
   `cargo bench -p artemis-core --profile profiling --bench core -- --profile-time 10 <filter>`.
3. Make one focused change.
4. Compare against the baseline
   (`cargo bench -p artemis-core --bench core -- --baseline before`) and
   re-run the other crates' harnesses that depend on the change, to check
   for regressions.

Allocation counts are the most useful signal on a noisy machine, because
they do not vary between runs. Several harnesses assert first that the two
sides being compared produce identical responses. For example, the
codegenerator and macros `runtime` benches compare generated or
macro-registered resolvers against hand-written ones (see
`crates/artemis-codegenerator/benches/README.md`).

There are no comparative benchmarks against other GraphQL implementations
in this repository.
