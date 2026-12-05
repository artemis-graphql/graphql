//! What to generate: type mappings, which fields have resolvers, async
//! resolvers, derives and attributes, and the module layout.

use std::collections::{BTreeMap, BTreeSet};

/// The Rust type of a custom scalar (or a replacement for a built-in one),
/// and optionally its wire coercion.
///
/// The Rust type must implement `artemis_server::FromValue` (to read
/// arguments and parents) and `artemis_server::IntoValue` (to return it),
/// plus the derives of the generated types that contain it (by default
/// `Debug`, `Clone` and `PartialEq`). For a type from another crate, wrap
/// it in a newtype you can implement them for.
///
/// Those conversions are between the Rust type and the scalar's *internal*
/// value — what resolvers return and what parsed arguments contain. The
/// optional [`coercion`](ScalarType::coercion) converts between the
/// internal value and the wire format; the generated registration
/// registers it with `ServerBuilder::scalar_fn`. Without one, values pass
/// through unchanged (as for any custom scalar `artemis-server` has no
/// implementation for).
///
/// ```
/// use artemis_codegenerator::ScalarType;
///
/// // Epoch seconds in Rust, RFC 3339 strings on the wire.
/// let datetime = ScalarType::new("crate::DateTime")
///     .coercion("crate::datetime::serialize", "crate::datetime::parse");
/// // A JSON-like scalar: any value, passed through.
/// let json = ScalarType::new("artemis_server::Value");
/// # let _ = (datetime, json);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalarType {
    pub(crate) rust_type: String,
    pub(crate) coercion: Option<(String, String)>,
}

impl ScalarType {
    /// The scalar is the Rust type at path `rust_type` (for example
    /// `crate::DateTime`, `i64` or `artemis_server::Value`).
    pub fn new(rust_type: impl Into<String>) -> Self {
        Self {
            rust_type: rust_type.into(),
            coercion: None,
        }
    }

    /// Register the scalar's wire coercion: paths to two functions
    /// `fn(&Value) -> Result<Value, artemis_server::Error>`, `serialize`
    /// (internal value to wire value) and `parse` (client input to
    /// internal value), passed to `ServerBuilder::scalar_fn`.
    pub fn coercion(mut self, serialize: impl Into<String>, parse: impl Into<String>) -> Self {
        self.coercion = Some((serialize.into(), parse.into()));
        self
    }
}

/// How the generated items are arranged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layout {
    /// Every item in one module (the default).
    #[default]
    Flat,
    /// One submodule per kind — `scalars`, `enums`, `inputs`, `objects`,
    /// `abstracts` (interfaces and unions), `keys` (federation entity keys),
    /// `args` (resolver arguments) and `resolvers` (traits and
    /// registration) — all re-exported from the parent, so
    /// `schema::Product` and `schema::objects::Product` both work.
    Split,
}

/// A Rust-only field added to a generated object struct
/// ([`Config::extra_field`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtraField {
    pub(crate) type_name: String,
    pub(crate) key: String,
    pub(crate) rust_type: String,
}

/// How a field is resolved, when configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldMode {
    /// A synchronous trait method.
    Resolver,
    /// An async trait method.
    AsyncResolver,
    /// Served by the default property resolver even though it has
    /// arguments.
    Property,
}

/// Code generation options.
///
/// Every option names schema elements by GraphQL name; the generator
/// reports options that name something the schema does not have.
///
/// # Which fields get resolver methods
///
/// Each object type gets a struct of the fields served from the parent
/// value by the default property resolver, and a `{Type}Resolvers` trait
/// with a method for each field that needs code. The fields that need
/// code are the ones `artemis-server`'s `ResolverRequirements` requires by
/// default — root fields and fields with arguments (federation
/// `@external` fields never) — plus the fields named with
/// [`resolve`](Config::resolve) or [`resolve_async`](Config::resolve_async).
/// [`property`](Config::property) moves a field with arguments back to the
/// struct.
///
/// ```
/// use artemis_codegenerator::{Config, Layout, ScalarType};
///
/// let config = Config::new()
///     .scalar("DateTime", ScalarType::new("crate::DateTime"))
///     .map_type("Money", "crate::money::Money")
///     .resolve_async("Query.product")
///     .resolve("Product.price")
///     .entity_async("Product")
///     .extra_field("Product", "warehouseCode", "String")
///     .derives(["Debug", "Clone"])
///     .type_attribute("Product", "#[derive(Eq, Hash)]")
///     .layout(Layout::Split);
/// # let _ = config;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub(crate) scalars: BTreeMap<String, ScalarType>,
    pub(crate) type_map: BTreeMap<String, String>,
    pub(crate) renames: BTreeMap<String, String>,
    pub(crate) fields: BTreeMap<String, FieldMode>,
    pub(crate) async_entities: BTreeSet<String>,
    pub(crate) extra_fields: Vec<ExtraField>,
    pub(crate) derives: Vec<String>,
    pub(crate) enum_derives: Vec<String>,
    pub(crate) attributes: Vec<(String, String)>,
    pub(crate) layout: Layout,
    pub(crate) embed_sdl: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scalars: BTreeMap::new(),
            type_map: BTreeMap::new(),
            renames: BTreeMap::new(),
            fields: BTreeMap::new(),
            async_entities: BTreeSet::new(),
            extra_fields: Vec::new(),
            derives: ["Debug", "Clone", "PartialEq"].map(str::to_owned).to_vec(),
            enum_derives: ["Debug", "Clone", "Copy", "PartialEq", "Eq", "Hash"]
                .map(str::to_owned)
                .to_vec(),
            attributes: Vec::new(),
            layout: Layout::Flat,
            embed_sdl: true,
        }
    }
}

impl Config {
    /// The default configuration: built-in scalars as `i32`, `f64`,
    /// `String` and `bool`, derives `Debug, Clone, PartialEq` (enums also
    /// `Copy, Eq, Hash`), a flat layout, and the SDL embedded in the
    /// generated registration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Map scalar `name` to a Rust type. Every custom scalar the schema
    /// uses needs one; built-in scalars can be remapped too (for example
    /// `Int` to `i64`), but without a coercion.
    pub fn scalar(mut self, name: impl Into<String>, scalar: ScalarType) -> Self {
        self.scalars.insert(name.into(), scalar);
        self
    }

    /// Use an existing Rust type for GraphQL type `graphql_type` (an
    /// object, interface, union, enum or input object) instead of
    /// generating one — DGS codegen's `typeMapping`. The type must
    /// implement `artemis_server::IntoValue` where it is returned and
    /// `artemis_server::FromValue` where it is read (arguments, and parents
    /// of resolver methods); for an object returned through an interface
    /// or union, the generated enum adds `__typename`.
    pub fn map_type(
        mut self,
        graphql_type: impl Into<String>,
        rust_type: impl Into<String>,
    ) -> Self {
        self.type_map.insert(graphql_type.into(), rust_type.into());
        self
    }

    /// Name the Rust type generated for `graphql_type` `rust_name` instead
    /// of its `PascalCase` GraphQL name (for example to resolve a name
    /// collision differently from the default numeric suffix).
    pub fn rename_type(
        mut self,
        graphql_type: impl Into<String>,
        rust_name: impl Into<String>,
    ) -> Self {
        self.renames.insert(graphql_type.into(), rust_name.into());
        self
    }

    /// Give field `coordinate` (`"Type.field"`, or `"Type.*"` for every
    /// field of the type) a synchronous resolver method instead of a struct
    /// field.
    pub fn resolve(mut self, coordinate: impl Into<String>) -> Self {
        self.fields.insert(coordinate.into(), FieldMode::Resolver);
        self
    }

    /// Like [`resolve`](Config::resolve), with an async resolver method
    /// (`fn(..) -> impl Future<Output = Result<T, Error>> + Send +
    /// 'static`). Also makes a field that has a method anyway (a root
    /// field, a field with arguments) async.
    pub fn resolve_async(mut self, coordinate: impl Into<String>) -> Self {
        self.fields
            .insert(coordinate.into(), FieldMode::AsyncResolver);
        self
    }

    /// Serve field `coordinate`, which has arguments, from the struct with
    /// the default property resolver (`ServerBuilder::default_resolver`)
    /// instead of a resolver method.
    pub fn property(mut self, coordinate: impl Into<String>) -> Self {
        self.fields.insert(coordinate.into(), FieldMode::Property);
        self
    }

    /// Make the reference resolver of entity `type_name` async.
    pub fn entity_async(mut self, type_name: impl Into<String>) -> Self {
        self.async_entities.insert(type_name.into());
        self
    }

    /// Add a Rust-only field to the struct of object type `type_name`: it
    /// is carried in the object's value under `key` (so a resolver method
    /// receiving the object as its parent can read it) but is not part of
    /// the schema, and clients cannot select it. The Rust field is `key`
    /// in `snake_case`. Use it for data that resolver methods need but the
    /// schema does not expose — a foreign key behind a resolved field, for
    /// example.
    pub fn extra_field(
        mut self,
        type_name: impl Into<String>,
        key: impl Into<String>,
        rust_type: impl Into<String>,
    ) -> Self {
        self.extra_fields.push(ExtraField {
            type_name: type_name.into(),
            key: key.into(),
            rust_type: rust_type.into(),
        });
        self
    }

    /// Replace the derives of generated structs and enums that carry data
    /// (objects, input objects, interfaces, unions, arguments and entity
    /// keys). Default: `Debug, Clone, PartialEq`.
    pub fn derives<I, S>(mut self, derives: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.derives = derives.into_iter().map(Into::into).collect();
        self
    }

    /// Replace the derives of generated GraphQL enums. Default: `Debug,
    /// Clone, Copy, PartialEq, Eq, Hash`.
    pub fn enum_derives<I, S>(mut self, derives: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.enum_derives = derives.into_iter().map(Into::into).collect();
        self
    }

    /// Add `attribute` (for example `#[derive(Hash)]` or
    /// `#[non_exhaustive]`) to the type generated for `graphql_type`, or
    /// to every generated type with `"*"`.
    pub fn type_attribute(
        mut self,
        graphql_type: impl Into<String>,
        attribute: impl Into<String>,
    ) -> Self {
        self.attributes
            .push((graphql_type.into(), attribute.into()));
        self
    }

    /// Choose the module layout (default [`Layout::Flat`]).
    pub fn layout(mut self, layout: Layout) -> Self {
        self.layout = layout;
        self
    }

    /// Whether the generated `register_schema` adds the SDL to the builder
    /// (default `true`: the files are embedded with `include_str!`, strings
    /// as literals). Turn it off to add the SDL yourself.
    pub fn embed_sdl(mut self, embed: bool) -> Self {
        self.embed_sdl = embed;
        self
    }

    /// The configured mode of `type_name.field`: an exact coordinate wins
    /// over `type_name.*`.
    pub(crate) fn field_mode(&self, type_name: &str, field: &str) -> Option<FieldMode> {
        self.fields
            .get(&format!("{type_name}.{field}"))
            .or_else(|| self.fields.get(&format!("{type_name}.*")))
            .copied()
    }

    /// Attributes for `graphql_type` (its own, then `"*"`).
    pub(crate) fn attributes_for<'a>(
        &'a self,
        graphql_type: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.attributes
            .iter()
            .filter(move |(t, _)| t == graphql_type || t == "*")
            .map(|(_, a)| a.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = Config::new();
        assert_eq!(c.derives, ["Debug", "Clone", "PartialEq"]);
        assert!(c.enum_derives.contains(&"Copy".to_owned()));
        assert_eq!(c.layout, Layout::Flat);
        assert!(c.embed_sdl);
        assert!(c.scalars.is_empty() && c.type_map.is_empty());
    }

    #[test]
    fn field_modes_exact_coordinate_wins_over_wildcard() {
        let c = Config::new()
            .resolve("Product.*")
            .resolve_async("Product.warehouse")
            .property("Product.tags");
        assert_eq!(c.field_mode("Product", "name"), Some(FieldMode::Resolver));
        assert_eq!(
            c.field_mode("Product", "warehouse"),
            Some(FieldMode::AsyncResolver)
        );
        assert_eq!(c.field_mode("Product", "tags"), Some(FieldMode::Property));
        assert_eq!(c.field_mode("Warehouse", "code"), None);
    }

    #[test]
    fn later_settings_replace_earlier_ones() {
        let c = Config::new()
            .resolve("A.b")
            .resolve_async("A.b")
            .scalar("D", ScalarType::new("i64"))
            .scalar("D", ScalarType::new("u64").coercion("s", "p"))
            .derives(["Debug"]);
        assert_eq!(c.field_mode("A", "b"), Some(FieldMode::AsyncResolver));
        assert_eq!(
            c.scalars["D"],
            ScalarType {
                rust_type: "u64".into(),
                coercion: Some(("s".into(), "p".into()))
            }
        );
        assert_eq!(c.derives, ["Debug"]);
    }

    #[test]
    fn attributes_for_type_and_wildcard() {
        let c = Config::new()
            .type_attribute("*", "#[non_exhaustive]")
            .type_attribute("A", "#[derive(Hash)]")
            .type_attribute("B", "#[derive(Eq)]");
        assert_eq!(
            c.attributes_for("A").collect::<Vec<_>>(),
            ["#[non_exhaustive]", "#[derive(Hash)]"]
        );
    }
}
