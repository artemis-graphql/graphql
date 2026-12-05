//! Schema directive wiring (the graphql-java `SchemaDirectiveWiring`
//! analog).
//!
//! A [`DirectiveWiring`] registered for `@name` is called once at build time
//! for every object field the directive applies to — fields carrying
//! `@name` directly (`FIELD_DEFINITION`) and every field of an object type
//! carrying it (`OBJECT`) — and returns the resolver to use for that field,
//! usually the given one wrapped (see [`crate::MapResult`]). Fields without
//! a registered resolver are handed a [`crate::PropertyResolver`].
//!
//! Field-level applications wrap first, so an object-level wiring (an
//! authorisation check, say) runs outside a field-level one.

use std::sync::Arc;

use artemis_core::{AppliedDirective, FieldDef, FieldResolver, Schema, Value};

/// Where a directive was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectiveLocation {
    /// On the field definition itself.
    FieldDefinition,
    /// On the object type that owns the field.
    Object,
}

/// One field a directive applies to, passed to [`DirectiveWiring`].
#[derive(Clone, Copy)]
pub struct DirectiveSite<'a> {
    /// The executable schema.
    pub schema: &'a Schema,
    /// The object type owning the field.
    pub type_name: &'a str,
    /// The field.
    pub field: &'a FieldDef,
    /// The directive application (name and arguments as written).
    pub directive: &'a AppliedDirective,
    /// Whether the directive is on the field or on its type.
    pub location: DirectiveLocation,
}

impl<'a> DirectiveSite<'a> {
    /// An argument of the directive application, as written in the SDL
    /// (directive defaults are not applied).
    pub fn arg(&self, name: &str) -> Option<&'a Value> {
        self.directive.arguments.get(name)
    }

    /// `Type.field`.
    pub fn coordinate(&self) -> String {
        format!("{}.{}", self.type_name, self.field.name)
    }
}

/// Wires a schema directive into the resolvers of the fields it applies to.
///
/// Return `Err(message)` to reject a site (bad arguments, unsupported
/// field type); the server then fails to build with a
/// `DIRECTIVE_WIRING_FAILED` diagnostic per rejected site.
///
/// Closures `Fn(&DirectiveSite, Arc<dyn FieldResolver>) -> Result<Arc<dyn
/// FieldResolver>, String>` implement this trait.
pub trait DirectiveWiring: Send + Sync + 'static {
    /// The resolver for `site`, given the one it would otherwise use.
    fn wire_field(
        &self,
        site: &DirectiveSite<'_>,
        resolver: Arc<dyn FieldResolver>,
    ) -> Result<Arc<dyn FieldResolver>, String>;
}

impl<F> DirectiveWiring for F
where
    F: Fn(&DirectiveSite<'_>, Arc<dyn FieldResolver>) -> Result<Arc<dyn FieldResolver>, String>
        + Send
        + Sync
        + 'static,
{
    fn wire_field(
        &self,
        site: &DirectiveSite<'_>,
        resolver: Arc<dyn FieldResolver>,
    ) -> Result<Arc<dyn FieldResolver>, String> {
        self(site, resolver)
    }
}
