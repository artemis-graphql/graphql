# artemis-macros

Proc macros for `artemis-server`: `#[resolvers]` and friends register
functions with typed arguments, and the `InputObject`, `Enum` and `Scalar`
derives implement the value conversions. Given the schema path, they check
names and types against the SDL at compile time. Use them through
`artemis-server`'s `macros` feature.

Part of [Artemis](https://github.com/artemis-graphql/graphql), a Rust GraphQL
stack for federation subgraphs. The crate documentation has the API and a
tested example; the repository's `docs/` directory has the guides.

Artemis is unreleased: this crate has not been published, and its API can
still change.
