//! Subgraph federation metadata extracted by [`crate::transform`]:
//! entity types, keys, `@link`s, and the resolved federation spec.

use artemis_core::OrderedMap;

use crate::field_set::FieldSet;
use crate::link::Links;
use crate::spec::FederationSpec;

/// Whether an entity is an object type or an interface (entity interfaces, federation v2.3+).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    /// An object type with `@key`.
    Object,
    /// An interface type with `@key`.
    Interface,
}

/// One `@key` of an entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityKey {
    /// The parsed `fields:` selection.
    pub fields: FieldSet,
    /// `resolvable:` (defaults to `true`).
    pub resolvable: bool,
}

/// An entity type: a type with at least one `@key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityType {
    /// Type name.
    pub name: String,
    /// Object or interface.
    pub kind: EntityKind,
    /// Keys in declaration order (definition first, then extensions).
    pub keys: Vec<EntityKey>,
    /// `true` if the type is an `@interfaceObject`.
    pub interface_object: bool,
}

impl EntityType {
    /// `true` if any key is resolvable, i.e. the router may send this
    /// subgraph representations of this type through `_entities`.
    pub fn is_resolvable(&self) -> bool {
        self.keys.iter().any(|k| k.resolvable)
    }
}

/// What the transform learned about the subgraph.
#[derive(Debug, Clone)]
pub struct SubgraphMetadata {
    /// Federation version and element names.
    pub spec: FederationSpec,
    /// Every `@link` in the schema.
    pub links: Links,
    /// Entity types by name, in declaration order.
    pub entities: OrderedMap<String, EntityType>,
    /// Name of the query root type.
    pub query_type: String,
}

impl SubgraphMetadata {
    /// The entity type named `name`.
    pub fn entity(&self, name: &str) -> Option<&EntityType> {
        self.entities.get(name)
    }

    /// Object entity types with a resolvable key: the members of `_Entity`.
    pub fn entity_union_members(&self) -> impl Iterator<Item = &EntityType> {
        self.entities
            .values()
            .filter(|e| e.kind == EntityKind::Object && e.is_resolvable())
    }

    /// `true` if the schema has `_Entity` and `Query._entities`.
    pub fn has_entity_union(&self) -> bool {
        self.entity_union_members().next().is_some()
    }

    /// `true` if representations with this `__typename` may be routed to
    /// an entity resolver (resolvable object entities and entity interfaces).
    pub fn is_routable(&self, name: &str) -> bool {
        self.entities
            .get(name)
            .is_some_and(EntityType::is_resolvable)
    }
}
