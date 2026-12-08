//! Regression tests for the bugs the `ServerBuilder::build` model found
//! (`spec/asis/BuildAsIs.tla`), one per violated property; each failed
//! before the build's lifecycle was made explicit (`src/lifecycle.rs`,
//! `spec/Build.tla`). See `spec/README.md`.

mod common;

use std::collections::HashMap;
use std::future::Future;

use artemis_core::FieldError;
use artemis_dataloader::{BatchLoader, DataLoader};
use artemis_server::{DiagnosticCode as C, DirectiveSite, FederationMode, Server, Value};
use common::{build_err, json, problems};

/// Returns every key as an object with that `id`.
#[derive(Clone)]
struct Users;

impl BatchLoader for Users {
    type Key = String;
    type Value = Value;
    type Error = FieldError;
    fn load(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Value>, FieldError>> + Send {
        std::future::ready(Ok(keys
            .iter()
            .map(|k| (k.clone(), Value::object([("id", Value::from(k.as_str()))])))
            .collect()))
    }
}

/// Another loader with the same key type.
#[derive(Clone)]
struct Accounts;

impl BatchLoader for Accounts {
    type Key = String;
    type Value = Value;
    type Error = FieldError;
    fn load(
        &self,
        _: &[String],
    ) -> impl Future<Output = Result<HashMap<String, Value>, FieldError>> + Send {
        std::future::ready(Ok(HashMap::new()))
    }
}

/// `NoNoiseOnIncompleteSdl`: an SDL file that cannot be read leaves the
/// schema incomplete. Registrations used to be checked (and the schema
/// built) against the rest anyway, reporting `UNKNOWN_TYPE Book.title` and
/// `INVALID_SCHEMA Unknown type "Book"` for a type defined in the unread
/// file. Like a syntax error, a read error now suppresses that noise.
#[test]
fn an_unreadable_source_suppresses_registration_noise() {
    let err = build_err(
        Server::builder()
            .sdl("type Query { book: Book }")
            .sdl_file("tests/fixtures/does-not-exist.graphql")
            .query("book", |_| Ok(Value::Null))
            .resolver("Book", "title", |_| Ok(Value::Null))
            .directive("upper", |_: &DirectiveSite<'_>, r| Ok(r)),
    );
    assert_eq!(
        problems(&err),
        [(
            C::SdlRead,
            Some("tests/fixtures/does-not-exist.graphql".to_owned())
        )]
    );
}

/// `FederationDisabledIsTrue` (incomplete SDL): in `Auto` mode a source
/// with a syntax error may be the one that links federation. Federation
/// used to be decided from the sources that parsed, so entity resolvers
/// were reported as `FEDERATION_DISABLED` next to the syntax error.
#[test]
fn a_broken_source_does_not_decide_federation() {
    let err = build_err(
        Server::builder()
            .sdl("type Query { a: Int }")
            .sdl(
                r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
                   type User @key(fields: "id") { id: ID! "#,
            )
            .entity_from_representation("User"),
    );
    assert!(
        err.diagnostics.iter().all(|d| d.code == C::SdlSyntax),
        "{err}"
    );

    // Forcing federation off is schema-independent: still reported.
    let err = build_err(
        Server::builder()
            .sdl("type Query {")
            .federation(FederationMode::Disabled)
            .entity_from_representation("User"),
    );
    assert_eq!(
        problems(&err),
        [
            (C::SdlSyntax, Some("sdl #1".to_owned())),
            (C::FederationDisabled, None)
        ]
    );
}

/// `UnknownDirectiveIsTrue`: a wiring for a built-in directive used to be
/// reported as `UNKNOWN_DIRECTIVE` whenever the schema failed to build for
/// another reason (built-ins were only known from the built schema).
#[test]
fn builtin_directive_wirings_are_known_when_the_schema_does_not_build() {
    let err = build_err(
        Server::builder()
            .sdl("type Query { a: Missing @deprecated }")
            .query("a", |_| Ok(Value::Null))
            .directive("deprecated", |_: &DirectiveSite<'_>, r| Ok(r))
            .directive("nope", |_: &DirectiveSite<'_>, r| Ok(r)),
    );
    assert_eq!(
        problems(&err),
        [
            (C::InvalidSchema, None),
            (C::UnknownDirective, Some("@nope".to_owned()))
        ]
    );
}

const RENAMED_LINK: &str = r#"
    extend schema
        @lk(url: "https://specs.apollo.dev/link/v1.0", as: "lk")
        @lk(url: "https://specs.apollo.dev/federation/v2.3",
            import: ["@shareable", { name: "@key", as: "@primaryKey" }])
    type Query { a: Int @shareable }
    type User @primaryKey(fields: "id") { id: ID! }
"#;

/// `ServesWhatTheSdlIs` / `FederationDisabledIsTrue`: `Auto` detected
/// federation only from an application *named* `link` (or `@key`), so a
/// federation v2 subgraph whose link spec is renamed (`as: "lk"`) built as
/// a plain schema — no `_service`, no `_entities` — or, with entity
/// resolvers, failed with a misleading `FEDERATION_DISABLED`.
#[test]
fn a_renamed_link_directive_is_detected_as_federation() {
    let server = Server::builder()
        .sdl(RENAMED_LINK)
        .query("a", |_| Ok(1))
        .entity_from_representation("User")
        .build()
        .expect("a federation v2 subgraph");
    assert!(server.is_federated());
    assert_eq!(
        json(
            &server,
            r#"{ _entities(representations: [{__typename: "User", id: "1"}]) { ... on User { id } } }"#
        ),
        r#"{"data":{"_entities":[{"id":"1"}]}}"#
    );

    // A federation link under a name that is not the link directive now
    // reaches the federation transform, which reports it.
    let err = build_err(
        Server::builder()
            .sdl(
                r#"extend schema @fed(url: "https://specs.apollo.dev/federation/v2.3")
                   type Query { a: Int }"#,
            )
            .query("a", |_| Ok(1)),
    );
    assert!(
        err.diagnostics.iter().all(|d| d.code == C::Federation),
        "{err}"
    );
}

const SUBGRAPH: &str = r#"
    extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
    type Query { a: Int }
    type User @key(fields: "id") { id: ID! }
"#;

/// `EntityLoaderVerified`: `entity_loader_named` was checked by loader
/// name only. A loader registered under that name with other types passed
/// startup, and every `_entities` call for the type then failed with
/// "Internal server error". It is now a `MISSING_LOADER` at startup.
#[test]
fn a_named_entity_loader_is_verified_with_its_types() {
    let err = build_err(
        Server::builder()
            .sdl(SUBGRAPH)
            .query("a", |_| Ok(1))
            .loader_factory_named("users", || DataLoader::new(Accounts))
            .entity_loader_named::<Users>("User", "users", "id"),
    );
    assert_eq!(
        problems(&err),
        [(C::MissingLoader, Some("User".to_owned()))]
    );
    let message = &err.diagnostics[0].message;
    assert!(
        message.contains("Users") && message.contains("Accounts"),
        "{message}"
    );

    let server = Server::builder()
        .sdl(SUBGRAPH)
        .query("a", |_| Ok(1))
        .loader_factory_named("users", || DataLoader::new(Users))
        .entity_loader_named::<Users>("User", "users", "id")
        .build()
        .expect("the named loader has the entity resolver's types");
    assert_eq!(
        json(
            &server,
            r#"{ _entities(representations: [{__typename: "User", id: "7"}]) { ... on User { id } } }"#
        ),
        r#"{"data":{"_entities":[{"id":"7"}]}}"#
    );

    let server_with_key = Server::builder()
        .sdl(SUBGRAPH)
        .query("a", |_| Ok(1))
        .loader_factory_named("users", || DataLoader::new(Users))
        .entity_loader_named_with_key::<Users>("User", "users", |rep| {
            rep.get("id").and_then(Value::as_str).map(str::to_owned)
        })
        .build()
        .expect("named entity loader with custom key closure builds");
    assert_eq!(
        json(
            &server_with_key,
            r#"{ _entities(representations: [{__typename: "User", id: "9"}]) { ... on User { id } } }"#
        ),
        r#"{"data":{"_entities":[{"id":"9"}]}}"#
    );
}
