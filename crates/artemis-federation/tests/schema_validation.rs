//! Subgraph build-time validation: `@link`, field sets, unknown directives,
//! `@composeDirective`, entity resolver registration, and federation v1.

mod common;

use artemis_core::Value;
use artemis_federation::{
    DiagnosticCode, FederationError, RepresentationEntityResolver, Subgraph, SubgraphBuilder,
    TransformedSubgraph,
};
use common::{reps, run_ok};

const FED: &str = r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@external", "@requires", "@provides", "@shareable", "@composeDirective"])"#;

fn build(sdl: &str) -> Result<Subgraph, FederationError> {
    SubgraphBuilder::new().add_sdl(sdl).build()
}

fn codes(sdl: &str) -> Vec<DiagnosticCode> {
    match build(sdl) {
        Ok(_) => Vec::new(),
        Err(e) => e.diagnostics.into_iter().map(|d| d.code).collect(),
    }
}

#[test]
fn key_field_sets_are_validated() {
    assert_eq!(
        codes(&format!(
            "{FED} type Query {{ a: Int }} type T @key(fields: \"upc\") {{ id: ID! }}"
        )),
        [DiagnosticCode::KeyInvalidFields]
    );
    assert_eq!(
        codes(&format!(
            "{FED} type Query {{ a: Int }} type T @key(fields: \"f\") {{ f(x: Int): ID }}"
        )),
        [DiagnosticCode::KeyFieldsHasArgs]
    );
    assert_eq!(
        codes(&format!(
            "{FED} type Query {{ a: Int }} type T @key(fields: \"u {{ __typename }}\") {{ u: U }} union U = Query"
        )),
        [DiagnosticCode::KeyFieldsSelectInvalidType]
    );
    // Keys on extensions and nested keys work.
    {
        let found = codes(&format!(
            "{FED} type Query {{ a: Int }} type T {{ id: ID! v: V }} type V {{ id: ID! }} extend type T @key(fields: \"v {{ id }}\")"
        ));
        assert!(found.is_empty(), "{found:?}");
    }
    // Selecting subfields on a built-in scalar leaf still reports an invalid field set.
    {
        let err = build(&format!(
            "{FED} type Query {{ a: Int }} type T @key(fields: \"id {{ sub }}\") {{ id: ID! }}"
        ))
        .unwrap_err();
        assert_eq!(err.diagnostics.len(), 1);
        assert_eq!(err.diagnostics[0].code, DiagnosticCode::KeyInvalidFields);
        assert!(
            err.diagnostics[0]
                .message
                .contains("Leaf field \"T.id\" of type \"ID!\" cannot have a selection"),
            "{}",
            err.diagnostics[0].message
        );
    }
    // Multiple keys on the same entity are all validated in declaration order.
    {
        let err = build(&format!(
            "{FED} type Query {{ a: Int }} type T @key(fields: \"id\") @key(fields: \"missing\") {{ id: ID! }}"
        ))
        .unwrap_err();
        assert_eq!(err.diagnostics.len(), 1);
        assert_eq!(err.diagnostics[0].code, DiagnosticCode::KeyInvalidFields);
        assert!(
            err.diagnostics[0].message.contains("missing"),
            "{}",
            err.diagnostics[0].message
        );
    }
}

#[test]
fn requires_and_provides_are_validated() {
    let ok = format!(
        "{FED}
        type Query {{ t: T }}
        type T @key(fields: \"id\") {{
          id: ID!
          price: Int @external
          tax: Int @requires(fields: \"price\")
          owner: U @provides(fields: \"name\")
        }}
        type U @key(fields: \"id\") {{ id: ID! name: String @external }}"
    );
    assert!(codes(&ok).is_empty(), "{:?}", build(&ok).err());

    assert_eq!(
        codes(&ok.replace("price: Int @external", "price: Int")),
        [DiagnosticCode::RequiresFieldsMissingExternal]
    );
    assert_eq!(
        codes(&ok.replace(
            "@requires(fields: \"price\")",
            "@requires(fields: \"cost\")"
        )),
        [DiagnosticCode::RequiresInvalidFields]
    );
    assert_eq!(
        codes(&ok.replace("name: String @external", "name: String")),
        [DiagnosticCode::ProvidesFieldsMissingExternal]
    );
    assert_eq!(
        codes(&ok.replace("@provides(fields: \"name\")", "@provides(fields: \"nope\")")),
        [DiagnosticCode::ProvidesInvalidFields]
    );
    assert_eq!(
        codes(&ok.replace(
            "id: ID!\n          price",
            "id: ID! @provides(fields: \"x\")\n          price"
        )),
        [DiagnosticCode::ProvidesOnNonObjectField]
    );
    assert_eq!(
        codes(&ok.replace(
            "@requires(fields: \"price\")",
            "@requires(fields: \"price {\")"
        )),
        [DiagnosticCode::RequiresInvalidFields]
    );
    assert_eq!(
        codes(&ok.replace("@requires(fields: \"price\")", "@requires(fields: 1)")),
        [DiagnosticCode::InvalidDirectiveArgument]
    );
    // A type-level @external makes its fields external.
    {
        let found = codes(&ok.replace(
            "name: String @external }",
            "name: String }\nextend type U @external",
        ));
        assert!(found.is_empty(), "{found:?}");
    }
}

#[test]
fn unknown_directives_are_reported_with_import_hints() {
    let err = build(&format!(
        "{FED} type Query {{ a: Int @tag(name: \"x\") }} type T @key(fields: \"id\") @bogus {{ id: ID! }}"
    ))
    .unwrap_err();
    assert_eq!(err.diagnostics.len(), 2, "{err}");
    assert!(
        err.diagnostics
            .iter()
            .all(|d| d.code == DiagnosticCode::UnknownDirective)
    );
    let msg = &err.diagnostics[0].message;
    assert!(
        msg.contains("@tag") && msg.contains("@federation__tag"),
        "{msg}"
    );
    assert!(err.diagnostics[1].message.contains("@bogus"));

    // Namespaced federation directives are defined without import.
    {
        let found = codes(&format!(
            "{FED} type Query {{ a: Int @federation__tag(name: \"x\") @federation__inaccessible }}"
        ));
        assert!(found.is_empty(), "{found:?}");
    }
    // Federation v1 still rejects undeclared non-federation directives via core schema validation,
    // without federation v2 `@link(import:)` hints.
    {
        let found = codes("type Query { a: Int @whatever }");
        assert_eq!(found, [DiagnosticCode::InvalidSchema]);
    }
}

#[test]
fn unknown_directives_deferred_error_path_preserves_diagnostics_and_order() {
    // Unknown directive alongside known federation, user-defined, and built-in directives
    // across schema, types, fields, arguments, enums, inputs, and orphan extensions.
    let sdl = r#"
        extend schema
          @l(url: "https://specs.apollo.dev/link/v1.0", as: "l")
          @l(url: "https://specs.apollo.dev/federation/v2.3", as: "fed",
             import: [{ name: "@key", as: "@id" }])
          @schemaBad
        directive @custom on OBJECT
        directive @dirDef(a: Int @dirArgBad) @dirBad on OBJECT
        extend directive @dirDef @dirExtBad
        scalar CustomScalar @specifiedBy(url: "https://example.com") @scalarBad
        enum Status @enumBad { ACTIVE @deprecated @valBad }
        input Filter @oneOf @inputBad { q: String @inputFieldBad }
        interface Node @ifaceBad { id: ID! }
        union Search @unionBad = Item
        type Item implements Node @id(fields: "id") @custom @fed__shareable {
          id: ID!
          name(fmt: String @argBad): String @tag(name: "x")
        }
        extend type Orphan @orphanBad { x: Int }
        type Query { item: Item }
    "#;
    let err = build(sdl).unwrap_err();
    let msgs: Vec<&str> = err.diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert!(
        err.diagnostics
            .iter()
            .all(|d| d.code == DiagnosticCode::UnknownDirective),
        "{err}"
    );
    assert_eq!(
        msgs,
        [
            "Unknown directive \"@schemaBad\" on the schema.",
            "Unknown directive \"@dirBad\" on directive \"@dirDef\".",
            "Unknown directive \"@dirArgBad\" on argument \"@dirDef(a:)\".",
            "Unknown directive \"@dirExtBad\" on directive \"@dirDef\".",
            "Unknown directive \"@scalarBad\" on scalar \"CustomScalar\".",
            "Unknown directive \"@enumBad\" on enum \"Status\".",
            "Unknown directive \"@valBad\" on enum value \"Status.ACTIVE\".",
            "Unknown directive \"@inputBad\" on input \"Filter\".",
            "Unknown directive \"@inputFieldBad\" on input field \"Filter.q\".",
            "Unknown directive \"@ifaceBad\" on interface \"Node\".",
            "Unknown directive \"@unionBad\" on union \"Search\".",
            "Unknown directive \"@tag\" on field \"Item.name\". If you meant the federation directive, add \"@tag\" to the federation @link(import:) or use \"@fed__tag\".",
            "Unknown directive \"@argBad\" on argument \"Item.name(fmt:)\".",
            "Unknown directive \"@orphanBad\" on type \"Orphan\".",
        ]
    );

    // Unknown directive on a duplicate type or field with unknown return type still
    // produces `UnknownDirective` (not `InvalidSchema`).
    {
        let err = build(&format!(
            "{FED} type Query {{ a: Missing @tag(name: \"x\") }}"
        ))
        .unwrap_err();
        assert_eq!(
            err.diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            [DiagnosticCode::UnknownDirective]
        );
        assert!(err.diagnostics[0].message.contains("@federation__tag"));
    }
    {
        let err = build(&format!(
            "{FED} type Query {{ a: Int }} type Dup {{ id: ID }} type Dup {{ b: Int @bogus }}"
        ))
        .unwrap_err();
        assert_eq!(
            err.diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            [DiagnosticCode::UnknownDirective]
        );
        assert!(err.diagnostics[0].message.contains("@bogus"));
    }

    // Entity resolver errors are preserved before unknown-directive diagnostics.
    {
        let err = SubgraphBuilder::new()
            .add_sdl(&format!(
                "{FED} type Query {{ a: Int @bogus }} type T @key(fields: \"id\") {{ id: ID! }}"
            ))
            .require_entity_resolvers(true)
            .build()
            .unwrap_err();
        assert_eq!(
            err.diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            [
                DiagnosticCode::MissingEntityResolver,
                DiagnosticCode::UnknownDirective,
            ]
        );
    }

    // `add_transformed` takes the same error path and reports identical diagnostics.
    {
        let transformed = TransformedSubgraph::from_sdl(&format!(
            "{FED} type Query {{ a: Int @tag(name: \"x\") }}"
        ))
        .expect("transforms");
        let err = SubgraphBuilder::new()
            .add_transformed(transformed)
            .build()
            .unwrap_err();
        assert_eq!(err.diagnostics.len(), 1);
        assert_eq!(err.diagnostics[0].code, DiagnosticCode::UnknownDirective);
        assert!(err.diagnostics[0].message.contains("@federation__tag"));
    }
}

#[test]
fn compose_directive_rules() {
    let base = r#"extend schema
        @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@composeDirective", "@key"])
        @link(url: "https://myspecs.dev/custom/v1.0", import: ["@custom"])
        @composeDirective(name: "NAME")
      directive @custom on OBJECT
      directive @local on OBJECT
      type Query { a: Int }"#;
    {
        let found = codes(&base.replace("NAME", "@custom"));
        assert!(found.is_empty(), "{found:?}");
    }
    for bad in ["custom", "@missing", "@local", "@key", "@deprecated"] {
        assert_eq!(
            codes(&base.replace("NAME", bad)),
            [DiagnosticCode::DirectiveCompositionError],
            "{bad}"
        );
    }
}

#[test]
fn link_errors() {
    assert_eq!(
        codes(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@interfaceObject"]) type Query { a: Int }"#
        ),
        [DiagnosticCode::UnknownFederationImport]
    );
    assert_eq!(
        codes(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v3.0") type Query { a: Int }"#
        ),
        [DiagnosticCode::UnknownFederationLinkVersion]
    );
    assert_eq!(
        codes(r#"extend schema @link(url: "not a url") type Query { a: Int }"#),
        [DiagnosticCode::InvalidLinkIdentifier]
    );
    assert_eq!(
        codes(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", import: [{ name: "@key", as: "primaryKey" }]) type Query { a: Int }"#
        ),
        [DiagnosticCode::InvalidLinkDirectiveUsage]
    );
    assert_eq!(codes("type Query {"), [DiagnosticCode::InvalidGraphQL]);
}

#[test]
fn entity_resolver_registration_is_checked() {
    let sdl = format!(
        "{FED} type Query {{ a: Int }} type T @key(fields: \"id\") {{ id: ID! }} type S @key(fields: \"id\", resolvable: false) {{ id: ID! }} type X {{ id: ID }}"
    );
    let err = SubgraphBuilder::new()
        .add_sdl(&sdl)
        .entity_resolver_impl("X", RepresentationEntityResolver)
        .entity_resolver_impl("S", RepresentationEntityResolver)
        .entity_resolver_impl("Missing", RepresentationEntityResolver)
        .build()
        .unwrap_err();
    assert_eq!(err.diagnostics.len(), 3);
    assert!(err.has(DiagnosticCode::UnknownEntityType));

    let err = SubgraphBuilder::new()
        .add_sdl(&sdl)
        .require_entity_resolvers(true)
        .build()
        .unwrap_err();
    assert_eq!(err.diagnostics.len(), 1);
    assert_eq!(
        err.diagnostics[0].code,
        DiagnosticCode::MissingEntityResolver
    );
    assert!(err.diagnostics[0].message.contains("\"T\""));

    // Lenient by default.
    assert!(SubgraphBuilder::new().add_sdl(&sdl).build().is_ok());
}

#[test]
fn core_schema_errors_are_reported() {
    let err = build(&format!("{FED} type Query {{ a: Missing }}")).unwrap_err();
    assert!(err.has(DiagnosticCode::InvalidSchema));
}

#[test]
fn reserved_names() {
    assert_eq!(
        codes("type Query { _entities: Int }"),
        [DiagnosticCode::ReservedName]
    );
    assert_eq!(
        codes("type Query { a: Int } scalar _Any"),
        [DiagnosticCode::ReservedName]
    );
}

#[test]
fn federation_v1_subgraph() {
    let subgraph = SubgraphBuilder::new()
        .add_sdl(
            r#"
            extend type Query { topProducts: [Product] }
            type Product @key(fields: "upc") { upc: String! name: String }
            extend type User @key(fields: "id") {
              id: ID! @external
              username: String @external
              reviews: [String] @requires(fields: "username")
            }
            "#,
        )
        .entity_resolver_impl("Product", RepresentationEntityResolver)
        .entity_resolver_impl("User", RepresentationEntityResolver)
        .sync_resolver("User", "reviews", |ctx| {
            let name = common::field(ctx.parent, "username")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(Value::List(vec![Value::String(format!("by {name}"))]))
        })
        .build()
        .unwrap();
    let meta = subgraph.metadata();
    assert!(!meta.spec.is_v2());
    assert!(subgraph.schema().type_def("_FieldSet").is_some());
    assert!(
        subgraph
            .sdl()
            .contains("extend type User @key(fields: \"id\")")
    );
    assert_eq!(
        run_ok(
            subgraph.schema(),
            "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { reviews } } }",
            Some(&reps(
                r#"[{ __typename: "User", id: "1", username: "ada" }]"#
            )),
        ),
        r#"{"_entities":[{"reviews":["by ada"]}]}"#
    );
}

#[test]
fn namespaced_and_renamed_imports_end_to_end() {
    let subgraph = SubgraphBuilder::new()
        .add_sdl(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.5", as: "fed",
                                import: [{ name: "@key", as: "@id" }, "@requiresScopes", "Scope"])
            type Query { a: Int }
            type T @id(fields: "id") @requiresScopes(scopes: [["read"]]) {
              id: ID!
              v: Int @fed__external
              w: Int @fed__requires(fields: "v") @fed__shareable
            }
            "#,
        )
        .entity_resolver_impl("T", RepresentationEntityResolver)
        .build()
        .unwrap_or_else(|e| panic!("{e}"));
    let schema = subgraph.schema();
    assert!(schema.directive("id").is_some());
    assert!(schema.directive("fed__external").is_some());
    assert!(schema.directive("key").is_none());
    assert!(schema.type_def("Scope").is_some());
    assert!(schema.type_def("fed__FieldSet").is_some());
    assert!(schema.type_def("fed__Policy").is_none());
    assert!(subgraph.metadata().has_entity_union());
}

#[test]
fn multiple_sdl_documents() {
    let subgraph = SubgraphBuilder::new()
        .add_sdl(FED)
        .add_sdl("type Query { a: Int }")
        .add_sdl("type T @key(fields: \"id\") { id: ID! }")
        .entity_resolver_impl("T", RepresentationEntityResolver)
        .build()
        .unwrap();
    assert!(subgraph.metadata().has_entity_union());
    assert!(subgraph.sdl().contains("type T @key"));
    assert!(subgraph.sdl().contains("extend schema @link"));
}

#[test]
fn query_root_created_when_absent() {
    let subgraph = SubgraphBuilder::new()
        .add_sdl(&format!("{FED} type T @key(fields: \"id\") {{ id: ID! }}"))
        .entity_resolver_impl("T", RepresentationEntityResolver)
        .build()
        .unwrap();
    assert_eq!(subgraph.schema().query_type_name(), "Query");
    let fields: Vec<&String> = subgraph.schema().query_type().fields.keys().collect();
    assert_eq!(fields, ["_entities", "_service"]);
}
