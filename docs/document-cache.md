# Document cache

Every `Server` caches parsed and validated GraphQL documents by default, so
repeated operations skip both lexing/parsing and built-in GraphQL validation
across queries, mutations, subscriptions (`Server::subscribe`), and incremental
delivery (`Server::execute_incremental` with `@defer` / `@stream`).

The cache (`DocumentCache`) is built on the public `Instrumentation` hooks
(`wrap_parse` returning `ParseResult::validated`, `wrap_validate` storing on
miss). Because it declares `InstrumentationPhases::PARSE | VALIDATE`, it keeps
execution, field resolution, compiled subscription plans, and incremental fast
paths free of per-field instrumentation overhead.

## Configuration

The cache is enabled on every `Server` with `DocumentCacheConfig::default()`.
Customize its bounds with `ServerBuilder::document_cache`, share a pre-created
handle with `ServerBuilder::shared_document_cache`, or turn it off with
`ServerBuilder::document_cache(None)` (leaving an uninstrumented server on its
zero-cache fast path):

```rust
use artemis_server::{DocumentCacheConfig, Server};
use artemis_test::Tester;

let server = Server::builder()
    .sdl("type Query { hello(name: String = \"world\"): String! }")
    .query("hello", |ctx| {
        let name: String = ctx.arg("name")?;
        Ok(format!("Hello, {name}!"))
    })
    .document_cache(Some(
        DocumentCacheConfig::new()
            .max_entries(512)
            .max_bytes(2 * 1024 * 1024)
            .max_document_bytes(32 * 1024),
    ))
    .build()
    .unwrap();

let tester = Tester::new(server.clone());
tester.execute_blocking("{ hello }").assert_ok();
tester.execute_blocking("{ hello }").assert_ok();

let stats = server.document_cache().unwrap().stats();
assert_eq!(stats.entries, 1);
assert_eq!(stats.misses, 1);
assert_eq!(stats.hits, 1);

// Turn caching off completely:
let uncached = Server::builder()
    .sdl("type Query { ok: Boolean! }")
    .query("ok", |_| Ok(true))
    .document_cache(None)
    .build()
    .unwrap();
assert!(uncached.document_cache().is_none());
```

Bind each `DocumentCache` instance to a single `Schema`: do not pass the same
`Arc<DocumentCache>` to two servers with different schemas.

## Memory bounds, eviction, and failure policy

| Setting | Default | Purpose |
|---|---|---|
| `max_entries` | `DEFAULT_DOCUMENT_CACHE_MAX_ENTRIES` (`1,024`) | Maximum number of cached documents across all shards. |
| `max_bytes` | `DEFAULT_DOCUMENT_CACHE_MAX_BYTES` (`4 MiB`) | Maximum total tracked source bytes across all shards. |
| `max_document_bytes` | `DEFAULT_DOCUMENT_CACHE_MAX_DOCUMENT_BYTES` (`64 KiB`) | Documents larger than this bypass the cache so one huge query cannot evict many small ones. |

- **Concurrency.** Entries are partitioned across up to 32 independent shards
  (chosen as a power of two from the configured bounds) behind per-shard
  `RwLock`s and per-shard atomic counters. Cache hits acquire only a shared
  read lock, perform zero heap allocations, and avoid dirty atomic writes once
  an entry is hot.
- **Flood resistance.** When a shard has free capacity, misses are admitted
  immediately. Once full, a TinyLFU doorkeeper Bloom filter fronting a 4-row,
  4-bit Count-Min Sketch guards a CLOCK eviction hand: one-shot junk documents
  stop at the doorkeeper without decaying resident frequencies or evicting hot
  entries, while genuinely repeated new queries age out idle entries and
  replace them.
- **Failures are not cached.** Parse errors, built-in validation errors, and
  documents rejected by validation hooks are never stored. This prevents
  invalid junk from consuming cache budget and prevents a request-dependent
  rejection (for example an unauthenticated caller failing an introspection
  check) from poisoning the cache for authorized callers.

## Rule for request-dependent validation hooks

Skipping validation on a cache hit is only safe for rules whose outcome depends
exclusively on `(schema, document)`. Artemis enforces this with
`Instrumentation::validation_cacheability`:

- **`ValidationCacheability::PerRequest` (the default).** Every custom
  `Instrumentation` defaults to `PerRequest`. Even on a cache hit, `PerRequest`
  hooks still run during validation (with the built-in GraphQL validator
  skipped and `ValidateContext::already_validated() == true`), so a cache hit
  can **never** let a request through that a per-request rule would reject.
- **`ValidationCacheability::DocumentOnly`.** Built-in
  `MaxDepthInstrumentation` and `MaxComplexityInstrumentation` declare
  `DocumentOnly`. Because `Server` installs its `DocumentCache` outermost,
  inner `DocumentOnly` validators run on a miss before the document is stored
  and are skipped on a hit. Override `validation_cacheability()` to return
  `ValidationCacheability::DocumentOnly` on a custom validator **only** when
  its accept/reject decision depends strictly on `(schema, document)` with no
  request data, extensions, operation name, or mutable external policy.
- **Outer validators.** Any validator registered *outside* a cache (at an
  earlier index) always runs on a hit because the cache could not observe its
  errors when storing the entry.
- **Built-in depth guard.** `ServerBuilder::max_depth` /
  `ExecutionRequest::max_depth` runs after validation regardless of whether
  validation was cached, and always runs on a hit.
- **Phase narrowing.** Instrumentations that only inspect a subset of phases
  can override `Instrumentation::phases()` (for example
  `InstrumentationPhases::VALIDATE`) so the executor keeps its fast paths for
  other phases.

```rust
use artemis_core::{
    GraphQLError, Instrumentation, NextValidate, ValidateContext, ValidateResult,
};
use artemis_parser as ast;
use artemis_server::Server;
use artemis_test::{ExpectedError, Tester};

struct Admin;

struct RequireAdminForIntrospection;

// `validation_cacheability()` defaults to `ValidationCacheability::PerRequest`,
// so this guard still runs on cache hits without any extra opt-in.
impl Instrumentation for RequireAdminForIntrospection {
    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        let mut res = next.run(ctx);
        let asks_introspection = ctx.document.definitions.iter().any(|def| {
            matches!(def, ast::Definition::Operation(op) if op.selection_set.selections.iter().any(|s| {
                matches!(s, ast::Selection::Field(f) if matches!(f.name.as_str(), "__schema" | "__type"))
            }))
        });
        if asks_introspection && ctx.data.get::<Admin>().is_none() {
            res.errors.push(GraphQLError::new("introspection requires admin"));
        }
        res
    }
}

let server = Server::builder()
    .sdl("type Query { ok: Boolean! }")
    .query("ok", |_| Ok(true))
    .instrumentation(RequireAdminForIntrospection)
    .build()
    .unwrap();
let tester = Tester::new(server.clone());

// Authenticated request succeeds and populates the document cache:
tester
    .query("{ __schema { queryType { name } } }")
    .data(Admin)
    .execute_blocking()
    .assert_ok();
assert_eq!(server.document_cache().unwrap().len(), 1);

// Unauthenticated request hits the cache (skipping parse & built-in validation)
// yet is still rejected by `RequireAdminForIntrospection`:
tester
    .execute_blocking("{ __schema { queryType { name } } }")
    .assert_request_error()
    .assert_error(ExpectedError::message("introspection requires admin"));
assert_eq!(server.document_cache().unwrap().stats().hits, 1);
```

## Keying by SHA-256 (persisted operations / APQ)

In addition to source-text lookups (`get`, `insert`, `peek`, `remove`),
`DocumentCache` supports caller-supplied 32-byte SHA-256 keys sharing the same
memory bounds and eviction policy:

- `DocumentCache::get_by_sha256(&[u8; 32])` and `peek_by_sha256(&[u8; 32])`
- `DocumentCache::insert_by_sha256([u8; 32], source_bytes, Arc<Document>)`
- `DocumentCache::remove_by_sha256(&[u8; 32])`
- `DocumentKey::from_sha256_hex(&str)` / `sha256::decode_hex(&str)` and
  `get_by_key` / `insert_by_key`

Persisted-operations and APQ extensions can obtain the server's cache via
`ServerBuilder::shared_document_cache` (or `Server::document_cache`) and serve
validated `Arc<ast::Document>`s directly from `wrap_parse` via
`ParseResult::validated`.
