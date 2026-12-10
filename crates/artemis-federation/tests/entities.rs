//! `_entities` routing, batching, ordering, `_Any` coercion, and error cases.

mod common;

use std::sync::{Arc, Mutex};

use artemis_core::{FieldError, PathSegment, Value};
use artemis_federation::{
    EntityBatchResult, EntityContext, EntityResolver, Representation, RepresentationEntityResolver,
    Subgraph, SubgraphBuilder,
};
use common::{reps, run, run_ok};

const SDL: &str = r#"
extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@external", "@requires"])

type Query { ping: Boolean }

type A @key(fields: "id") { id: ID! name: String }
type B @key(fields: "id") { id: ID! name: String }
type C @key(fields: "id") { id: ID! }
type Stub @key(fields: "id", resolvable: false) { id: ID! }
type NotAnEntity { id: ID! }

interface Node @key(fields: "id") { id: ID! }
type N1 implements Node @key(fields: "id") { id: ID! n1: Int }
type N2 implements Node @key(fields: "id") { id: ID! n2: Int }
"#;

const Q: &str = "query($representations: [_Any!]!) { _entities(representations: $representations) { __typename ... on A { id name } ... on B { id name } ... on N1 { n1 } ... on N2 { n2 } } }";

/// Records every batch it receives and resolves each representation to
/// `{ id, name: "<type>-<id>" }`.
#[derive(Default)]
struct Recording {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl EntityResolver for Recording {
    fn resolve_entities<'a>(
        &'a self,
        ctx: EntityContext<'a>,
        representations: Vec<Representation>,
    ) -> artemis_core::BoxFuture<'a, EntityBatchResult> {
        let ids: Vec<String> = representations
            .iter()
            .map(|r| {
                r.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_owned()
            })
            .collect();
        self.calls
            .lock()
            .unwrap()
            .push((ctx.type_name.to_owned(), ids.clone()));
        let type_name = ctx.type_name.to_owned();
        Box::pin(async move {
            // Yield once so batches of different types genuinely interleave.
            YieldOnce(false).await;
            Ok(ids
                .into_iter()
                .map(|id| {
                    Ok(Value::object([
                        ("id", Value::from(id.as_str())),
                        ("name", Value::String(format!("{type_name}-{id}"))),
                    ])
                    .into())
                })
                .collect())
        })
    }
}

struct YieldOnce(bool);

impl std::future::Future for YieldOnce {
    type Output = ();
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0 {
            std::task::Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }
}

fn build(rec: &Arc<Recording>) -> Subgraph {
    SubgraphBuilder::new()
        .add_sdl(SDL)
        .entity_resolver_impl("A", Arc::clone(rec))
        .entity_resolver_impl("B", Arc::clone(rec) as Arc<dyn EntityResolver>)
        .sync_entity_resolver("Node", |_ctx, rep| {
            let id = rep.get("id").and_then(Value::as_str).unwrap_or_default();
            Ok(if id.starts_with('1') {
                Value::object([
                    ("__typename", Value::from("N1")),
                    ("id", Value::from(id)),
                    ("n1", Value::Int(1)),
                ])
            } else if id.starts_with('2') {
                Value::object([
                    ("__typename", Value::from("N2")),
                    ("id", Value::from(id)),
                    ("n2", Value::Int(2)),
                ])
            } else {
                // Missing __typename on an interface entity is an error.
                Value::object([("id", Value::from(id))])
            })
        })
        .entity_resolver_impl("N1", RepresentationEntityResolver)
        .build()
        .unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn routes_by_typename_batches_per_type_and_keeps_order() {
    let rec = Arc::new(Recording::default());
    let subgraph = build(&rec);
    let json = run_ok(
        subgraph.schema(),
        Q,
        Some(&reps(
            r#"[
              { __typename: "B", id: "1" },
              { __typename: "A", id: "2" },
              { __typename: "B", id: "3" },
              { __typename: "A", id: "4" },
              { __typename: "A", id: "5" }
            ]"#,
        )),
    );
    assert_eq!(
        json,
        concat!(
            r#"{"_entities":[{"__typename":"B","id":"1","name":"B-1"},{"__typename":"A","id":"2","name":"A-2"},"#,
            r#"{"__typename":"B","id":"3","name":"B-3"},{"__typename":"A","id":"4","name":"A-4"},"#,
            r#"{"__typename":"A","id":"5","name":"A-5"}]}"#
        )
    );
    let calls = rec.calls.lock().unwrap();
    assert_eq!(
        *calls,
        vec![
            ("B".to_owned(), vec!["1".to_owned(), "3".to_owned()]),
            (
                "A".to_owned(),
                vec!["2".to_owned(), "4".to_owned(), "5".to_owned()]
            ),
        ]
    );
}

#[test]
fn large_batches_are_single_calls() {
    let rec = Arc::new(Recording::default());
    let subgraph = build(&rec);
    let list: Vec<String> = (0..1000)
        .map(|i| {
            format!(
                r#"{{ __typename: "{}", id: "{i}" }}"#,
                if i % 3 == 0 { "B" } else { "A" }
            )
        })
        .collect();
    let response = run(
        subgraph.schema(),
        Q,
        Some(&reps(&format!("[{}]", list.join(", ")))),
    );
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let data = response.data.unwrap();
    let items = common::field(&data, "_entities")
        .unwrap()
        .as_list()
        .unwrap();
    assert_eq!(items.len(), 1000);
    for (i, item) in items.iter().enumerate() {
        assert_eq!(
            common::field(item, "id").and_then(Value::as_str),
            Some(i.to_string().as_str())
        );
    }
    assert_eq!(rec.calls.lock().unwrap().len(), 2);
}

#[test]
fn interface_entities_resolve_to_concrete_types() {
    let rec = Arc::new(Recording::default());
    let subgraph = build(&rec);
    let response = run(
        subgraph.schema(),
        Q,
        Some(&reps(
            r#"[{ __typename: "Node", id: "1" }, { __typename: "Node", id: "2" }, { __typename: "Node", id: "3" }]"#,
        )),
    );
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[{"__typename":"N1","n1":1},{"__typename":"N2","n2":2},null]}"#
    );
    assert_eq!(response.errors.len(), 1);
    assert!(
        response.errors[0]
            .message
            .contains("must return objects with a \"__typename\"")
    );
    assert_eq!(
        response.errors[0].path,
        vec![
            PathSegment::Field("_entities".to_owned()),
            PathSegment::Index(2)
        ]
    );
}

#[test]
fn representation_resolver_echoes_representation() {
    let rec = Arc::new(Recording::default());
    let subgraph = build(&rec);
    assert_eq!(
        run_ok(
            subgraph.schema(),
            Q,
            Some(&reps(r#"[{ __typename: "N1", id: "9", n1: 42 }]"#)),
        ),
        r#"{"_entities":[{"__typename":"N1","n1":42}]}"#
    );
}

#[test]
fn per_representation_errors_do_not_fail_the_batch() {
    let rec = Arc::new(Recording::default());
    let subgraph = build(&rec);
    let response = run(
        subgraph.schema(),
        Q,
        Some(&reps(
            r#"[
              { __typename: "A", id: "1" },
              { __typename: "Nope", id: "2" },
              { __typename: "NotAnEntity", id: "3" },
              { __typename: "Stub", id: "4" },
              { __typename: "C", id: "5" },
              { __typename: "B", id: "6" }
            ]"#,
        )),
    );
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[{"__typename":"A","id":"1","name":"A-1"},null,null,null,null,{"__typename":"B","id":"6","name":"B-6"}]}"#
    );
    let summary: Vec<(String, Option<String>, usize)> = response
        .errors
        .iter()
        .map(|e| {
            let code = e
                .extensions
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let PathSegment::Index(i) = e.path[1] else {
                panic!("expected index path")
            };
            (e.message.clone(), code, i)
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "Type \"Nope\" is not an entity type in this subgraph".to_owned(),
                Some("UNKNOWN_ENTITY_TYPE".to_owned()),
                1
            ),
            (
                "Type \"NotAnEntity\" is not an entity type in this subgraph".to_owned(),
                Some("UNKNOWN_ENTITY_TYPE".to_owned()),
                2
            ),
            (
                "Entity \"Stub\" is not resolvable by this subgraph (all its keys are resolvable: false)"
                    .to_owned(),
                Some("ENTITY_NOT_RESOLVABLE".to_owned()),
                3
            ),
            (
                "No entity resolver is registered for type \"C\"".to_owned(),
                Some("MISSING_ENTITY_RESOLVER".to_owned()),
                4
            ),
        ]
    );
    // Errors carry the location of the _entities field.
    assert!(response.errors.iter().all(|e| e.locations.len() == 1));
}

fn single_type(resolver: impl EntityResolver + 'static) -> Subgraph {
    SubgraphBuilder::new()
        .add_sdl(SDL)
        .entity_resolver_impl("A", resolver)
        .build()
        .unwrap()
}

struct Fixed(EntityBatchResult);

impl EntityResolver for Fixed {
    fn resolve_entities<'a>(
        &'a self,
        _ctx: EntityContext<'a>,
        _representations: Vec<Representation>,
    ) -> artemis_core::BoxFuture<'a, EntityBatchResult> {
        Box::pin(std::future::ready(self.0.clone()))
    }
}

const QA: &str = "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on A { id } } }";
const TWO_AS: &str = r#"[{ __typename: "A", id: "1" }, { __typename: "A", id: "2" }]"#;

#[test]
fn whole_batch_error_fails_each_representation() {
    let subgraph = single_type(Fixed(Err(FieldError::new("database down"))));
    let response = run(subgraph.schema(), QA, Some(&reps(TWO_AS)));
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[null,null]}"#
    );
    assert_eq!(response.errors.len(), 2);
    assert!(response.errors.iter().all(|e| e.message == "database down"));
}

#[test]
fn wrong_result_count_is_an_error() {
    let subgraph = single_type(Fixed(Ok(vec![Ok(Value::object([(
        "id",
        Value::from("1"),
    )])
    .into())])));
    let response = run(subgraph.schema(), QA, Some(&reps(TWO_AS)));
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[null,null]}"#
    );
    assert_eq!(response.errors.len(), 2);
    assert!(
        response.errors[0]
            .message
            .contains("returned 1 results for 2 representations")
    );
}

#[test]
fn item_errors_and_not_found() {
    let subgraph = single_type(Fixed(Ok(vec![
        Err(FieldError::new("forbidden").with_extension("code", Value::from("FORBIDDEN"))),
        Ok(Value::Null.into()),
    ])));
    let response = run(subgraph.schema(), QA, Some(&reps(TWO_AS)));
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[null,null]}"#
    );
    assert_eq!(response.errors.len(), 1);
    assert_eq!(response.errors[0].message, "forbidden");
    assert_eq!(
        response.errors[0].extensions.get("code"),
        Some(&Value::from("FORBIDDEN"))
    );

    let subgraph = single_type(Fixed(Ok(vec![
        Ok(Value::Int(1).into()),
        Ok(Value::Null.into()),
    ])));
    let response = run(subgraph.schema(), QA, Some(&reps(TWO_AS)));
    assert_eq!(response.errors.len(), 1);
    assert!(
        response.errors[0]
            .message
            .contains("must return an object or null")
    );
}

#[test]
fn any_coercion_rejects_invalid_representations() {
    let subgraph = single_type(RepresentationEntityResolver);
    for bad in [
        r"[1]",
        r#"[{ id: "1" }]"#,
        r"[{ __typename: 1 }]",
        r"[null]",
    ] {
        let response = run(subgraph.schema(), QA, Some(&reps(bad)));
        assert!(
            response.data.is_none(),
            "{bad} should fail variable coercion"
        );
        assert_eq!(response.errors.len(), 1, "{bad}");
    }
    // Inline literals are coerced too.
    let response = run(
        subgraph.schema(),
        r#"{ _entities(representations: [{ id: "1" }]) { ... on A { id } } }"#,
        None,
    );
    assert!(response.data.is_none());
    assert!(!response.errors.is_empty(), "expected at least one element");
    // Representations pass through unchanged, extra fields included.
    assert_eq!(
        run_ok(
            subgraph.schema(),
            r#"{ _entities(representations: [{ __typename: "A", id: "1", name: "n", extra: [1, 2] }]) { ... on A { id name } } }"#,
            None,
        ),
        r#"{"_entities":[{"id":"1","name":"n"}]}"#
    );
}

#[test]
fn empty_representation_list() {
    let subgraph = single_type(RepresentationEntityResolver);
    assert_eq!(
        run_ok(subgraph.schema(), QA, Some(&reps("[]"))),
        r#"{"_entities":[]}"#
    );
}

#[test]
fn entity_context_exposes_request_data() {
    struct Tenant(&'static str);
    let subgraph = SubgraphBuilder::new()
        .add_sdl(SDL)
        .sync_entity_resolver("A", |ctx, rep| {
            let tenant = ctx.data_opt::<Tenant>().map_or("none", |t| t.0);
            assert_eq!(ctx.type_name, "A");
            assert_eq!(rep.type_name(), "A");
            assert!(ctx.schema.type_def("A").is_some());
            let mut fields = rep.into_fields();
            fields.insert("name".to_owned(), Value::from(tenant));
            Ok(Value::Object(fields))
        })
        .build()
        .unwrap();
    let req = artemis_core::ExecutionRequest::new(
        r#"{ _entities(representations: [{ __typename: "A", id: "1" }]) { ... on A { name } } }"#,
    )
    .data(Tenant("acme"));
    let response = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(artemis_core::execute(subgraph.schema(), req));
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[{"name":"acme"}]}"#
    );
}

#[test]
fn async_batch_resolver_with_dataloader_style_keys() {
    let subgraph = SubgraphBuilder::new()
        .add_sdl(SDL)
        .async_entity_batch_resolver("A", |ctx, reps| {
            let key = ctx
                .schema
                .type_def("A")
                .map(|_| artemis_federation::FieldSet::parse("id").unwrap())
                .unwrap();
            let keys: Vec<Value> = reps.iter().map(|r| r.key(&key).unwrap()).collect();
            async move {
                Ok(keys
                    .into_iter()
                    .map(|k| {
                        let Value::Object(mut m) = k else {
                            unreachable!()
                        };
                        m.insert("name".to_owned(), Value::from("loaded"));
                        Ok(Value::Object(m).into())
                    })
                    .collect())
            }
        })
        .build()
        .unwrap();
    assert_eq!(
        run_ok(
            subgraph.schema(),
            QA.replace("{ id }", "{ id name }").as_str(),
            Some(&reps(TWO_AS))
        ),
        r#"{"_entities":[{"id":"1","name":"loaded"},{"id":"2","name":"loaded"}]}"#
    );
}
