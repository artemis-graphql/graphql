# Instrumentation and limits

## No limits by default

A `Server` with no instrumentation accepts any document that parses and
validates. The parser caps nesting at 256 levels per definition
(`ParseOptions::max_depth`). Execution recurses with the document, though,
so **a deep valid document can overflow the stack**. In a debug build,
about 120 levels overflow a 2 MiB thread. Install `MaxDepthInstrumentation`
on any server that takes untrusted queries:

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

Both limits run in `on_validate_end`, before any resolver. They expand
fragments and guard against fragment cycles. Complexity is measured
statically. A list limit argument (`first`, `last`, `limit`) given as a
literal multiplies its children's cost. One given as a variable is charged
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
