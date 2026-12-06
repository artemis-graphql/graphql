# artemis-server

The schema-first framework: load SDL, register resolvers, entities, scalars,
directives, dataloaders and error mappers against it, and get every mistake
reported when the server is built. It is the DGS / Spring GraphQL analog,
and knows nothing about HTTP or any async runtime.

Part of [Artemis](https://github.com/artemis-graphql/graphql), a Rust GraphQL
stack for federation subgraphs. The crate documentation has the API and a
tested example; the repository's `docs/` directory has the guides.

Artemis is unreleased: this crate has not been published, and its API can
still change.
