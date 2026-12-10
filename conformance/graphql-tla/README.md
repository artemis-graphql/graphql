# graphql-tla conformance adapter

An adapter that lets the [graphql-tla](https://github.com/JoviDeCroock/graphql-tla)
conformance kit drive `artemis-server`. The kit holds TLA+ references for
§2–§7 of the GraphQL specification (September 2026) and checks an
implementation's answers against them. Its protocol is newline-delimited
JSON on stdin and stdout, described in the kit's `docs/conformance.md` and
`docs/kit-areas.md`.

The crate is not published and nothing depends on it.

## Running the kit

The kit needs Node 22 or later. `0.1.0` is the version the adapter was
written against.

```bash
cargo build --release -p artemis-conformance-graphql-tla
ADAPTER="$PWD/target/release/artemis-graphql-tla-adapter"

npx --yes @0no-co/graphql-tla@0.1.0 run execution  --adapter "$ADAPTER"
npx --yes @0no-co/graphql-tla@0.1.0 run parse      --adapter "$ADAPTER"
npx --yes @0no-co/graphql-tla@0.1.0 run validate   --adapter "$ADAPTER"
npx --yes @0no-co/graphql-tla@0.1.0 run schema     --adapter "$ADAPTER"
npx --yes @0no-co/graphql-tla@0.1.0 run introspect --adapter "$ADAPTER"
```

Each command exits non-zero when a MUST fails. `--strict` also fails on
SHOULDs, and `--report FILE` writes every check with its counts and the
shortest failing case as JSON.

## How the adapter maps the protocol

- **Execution.** For each schema the adapter builds a `Server` from the SDL
  and registers one resolver on every field of every object type. The
  resolver finds its execution in the request data, reports `call`, and
  waits on a oneshot channel that the kit's `settle` completes. Objects are
  `Value::object` with a `__typename`, so abstract types resolve through
  Artemis's default type resolution.
- **Scheduling.** Everything runs on one thread, on a small executor in
  `src/main.rs`. Only a message from the kit can wake a task, so once no
  task is woken the engine is blocked on the kit and the adapter says
  `idle`.
- **Subscriptions.** A root subscription field gets a subscribe resolver
  whose stream the kit drives, and a `subscription_event` step that is the
  root `call` of each event. The kit's `fail` is an `Err` item of the source
  stream. The client cancels by closing the `ResponseStream`.
- **Parse.** `parse_executable`, `parse_type_system` or `parse`, by the
  grammar the kit names. Artemis has one type system grammar, so for
  `typeSystem` the adapter also refuses documents that hold an extension.
- **Schema, validate, introspect.** A `Server` built from the SDL with no
  resolvers and `Requirements::none()`. `validate` runs
  `artemis_core::validation::validate` on its schema.
- **Crashes.** A panic while answering a vector is reported as `error`,
  which the kit counts as a crash.

## Not covered

- **`parent-values`.** `artemis_server::Request` has no root value, so a
  root field's resolver can't be given the kit's initial value. The
  `parentValue` check is untested.
- **`deferred-items`.** A list's items come with the list's `settle`.
- **`error-propagation-off`, `fragment-arguments`.** Artemis has neither.
- **Lone surrogates.** Artemis's JSON parser refuses them, so the adapter
  answers those vectors with `unsupported` and they are not graded.
- **The `coerce` and `coordinate` areas.** Not implemented yet.
