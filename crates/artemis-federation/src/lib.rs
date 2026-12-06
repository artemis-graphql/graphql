//! Apollo Federation v2 subgraph support for Artemis (the `federation-jvm`
//! analog).
//!
//! Given a subgraph's SDL, `artemis-federation`:
//!
//! - resolves [`@link`](link) applications: the federation version, imports,
//!   renames (`{ name: "@key", as: "@primaryKey" }`) and namespaces
//!   (`@federation__shareable`, `@link(as: "fed")`); a schema without a
//!   federation `@link` is treated as a federation v1 subgraph;
//! - adds the federation directive and scalar definitions of the linked
//!   version ([`spec`]), plus `_Any`, `_Service`, `_Entity` (only when there
//!   are resolvable entities — `@key(resolvable: false)` types are excluded),
//!   `Query._service`, and `Query._entities` ([`transform`]);
//! - validates `@key`, `@requires` and `@provides` field sets against the
//!   schema ([`FieldSet`]), unknown directives, and `@composeDirective`;
//! - routes `_entities` representations by `__typename` to per-type
//!   [`EntityResolver`]s, one batch per type, returning results in
//!   representation order with per-representation errors.
//!
//! The result is a plain [`artemis_core::Schema`], executed with
//! [`artemis_core::execute`]. Composition and query planning are the
//! router's job and out of scope.
//!
//! See [`SubgraphBuilder`] for an example.

pub mod entity;
pub mod error;
pub mod field_set;
pub mod link;
pub mod spec;
pub mod subgraph;
pub mod transform;
mod validate;

pub use entity::{
    AnyCoercer, BatchFnEntityResolver, EntityBatchResult, EntityContext, EntityResolver,
    EntityResolverRegistry, FnEntityResolver, Representation, RepresentationEntityResolver,
    coerce_any,
};
pub use error::{Diagnostic, ErrorCode, FederationError};
pub use field_set::{FieldSet, FieldSetSelection, FieldSetUsage};
pub use link::{Link, LinkImport, LinkPurpose, LinkUrl, Links, Version};
pub use spec::{FederationDirective, FederationSpec, FederationType};
pub use subgraph::{Subgraph, SubgraphBuilder};
pub use transform::{
    EntityKey, EntityKind, EntityType, SubgraphMetadata, TransformedSubgraph, transform,
    transform_sdl,
};
