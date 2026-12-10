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
/// registers it with `ServerBuilder::scalar`. Without one, values pass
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
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator, ScalarType};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "scalar Url type Query { home: Url! }")
    ///     .config(Config::new().scalar("Url", ScalarType::new("String")))
    ///     .render()?;
    /// assert!(code.contains("pub type Url = String;"));
    /// assert!(code.contains("fn home(&self, ctx: &Ctx<'_>) -> Result<Url, Error>;"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn new(rust_type: impl Into<String>) -> Self {
        Self {
            rust_type: rust_type.into(),
            coercion: None,
        }
    }

    /// Register the scalar's wire coercion: paths to two functions
    /// `fn(&Value) -> Result<Value, artemis_server::Error>`, `serialize`
    /// (internal value to wire value) and `parse` (client input to
    /// internal value), passed to `ServerBuilder::scalar`.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator, ScalarType};
    ///
    /// let datetime = ScalarType::new("crate::DateTime")
    ///     .coercion("crate::datetime::serialize", "crate::datetime::parse");
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "scalar DateTime type Query { now: DateTime! }")
    ///     .config(Config::new().scalar("DateTime", datetime))
    ///     .render()?;
    /// assert!(code.contains(
    ///     r#".scalar("DateTime", crate::datetime::serialize, crate::datetime::parse)"#
    /// ));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn coercion(mut self, serialize: impl Into<String>, parse: impl Into<String>) -> Self {
        self.coercion = Some((serialize.into(), parse.into()));
        self
    }
}

/// How the generated items are arranged.
///
/// ```
/// use artemis_codegenerator::{Config, Generator, Layout};
///
/// let code = Generator::new()
///     .schema_str("s.graphql", "type Query { book: Book } type Book { id: ID! }")
///     .config(Config::new().layout(Layout::Split))
///     .render()?;
/// assert!(code.contains("pub use self::objects::*;"));
/// assert!(code.contains("pub mod objects {"));
/// # Ok::<(), artemis_codegenerator::CodegenError>(())
/// ```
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
    pub(crate) name: String,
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
    /// A list-stream resolver: a synchronous trait method returning a
    /// stream of the list's items.
    ListStream,
    /// A list-stream resolver set up by an async trait method.
    AsyncListStream,
}

impl FieldMode {
    /// The option that sets it.
    pub(crate) const fn option(self) -> &'static str {
        match self {
            Self::Resolver => "resolver",
            Self::AsyncResolver => "resolver_async",
            Self::Property => "property",
            Self::ListStream => "list_stream",
            Self::AsyncListStream => "list_stream_async",
        }
    }

    /// A list-stream resolver.
    pub(crate) const fn is_stream(self) -> bool {
        matches!(self, Self::ListStream | Self::AsyncListStream)
    }
}

/// The per-event step of a subscription field
/// ([`Config::subscription_event`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventStep {
    /// The Rust type of the source events.
    pub(crate) rust_type: String,
    /// An async event method.
    pub(crate) is_async: bool,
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
/// code are the ones `artemis-server`'s `Requirements` requires by
/// default — root fields and fields with arguments (federation
/// `@external` fields never) — plus the fields named with
/// [`resolver`](Config::resolver) or [`resolver_async`](Config::resolver_async).
/// [`property`](Config::property) moves a field with arguments back to the
/// struct.
///
/// ```
/// use artemis_codegenerator::{Config, Layout, ScalarType};
///
/// let config = Config::new()
///     .scalar("DateTime", ScalarType::new("crate::DateTime"))
///     .map_type("Money", "crate::money::Money")
///     .resolver_async("Query.product")
///     .resolver("Product.price")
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
    pub(crate) mapped_types: BTreeMap<String, String>,
    pub(crate) field_types: BTreeMap<String, String>,
    pub(crate) arg_types: BTreeMap<String, BTreeMap<String, String>>,
    pub(crate) renamed_types: BTreeMap<String, String>,
    pub(crate) field_modes: BTreeMap<String, FieldMode>,
    pub(crate) async_entities: BTreeSet<String>,
    pub(crate) subscription_events: BTreeMap<String, EventStep>,
    pub(crate) extra_fields: Vec<ExtraField>,
    pub(crate) derives: Vec<String>,
    pub(crate) enum_derives: Vec<String>,
    pub(crate) type_attributes: Vec<(String, String)>,
    pub(crate) layout: Layout,
    pub(crate) embed_sdl: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scalars: BTreeMap::new(),
            mapped_types: BTreeMap::new(),
            field_types: BTreeMap::new(),
            arg_types: BTreeMap::new(),
            renamed_types: BTreeMap::new(),
            field_modes: BTreeMap::new(),
            async_entities: BTreeSet::new(),
            subscription_events: BTreeMap::new(),
            extra_fields: Vec::new(),
            derives: ["Debug", "Clone", "PartialEq"].map(str::to_owned).to_vec(),
            enum_derives: ["Debug", "Clone", "Copy", "PartialEq", "Eq", "Hash"]
                .map(str::to_owned)
                .to_vec(),
            type_attributes: Vec::new(),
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
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { book: Book } type Book { id: ID! }")
    ///     .config(Config::new())
    ///     .render()?;
    /// assert!(code.contains("#[derive(Debug, Clone, PartialEq)]\n    pub struct Book {"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Map scalar `type_name` to a Rust type. Every custom scalar the schema
    /// uses needs one; built-in scalars can be remapped too (for example
    /// `ID` to `artemis_server::Id`, or `Int` to `i64`), but without a
    /// coercion.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator, ScalarType};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "scalar JSON type Query { config: JSON }")
    ///     .config(Config::new().scalar("JSON", ScalarType::new("artemis_server::Value")))
    ///     .render()?;
    /// assert!(code.contains("pub type Json = artemis_server::Value;"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn scalar(mut self, type_name: impl Into<String>, scalar: ScalarType) -> Self {
        self.scalars.insert(type_name.into(), scalar);
        self
    }

    /// Use an existing Rust type for GraphQL type `type_name` (an
    /// object, interface, union, enum or input object) instead of
    /// generating one — DGS codegen's `typeMapping`.
    ///
    /// Mapped object types implement `artemis_server::TypedObject` and
    /// `artemis_server::IntoValue` (for example with `#[derive(SimpleObject)]`),
    /// and field resolver methods on them receive `parent: &T` via the
    /// zero-copy typed-parent fast path (`Ctx::parent::<T>()`). Mapped
    /// input objects implement `artemis_server::FromValue`, and mapped enums
    /// implement `FromValue` and `IntoValue`.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { me: User } type User { id: ID! name: String! }")
    ///     .config(Config::new().map_type("User", "crate::accounts::User").resolver("User.name"))
    ///     .render()?;
    /// assert!(code.contains("pub type User = crate::accounts::User;"));
    /// assert!(!code.contains("pub struct User"));
    /// assert!(code.contains("fn name(&self, ctx: &Ctx<'_>, parent: &User) -> Result<String, Error>;"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn map_type(mut self, type_name: impl Into<String>, rust_type: impl Into<String>) -> Self {
        self.mapped_types.insert(type_name.into(), rust_type.into());
        self
    }

    /// Override the base Rust type of one field `coordinate` (`"Type.field"`),
    /// preserving the SDL's nullability (`Option`) and list (`Vec`) wrappers.
    ///
    /// Applies to object struct fields, resolver return types (or item types
    /// for [`list_stream`](Config::list_stream)), entity `@key` fields, and
    /// input-object fields. Use it to pick a specific integer type (one of
    /// `i32`, `i64`, `u32`, `u64`, `usize`) for an `Int` field, or
    /// `artemis_server::Id` for an `ID` field, without changing the scalar
    /// mapping schema-wide.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { count: Int! } input Filter { limit: Int }")
    ///     .config(
    ///         Config::new()
    ///             .field_type("Query.count", "usize")
    ///             .field_type("Filter.limit", "usize"),
    ///     )
    ///     .render()?;
    /// assert!(code.contains("fn count(&self, ctx: &Ctx<'_>) -> Result<usize, Error>;"));
    /// assert!(code.contains("pub limit: Option<usize>,"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn field_type(
        mut self,
        coordinate: impl Into<String>,
        rust_type: impl Into<String>,
    ) -> Self {
        self.field_types.insert(coordinate.into(), rust_type.into());
        self
    }

    /// Override the base Rust type of argument `arg` on field `coordinate`
    /// (`"Type.field"`), preserving the SDL's nullability (`Option`) and list
    /// (`Vec`) wrappers.
    ///
    /// Use it to pick a specific integer type (for example `usize` for a
    /// pagination limit or `i64` for a quantity) or `artemis_server::Id` for
    /// an `ID` argument.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { products(first: Int = 10): [String!]! }")
    ///     .config(Config::new().arg_type("Query.products", "first", "usize"))
    ///     .render()?;
    /// assert!(code.contains("pub first: Option<usize>,"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn arg_type(
        mut self,
        coordinate: impl Into<String>,
        arg: impl Into<String>,
        rust_type: impl Into<String>,
    ) -> Self {
        self.arg_types
            .entry(coordinate.into())
            .or_default()
            .insert(arg.into(), rust_type.into());
        self
    }

    /// Name the Rust type generated for `type_name` `rust_name` instead
    /// of its `PascalCase` GraphQL name (for example to resolve a name
    /// collision differently from the default numeric suffix).
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { me: User } type User { id: ID! }")
    ///     .config(Config::new().rename_type("User", "Account"))
    ///     .render()?;
    /// assert!(code.contains("pub struct Account {"));
    /// assert!(code.contains("-> Result<Option<Account>, Error>;"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn rename_type(
        mut self,
        type_name: impl Into<String>,
        rust_name: impl Into<String>,
    ) -> Self {
        self.renamed_types
            .insert(type_name.into(), rust_name.into());
        self
    }

    /// Give field `coordinate` (`"Type.field"`, or `"Type.*"` for every
    /// field of the type) a synchronous resolver method instead of a struct
    /// field.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { me: User } type User { id: ID! name: String! }")
    ///     .config(Config::new().resolver("User.name"))
    ///     .render()?;
    /// assert!(code.contains("fn name(&self, ctx: &Ctx<'_>, parent: &User) -> Result<String, Error>;"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn resolver(mut self, coordinate: impl Into<String>) -> Self {
        self.field_modes
            .insert(coordinate.into(), FieldMode::Resolver);
        self
    }

    /// Like [`resolver`](Config::resolver), with an async resolver method
    /// (see the crate docs). Every async field resolver — both root fields
    /// and non-root object fields receiving `parent: &T` — returns
    /// `impl Future<Output = Result<T, Error>> + Send` and is implemented as
    /// plain `async fn`, borrowing `&self`, `&Ctx<'_>`, and `&Parent` across
    /// `.await`. Also makes a field that has a method anyway (a root field, a
    /// field with arguments) async.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { me: User } type User { id: ID! }")
    ///     .config(Config::new().resolver_async("Query.me"))
    ///     .render()?;
    /// assert!(code.contains(
    ///     "fn me(&self, ctx: &Ctx<'_>) -> impl Future<Output = Result<Option<User>, Error>> + Send;"
    /// ));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn resolver_async(mut self, coordinate: impl Into<String>) -> Self {
        self.field_modes
            .insert(coordinate.into(), FieldMode::AsyncResolver);
        self
    }

    /// Serve field `coordinate`, which has arguments, from the struct with
    /// the default property resolver (`ServerBuilder::property_field`)
    /// instead of a resolver method.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { me: User } type User { avatar(size: Int): String }")
    ///     .config(Config::new().property("User.avatar"))
    ///     .render()?;
    /// assert!(code.contains("pub avatar: Option<String>,"));
    /// assert!(code.contains(r#".property_field("User", "avatar")"#));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn property(mut self, coordinate: impl Into<String>) -> Self {
        self.field_modes
            .insert(coordinate.into(), FieldMode::Property);
        self
    }

    /// Make list field `coordinate` (`"Type.field"`) a list-stream field:
    /// its trait method returns an unboxed stream of the list's items
    /// (`impl Stream<Item: StreamItem<Item>> + Send + use<Self>`, accepting
    /// either infallible `Item` values or `Result<Item, E>` items) instead of
    /// the whole list, registered with `ServerBuilder::resolver`. With
    /// `@stream` (incremental delivery) the first `initialCount` items go in
    /// the initial result and every later item in its own payload as the
    /// stream produces it; everywhere else the stream is collected into the
    /// list. An `Err` item ends the list with that field error. The field must
    /// be a list of an object type other than the subscription root (a
    /// generator error otherwise, at the field's position in the SDL);
    /// `"Type.*"` is not accepted.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { numbers(to: Int!): [Int!]! }")
    ///     .config(Config::new().list_stream("Query.numbers"))
    ///     .render()?;
    /// assert!(code.contains(
    ///     "-> Result<impl Stream<Item: StreamItem<i32>> + Send + use<Self>, Error>;"
    /// ));
    /// assert!(code.contains(r#".resolver("Query", "numbers", "#));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn list_stream(mut self, coordinate: impl Into<String>) -> Self {
        self.field_modes
            .insert(coordinate.into(), FieldMode::ListStream);
        self
    }

    /// Like [`list_stream`](Config::list_stream), with an async trait
    /// method setting the stream up (returning
    /// `impl Future<Output = Result<impl Stream<Item: StreamItem<Item>> + Send + use<Self>, Error>> + Send`,
    /// implemented as `async fn`), registered with
    /// `ServerBuilder::list_stream_impl`.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { me: User } type User { posts: [String] }")
    ///     .config(Config::new().list_stream_async("User.posts"))
    ///     .render()?;
    /// assert!(code.contains(
    ///     "-> impl Future<Output = Result<impl Stream<Item: StreamItem<Option<String>>> + Send + use<Self>, Error>> + Send;"
    /// ));
    /// assert!(code.contains(r#".list_stream_impl("User", "posts", "#));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn list_stream_async(mut self, coordinate: impl Into<String>) -> Self {
        self.field_modes
            .insert(coordinate.into(), FieldMode::AsyncListStream);
        self
    }

    /// Give subscription field `coordinate` (`Subscription.field`) a
    /// per-event step: its subscribe method returns a stream of
    /// `event_type` (any Rust type with `FromValue` and `IntoValue`, such
    /// as a generated struct or one mapped with [`map_type`](Config::map_type)),
    /// and a second method, `{field}_event`, maps each event to the
    /// field's value with the field's arguments and the event's own
    /// dataloaders (registered with `ServerBuilder::subscription_event`).
    /// Without it the stream's items are the field's values.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str(
    ///         "s.graphql",
    ///         "type Query { a: Int } type Subscription { greeting(upper: Boolean): String! }",
    ///     )
    ///     .config(Config::new().subscription_event("Subscription.greeting", "crate::Name"))
    ///     .render()?;
    /// assert!(code.contains(
    ///     "-> Result<impl Stream<Item: StreamItem<crate::Name>> + Send + use<Self>, Error>;"
    /// ));
    /// assert!(code.contains("fn greeting_event("));
    /// assert!(code.contains(".subscription_event(\"greeting\", "));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn subscription_event(
        mut self,
        coordinate: impl Into<String>,
        event_type: impl Into<String>,
    ) -> Self {
        self.subscription_events.insert(
            coordinate.into(),
            EventStep {
                rust_type: event_type.into(),
                is_async: false,
            },
        );
        self
    }

    /// Like [`subscription_event`](Config::subscription_event), with an
    /// async event method (implemented as `async fn`, registered with
    /// `ServerBuilder::subscription_event_impl`).
    pub fn subscription_event_async(
        mut self,
        coordinate: impl Into<String>,
        event_type: impl Into<String>,
    ) -> Self {
        self.subscription_events.insert(
            coordinate.into(),
            EventStep {
                rust_type: event_type.into(),
                is_async: true,
            },
        );
        self
    }

    /// Make the reference resolver of entity `type_name` async (implemented as
    /// `async fn`, registered with `ServerBuilder::entity_impl`).
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", r#"type Query { a: Int } type User @key(fields: "id") { id: ID! }"#)
    ///     .config(Config::new().entity_async("User"))
    ///     .render()?;
    /// assert!(code.contains(
    ///     "key: UserKey,\n        ) -> impl Future<Output = Result<Option<User>, Error>> + Send;"
    /// ));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn entity_async(mut self, type_name: impl Into<String>) -> Self {
        self.async_entities.insert(type_name.into());
        self
    }

    /// Add a Rust-only field to the struct of object type `type_name`: it
    /// is carried on the generated `TypedObject` struct (so resolver methods
    /// receiving `parent: &Type` can read it directly) without being part of
    /// the schema or visible in `TypedObject::field` / GraphQL responses. The
    /// Rust field is `name` in `snake_case`. Use it for data that resolver
    /// methods need but the schema does not expose — a foreign key behind a
    /// resolved field, for example. Adding the same `name` to a type again
    /// replaces its Rust type, as every other option replaces an earlier
    /// setting.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { book: Book } type Book { author: Author! } type Author { name: String! }")
    ///     .config(Config::new().resolver("Book.author").extra_field("Book", "authorId", "String"))
    ///     .render()?;
    /// assert!(code.contains("pub author_id: String,"));
    /// assert!(code.contains("fn author(&self, ctx: &Ctx<'_>, parent: &Book) -> Result<Author, Error>;"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn extra_field(
        mut self,
        type_name: impl Into<String>,
        name: impl Into<String>,
        rust_type: impl Into<String>,
    ) -> Self {
        let field = ExtraField {
            type_name: type_name.into(),
            name: name.into(),
            rust_type: rust_type.into(),
        };
        match self
            .extra_fields
            .iter_mut()
            .find(|e| e.type_name == field.type_name && e.name == field.name)
        {
            Some(existing) => *existing = field,
            None => self.extra_fields.push(field),
        }
        self
    }

    /// Replace the derives of generated structs and enums that carry data
    /// (objects, input objects, interfaces, unions, arguments and entity
    /// keys). Default: `Debug, Clone, PartialEq`.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { book: Book } type Book { id: ID! }")
    ///     .config(Config::new().derives(["Debug", "Clone", "PartialEq", "Eq", "Hash"]))
    ///     .render()?;
    /// assert!(code.contains("#[derive(Debug, Clone, PartialEq, Eq, Hash)]\n    pub struct Book {"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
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
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { kind: Kind } enum Kind { A B }")
    ///     .config(Config::new().enum_derives(["Debug", "Clone", "Copy", "PartialEq", "Eq", "PartialOrd", "Ord"]))
    ///     .render()?;
    /// assert!(code.contains("#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]\n    pub enum Kind {"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn enum_derives<I, S>(mut self, derives: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.enum_derives = derives.into_iter().map(Into::into).collect();
        self
    }

    /// Add `attribute` (for example `#[derive(Hash)]` or
    /// `#[non_exhaustive]`) to the type generated for `type_name`, or
    /// to every generated type with `"*"`. Naming a type that has no
    /// generated struct or enum (a scalar, a mapped type, a root type whose
    /// fields are all resolver methods) is an error.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { book: Book } type Book { id: ID! }")
    ///     .config(Config::new().type_attribute("Book", "#[non_exhaustive]"))
    ///     .render()?;
    /// assert!(code.contains("#[non_exhaustive]\n    pub struct Book {"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn type_attribute(
        mut self,
        type_name: impl Into<String>,
        attribute: impl Into<String>,
    ) -> Self {
        self.type_attributes
            .push((type_name.into(), attribute.into()));
        self
    }

    /// Choose the module layout (default [`Layout::Flat`]).
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Layout};
    ///
    /// let config = Config::new().layout(Layout::Split);
    /// # let _ = config;
    /// ```
    pub fn layout(mut self, layout: Layout) -> Self {
        self.layout = layout;
        self
    }

    /// Whether the generated `register_schema` adds the SDL to the builder
    /// (default `true`: the files are embedded with `include_str!`, strings
    /// as literals). Turn it off to add the SDL yourself.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator};
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { a: Int }")
    ///     .config(Config::new().embed_sdl(false))
    ///     .render()?;
    /// assert!(!code.contains("sdl_named"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn embed_sdl(mut self, embed: bool) -> Self {
        self.embed_sdl = embed;
        self
    }

    /// The configured mode of `type_name.field`: an exact coordinate wins
    /// over `type_name.*`.
    pub(crate) fn field_mode_with_buf(
        &self,
        type_name: &str,
        field: &str,
        buf: &mut String,
    ) -> Option<FieldMode> {
        if self.field_modes.is_empty() {
            return None; // no coordinates to build
        }
        buf.clear();
        buf.push_str(type_name);
        buf.push('.');
        buf.push_str(field);
        if let Some(&mode) = self.field_modes.get(buf.as_str()) {
            return Some(mode);
        }
        buf.truncate(type_name.len() + 1);
        buf.push('*');
        self.field_modes.get(buf.as_str()).copied()
    }
}
