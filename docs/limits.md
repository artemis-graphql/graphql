# Instrumentation and limits

## Default depth limit

Every `Server` and `ExecutionRequest` enforces a default selection-set depth
limit of `DEFAULT_MAX_DEPTH` (`50`) before execution, without installing any
`Instrumentation` — so an uninstrumented server keeps its zero-overhead
per-field fast path. The guard expands fragments iteratively, handles
fragment cycles, and runs across `execute`, `execute_document`, `subscribe`,
and `execute_incremental` (including when `ExecutionRequest::validate` is
`false`). A deeper operation is rejected as a normal GraphQL request error
before any resolvers run.

Configure or disable the built-in limit with `ServerBuilder::max_depth` (or
`ExecutionRequest::max_depth` in `artemis-core`):

```rust
use artemis_server::{DEFAULT_MAX_DEPTH, Server};
use artemis_test::{ExpectedError, Tester};

let server = Server::builder()
    .sdl("type Query { node: Node } type Node { child: Node name: String }")
    .query("node", |_| Ok(None::<String>))
    .max_depth(Some(3))
    .build()
    .unwrap();
assert_eq!(DEFAULT_MAX_DEPTH, 50);
let tester = Tester::new(server);

tester.execute_blocking("{ node { child { name } } }").assert_ok();
tester
    .execute_blocking("{ node { child { child { name } } } }")
    .assert_request_error()
    .assert_error(ExpectedError::message("Query depth 4 exceeds maximum allowed depth of 3."));
```

Pass `.max_depth(None)` to turn the built-in limit off (only do this for
trusted queries, since execution recurses with selection depth and deep
documents can overflow the thread stack).

## Depth and complexity instrumentations

For tighter per-server depth rules (such as ignoring introspection subtrees)
and static complexity limits, install `MaxDepthInstrumentation` and
`MaxComplexityInstrumentation`. When both the built-in `max_depth` and
`MaxDepthInstrumentation` are active, **both limits are enforced — the
stricter one wins** (without producing duplicate errors when validation
already rejected the query). To allow queries deeper than
`DEFAULT_MAX_DEPTH`, raise or disable `max_depth` in addition to setting
`MaxDepthInstrumentation`:

```rust
use artemis_core::{MaxComplexityInstrumentation, MaxDepthInstrumentation};
use artemis_server::Server;
use artemis_test::{ExpectedError, Tester};

let server = Server::builder()
    .sdl("type Query { node: Node } type Node { child: Node name: String items(first: Int): [Node!]! }")
    .query("node", |_| Ok(None::<String>))
    .resolver("Node", "items", |_| Ok(Vec::<String>::new()))
    .instrumentation(MaxDepthInstrumentation::new(3).ignore_introspection(true))
    .instrumentation(MaxComplexityInstrumentation::new(50).with_list_multiplier(10))
    .build()
    .unwrap();
let tester = Tester::new(server);

tester.execute_blocking("{ node { child { name } } }").assert_ok();
tester
    .execute_blocking("{ node { child { child { name } } } }")
    .assert_request_error()
    .assert_error(ExpectedError::message("Query depth 4 exceeds maximum allowed depth of 3."));
tester
    .execute_blocking("{ node { items { items { name } } } }")
    .assert_request_error()
    .assert_error(ExpectedError::containing("exceeds maximum allowed complexity of 50"));
```

Both instrumentations run in `on_validate_end`, before any resolver. They
expand fragments iteratively and guard against fragment cycles. Complexity is
measured statically. A list limit argument (`first`, `last`, `limit`) given as
a literal multiplies its children's cost. One given as a variable is charged
`with_variable_list_multiplier` (100 by default), so a client cannot get
around the limit by moving the page size into a variable.

## Transport limits

`artemis-axum` limits what reaches the server:

| Setting | Default | On excess |
|---|---|---|
| `GraphQL::body_limit` | `DEFAULT_BODY_LIMIT` (2 MiB) | `413` |
| `GraphQLWs::max_message_size` | the same | close `1009` |
| `GraphQLWs::max_operations` | 256 per connection | an `error` message for that operation |
| `GraphQLWs::connection_init_timeout` | 3 s | close `4408` |

Request bodies and variables are decoded by `artemis_core::json`, which
limits nesting to `json::DEFAULT_MAX_DEPTH` (128). A context hook
(`GraphQL::context`, `GraphQLWs::context`) can reject any request before it
executes, for example a query that is too long.

## Writing an instrumentation

`artemis_core::Instrumentation` has hooks for parse, validate, execute and
each field. Every hook has a no-op default. A server with no
instrumentation takes a fast path with no per-field overhead.
`on_execute_end` can add response extensions. Exactly one of
`on_execute_end` and `on_execute_cancelled` follows every
`on_execute_start`, so per-execution state can always be released. With
`@defer` and `@stream`, every initial result, deferred fragment and stream
batch is its own execution, with its own `ExecutionId`.

`FieldTimingInstrumentation::new(true)` records each field's duration and
adds the timings to `extensions.tracing.resolvers`:

```rust
use artemis_core::FieldTimingInstrumentation;
use artemis_server::{Server, Value};
use artemis_test::Tester;

let server = Server::builder()
    .sdl("type Query { a: Int }")
    .query("a", |_| Ok(1))
    .instrumentation(FieldTimingInstrumentation::new(true))
    .build()
    .unwrap();
let r = Tester::new(server).execute_blocking("{ a }");
let tracing = r.response().extensions.get("tracing").and_then(Value::as_object);
let resolvers = tracing.and_then(|t| t.get("resolvers"));
assert!(matches!(resolvers, Some(Value::List(l)) if l.len() == 1));
```

The same hook can block introspection, which has no switch of its own:
push an error from `on_validate_end` when the document selects `__schema`
or `__type`.
