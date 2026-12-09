# artemis-code-first

Code-first GraphQL schema construction for Artemis. Define objects,
inputs, enums, unions, interfaces, custom scalars, federation entities,
subscriptions and resolvers in Rust, and register them into
`artemis-server`'s `ServerBuilder` — standalone or mixed with SDL files
and `artemis-schema-first` in a hybrid subgraph.

Like every layer of Artemis, the runtime API (`GraphQLType`, `OutputType`,
`InputType`, `TypeRegistry`, `CodeFirstSchema`) comes first: the proc
macros (`#[object]`, `SimpleObject`, `InputObject`, `Enum`, `Union`,
`Interface`, `Scalar`, enabled by the default `macros` feature) only
expand to calls against the public runtime API.

See the [code-first guide](../../docs/code-first.md) and
`examples/subgraph-code-first`.
