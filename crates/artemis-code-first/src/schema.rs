//! [`CodeFirstSchemaBuilder`] and [`CodeFirstSchema`]: assemble code-first
//! types, resolvers, and extensions into an [`artemis_parser::Document`] and
//! [`artemis_server::Registration`].

use artemis_parser::{self as ast, print_document};
use artemis_server::schema::{
    BuilderStep, FederationVersion, GraphQLType, ObjectExtension, ObjectType, SubscriptionType,
    TypeRegistry,
};
use artemis_server::{Registration, Server, ServerBuilder};

/// Builds a [`CodeFirstSchema`] from root objects, additional types, and
/// object extensions.
///
/// ```
/// use artemis_code_first::{
///     CodeFirstSchema, FieldMeta, ObjectMeta, TypeRef, TypeRegistry,
/// };
/// use artemis_server::Server;
/// use artemis_test::Tester;
///
/// let schema = CodeFirstSchema::builder()
///     .configure(|reg: &mut TypeRegistry| {
///         reg.register_object(
///             ObjectMeta::new("Query")
///                 .field(FieldMeta::new("hello", TypeRef::non_null(TypeRef::named("String")))),
///         );
///         reg.add_registration(|b: artemis_server::ServerBuilder| {
///             b.query("hello", |_ctx| Ok("world"))
///         });
///     })
///     .build();
///
/// let server = Server::builder().register(schema).build().unwrap();
/// Tester::new(server)
///     .execute_blocking("{ hello }")
///     .assert_ok()
///     .assert_data(r#"{"hello":"world"}"#);
/// ```
#[derive(Default)]
#[must_use]
pub struct CodeFirstSchemaBuilder {
    registry: TypeRegistry,
}

impl CodeFirstSchemaBuilder {
    /// Create an empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the root `Query` object type and register its fields and resolvers.
    pub fn query<Q: ObjectType>(mut self, query: Q) -> Self {
        self.registry.set_query_type(Q::type_name());
        query.register_resolvers(&mut self.registry);
        self
    }

    /// Set the root `Mutation` object type and register its fields and resolvers.
    pub fn mutation<M: ObjectType>(mut self, mutation: M) -> Self {
        self.registry.set_mutation_type(M::type_name());
        mutation.register_resolvers(&mut self.registry);
        self
    }

    /// Set the root `Subscription` object type and register its subscribe resolvers.
    pub fn subscription<S: SubscriptionType>(mut self, subscription: S) -> Self {
        self.registry.set_subscription_type(S::type_name());
        subscription.register_subscription(&mut self.registry);
        self
    }

    /// Register an additional [`GraphQLType`] not directly reachable from root
    /// fields (for example an interface implementor or entity-only type).
    pub fn register_type<T: GraphQLType>(mut self) -> Self {
        T::register(&mut self.registry);
        self
    }

    /// Register an additional [`ObjectType`] instance (for example a stateful
    /// object resolver or entity-only type).
    pub fn register_object<O: ObjectType>(mut self, object: O) -> Self {
        object.register_resolvers(&mut self.registry);
        self
    }

    /// Register an `extend type` extension ([`ObjectExtension`]), typically in
    /// a hybrid subgraph where the base type is defined in an SDL file or to
    /// attach computed fields and entity resolvers to a `SimpleObject` defined
    /// in another crate.
    pub fn extend_object<E: ObjectExtension>(mut self, extension: E) -> Self {
        extension.register_extension(&mut self.registry);
        self
    }

    /// Mark `T` as externally defined (for example in a `.graphql` SDL file in
    /// a hybrid subgraph) so referencing `T` from code-first fields or
    /// arguments uses its GraphQL type name without emitting a duplicate type
    /// definition.
    pub fn external_type<T: GraphQLType>(mut self) -> Self {
        let name = T::type_name();
        let _ = self.registry.begin_type(&name);
        self
    }

    /// Mark GraphQL type `name` as externally defined so code-first traversal
    /// does not emit a duplicate definition for it.
    pub fn external_type_name(mut self, name: &str) -> Self {
        let _ = self.registry.begin_type(name);
        self
    }

    /// Explicitly enable Apollo Federation 2 `@link` emission with `version`.
    ///
    /// When any federation directive (such as `@key`) is used on a type or
    /// field, federation v2.3 is enabled automatically; call this to choose a
    /// different version or emit `@link` even without explicit directives.
    pub fn federation(mut self, version: FederationVersion) -> Self {
        self.registry.set_federation(version);
        self
    }

    /// Suppress automatic `extend schema @link(...)` emission (for example in
    /// a hybrid subgraph whose SDL file already declares `@link`).
    pub fn disable_federation_link(mut self) -> Self {
        self.registry.disable_federation_link();
        self
    }

    /// Add a raw [`artemis_parser::Definition`] (for example a custom
    /// `directive @auth ...` definition).
    pub fn definition(mut self, def: ast::Definition) -> Self {
        self.registry.add_definition(def);
        self
    }

    /// Run a custom configuration step against the underlying [`TypeRegistry`]
    /// (the non-macro escape hatch for programmatic definitions).
    pub fn configure(mut self, f: impl FnOnce(&mut TypeRegistry)) -> Self {
        f(&mut self.registry);
        self
    }

    /// Finalize into a [`CodeFirstSchema`].
    pub fn build(self) -> CodeFirstSchema {
        let (document, registrations) = self.registry.into_parts();
        CodeFirstSchema {
            document,
            registrations,
        }
    }
}

/// A compiled code-first schema ready to inspect as SDL or register into
/// [`artemis_server::ServerBuilder`].
///
/// Implements [`artemis_server::Registration`], so it can be applied to a
/// standalone or hybrid [`ServerBuilder`] via `Server::builder().register(schema)`.
pub struct CodeFirstSchema {
    document: ast::Document,
    registrations: Vec<BuilderStep>,
}

impl CodeFirstSchema {
    /// Start building a [`CodeFirstSchema`].
    pub fn builder() -> CodeFirstSchemaBuilder {
        CodeFirstSchemaBuilder::new()
    }

    /// Borrow the generated GraphQL type-system AST.
    pub const fn document(&self) -> &ast::Document {
        &self.document
    }

    /// Render the generated schema as canonical GraphQL SDL.
    pub fn to_sdl(&self) -> String {
        print_document(&self.document)
    }

    /// Create a [`ServerBuilder`] pre-populated with this schema's AST and
    /// registrations.
    pub fn into_server_builder(self) -> ServerBuilder {
        Server::builder().register(self)
    }
}

impl Registration for CodeFirstSchema {
    fn register(self, mut builder: ServerBuilder) -> ServerBuilder {
        builder = builder.sdl_document(self.document);
        for step in self.registrations {
            builder = step(builder);
        }
        builder
    }
}
