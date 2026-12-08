//! Code-first GraphQL schema construction for Artemis.
//!
//! Define GraphQL objects, inputs, enums, unions, interfaces, custom scalars,
//! federation entities, subscriptions, and resolvers in Rust, then register
//! them into [`artemis_server::ServerBuilder`] — standalone or combined with
//! `.graphql` SDL files and `artemis-schema-first` in a hybrid subgraph.
//!
//! Every macro expands strictly to implementations of this crate's public
//! runtime traits ([`GraphQLType`], [`OutputType`], [`InputType`],
//! [`ObjectType`], [`ComplexObject`], [`ObjectExtension`],
//! [`SubscriptionType`]) and [`artemis_server::ServerBuilder`] calls.
//! Built-in scalar conversions (including [`Id`], re-exported from
//! `artemis-server`) follow
//! [`artemis_server`'s built-in scalar mapping](artemis_server#built-in-scalar-mapping).

mod ast_util;
mod registry;
mod schema;
mod types;

pub use artemis_server::{Id, LocalContext, LocalContextUpdate, WithLocal};
pub use ast_util::{
    DirectiveMeta, FederationVersion, TypeRef, ast_string, parse_const_value, value_to_ast,
};
pub use registry::{
    EnumMeta, EnumValueMeta, FieldMeta, InputObjectMeta, InputValueMeta, InterfaceMeta,
    ObjectExtensionMeta, ObjectMeta, ScalarMeta, TypeRegistry, UnionMeta,
};
pub use schema::{CodeFirstSchema, CodeFirstSchemaBuilder};
pub use types::{
    ComplexObject, External, ExternalType, GraphQLType, InputType, ObjectExtension, ObjectType,
    OutputType, ResolverOutput, StreamItemOutput, SubscriptionType, input_type_ref,
    output_type_ref, register_input, register_output, register_resolver_output,
    resolver_output_type_ref,
};

/// Code-first proc macros (`#[object]`, `SimpleObject`, `InputObject`, `Enum`,
/// `Union`, `Interface`, `Scalar`). Enabled by the default `macros` feature.
#[cfg(feature = "macros")]
pub use artemis_code_first_macros::{
    Enum, InputObject, Interface, Scalar, SimpleObject, Union, object,
};

/// Re-exports used by macro expansions so callers do not need extra imports.
#[doc(hidden)]
pub mod __private {
    pub use artemis_parser;
    pub use artemis_server;
}
