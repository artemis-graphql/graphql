# Artemis guides

Start with [getting started](getting-started.md). Every Rust code block in
these guides is compiled and run as a doc test of the unpublished
`artemis-docs` crate (`cargo test -p artemis-docs --doc`).

- [Getting started](getting-started.md): a subgraph from SDL to HTTP.
- [Schema-first resolvers](resolvers.md): the runtime API, macros and code
  generation.
- [Code-first schemas](code-first.md): defining types and resolvers in Rust,
  and hybrid SDL + code-first subgraphs.
- [Dataloaders](dataloaders.md): batching and caching per request.
- [Federation](federation.md): entities, `_service`, and what was and was
  not verified.
- [Errors](errors.md): public and internal errors, mapping and masking.
- [Scalars and directives](scalars-and-directives.md): built-in scalar mapping,
  custom scalars, and directive wirings.
- [Subscriptions](subscriptions.md): streams, WebSocket and SSE.
- [`@defer` and `@stream`](incremental-delivery.md): incremental delivery
  in process and over multipart HTTP.
- [Instrumentation and limits](limits.md): depth and complexity limits,
  transport limits, custom instrumentation.
- [Document cache](document-cache.md): built-in parse and validation caching,
  memory bounds, eviction, and request-dependent validation rules.
- [OpenTelemetry tracing](opentelemetry.md): spans, semantic conventions,
  opt-in field spans, and W3C `traceparent` context propagation.
- [Persisted operations and APQ](persisted-operations.md): Automatic Persisted
  Queries, trusted operation stores, allow-list mode, and manifest formats.
- [Testing with `artemis-test`](testing.md).
- [Performance and profiling](performance.md).
- [Model-checked state machines](specs.md): the TLA+ specs and how to
  re-run them.
- [Known limitations and what is unverified](known-limitations.md).
