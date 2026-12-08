//! The registration API used by `artemis-schema-first`: `ServerBuilder::register`
//! with functions, tuples, options and custom `Registration` types; the
//! input-object and enum helpers; and async per-representation entity
//! resolvers.

mod common;

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use artemis_dataloader::BatchLoader;
use artemis_server::{
    Error, FromValue, Registration, Request, Server, ServerBuilder, Value, enum_value, input_field,
    input_field_or_else, input_object, unknown_enum_value,
};
use common::{build_err, data, run};

fn hello(builder: ServerBuilder) -> ServerBuilder {
    builder.query("hello", |_ctx| Ok("hi"))
}

struct Answer(i64);

impl Registration for Answer {
    fn register(self, builder: ServerBuilder) -> ServerBuilder {
        builder.query("answer", move |_ctx| Ok(self.0))
    }
}

#[test]
fn registers_functions_tuples_options_and_types() {
    let server = Server::builder()
        .sdl("type Query { hello: String! answer: Int! extra: Int }")
        .register((
            hello,
            Answer(42),
            Some(|b: ServerBuilder| b.query("extra", |_| Ok(1))),
        ))
        .register(None::<Answer>)
        .build()
        .unwrap();
    assert_eq!(
        data(&server, Request::new("{ hello answer extra }")),
        r#"{"hello":"hi","answer":42,"extra":1}"#
    );
}

#[test]
fn registration_problems_are_still_verified() {
    let err = build_err(
        Server::builder()
            .sdl("type Query { hello: String! }")
            .register((hello, Answer(1))),
    );
    assert!(err.to_string().contains("answer"), "{err}");
}

/// `Registration` is a fold over the builder (tuples in order, nested
/// tuples depth first): applying the same registrations twice registers
/// everything twice, which `build` reports like any other duplicate.
#[test]
fn a_registration_applied_twice_is_a_duplicate() {
    let err = build_err(
        Server::builder()
            .sdl("type Query { hello: String! answer: Int! }")
            .register(((hello,), Answer(1)))
            .register(Answer(2)),
    );
    assert!(err.to_string().contains("DUPLICATE"), "{err}");
    assert!(err.to_string().contains("answer"), "{err}");
}

#[derive(Debug, PartialEq)]
enum Unit {
    Kg,
    Lb,
}

impl FromValue for Unit {
    fn from_value(value: &Value) -> Result<Self, Error> {
        match enum_value(value, "Unit")? {
            "KG" => Ok(Self::Kg),
            "LB" => Ok(Self::Lb),
            other => Err(unknown_enum_value("Unit", other)),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Weight {
    amount: f64,
    unit: Unit,
    note: Option<String>,
    precision: i64,
}

impl FromValue for Weight {
    fn from_value(value: &Value) -> Result<Self, Error> {
        let object = input_object(value, "WeightInput")?;
        Ok(Self {
            amount: input_field(object, "WeightInput", "amount")?,
            unit: input_field(object, "WeightInput", "unit")?,
            note: input_field(object, "WeightInput", "note")?,
            precision: input_field_or_else(object, "WeightInput", "precision", || 2)?,
        })
    }
}

#[test]
fn input_helpers_read_coerced_arguments() {
    let server = Server::builder()
        .sdl(
            "enum Unit { KG LB }
             input WeightInput { amount: Float! unit: Unit! note: String precision: Int }
             type Query { describe(weight: WeightInput!): String! }",
        )
        .query("describe", |ctx| {
            let w: Weight = ctx.arg("weight")?;
            Ok(format!(
                "{} {:?} {:?} {}",
                w.amount, w.unit, w.note, w.precision
            ))
        })
        .build()
        .unwrap();
    assert_eq!(
        data(
            &server,
            Request::new(r#"{ describe(weight: { amount: 1.5, unit: LB, note: "x" }) }"#)
        ),
        r#"{"describe":"1.5 Lb Some(\"x\") 2"}"#
    );
}

const SUBGRAPH: &str = r#"
    extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
    type Query { ping: Boolean }
    type User @key(fields: "id") { id: ID! name: String! }
"#;

#[derive(Clone)]
struct NameLoader(Arc<AtomicUsize>);

impl BatchLoader<String> for NameLoader {
    type Value = String;
    type Error = std::convert::Infallible;

    fn load(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<HashMap<String, String>, Self::Error>> + Send {
        self.0.fetch_add(1, Ordering::SeqCst);
        let found = ids
            .iter()
            .filter(|id| id.as_str() != "missing")
            .map(|id| (id.clone(), format!("User {id}")))
            .collect();
        std::future::ready(Ok(found))
    }
}

#[test]
fn async_entities_run_concurrently_and_share_one_batch() {
    let batches = Arc::new(AtomicUsize::new(0));
    let server = Server::builder()
        .sdl(SUBGRAPH)
        .batch_loader(NameLoader(Arc::clone(&batches)))
        .query("ping", |_| Ok(true))
        .entity_fn_async("User", |ctx, rep| {
            let loader = ctx.loader::<String, NameLoader>();
            let id = input_field::<String>(rep.fields(), "User", "id");
            async move {
                let id = id?;
                if id == "boom" {
                    return Err(Error::new("boom"));
                }
                let name = loader?.load(id.clone()).await?;
                Ok(name.map(|name| {
                    Value::object([
                        ("id", Value::from(id.as_str())),
                        ("name", Value::from(name)),
                    ])
                }))
            }
        })
        .build()
        .unwrap();
    let response = run(
        &server,
        Request::new(
            r#"{ _entities(representations: [
                { __typename: "User", id: "1" }, { __typename: "User", id: "missing" },
                { __typename: "User", id: "2" }, { __typename: "User", id: "boom" }
            ]) { ... on User { id name } } }"#,
        ),
    );
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"_entities":[{"id":"1","name":"User 1"},null,{"id":"2","name":"User 2"},null]}"#
    );
    assert_eq!(response.errors.len(), 1, "{:?}", response.errors);
    assert_eq!(response.errors[0].message, "boom");
    assert_eq!(batches.load(Ordering::SeqCst), 1);
}

#[test]
#[allow(clippy::unused_async)]
fn try_async_resolvers_short_circuit_setup_errors_and_map_future_errors() {
    async fn lookup(
        id: String,
        loader: artemis_dataloader::DataLoader<String, NameLoader>,
    ) -> Result<Option<Value>, Error> {
        if id == "boom" {
            return Err(Error::new("boom"));
        }
        Ok(loader.load(id.clone()).await?.map(|name| {
            Value::object([
                ("id", Value::from(id.as_str())),
                ("name", Value::from(name)),
            ])
        }))
    }

    async fn shout(name: String) -> Result<String, std::num::TryFromIntError> {
        let len = u8::try_from(name.len())?;
        Ok(format!("{} ({len})", name.to_uppercase()))
    }

    async fn touch(v: i64) -> Result<i64, Error> {
        Ok(v + 1)
    }

    let batches = Arc::new(AtomicUsize::new(0));
    let server = Server::builder()
        .sdl(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
            type Query { user(id: ID!): User missingData: String }
            type Mutation { touch(v: Int!): Int! }
            type User @key(fields: "id") { id: ID! name: String! shout: String! }
            "#,
        )
        .batch_loader(NameLoader(Arc::clone(&batches)))
        .try_query_async("user", |ctx| {
            Ok(lookup(ctx.arg("id")?, ctx.loader::<String, NameLoader>()?))
        })
        .try_query_async("missingData", |ctx| {
            let _: Arc<u64> = ctx.data_arc()?;
            Ok(std::future::ready(Ok::<_, Error>("never")))
        })
        .try_mutation_async("touch", |ctx| Ok(touch(ctx.arg("v")?)))
        .try_resolver_async("User", "shout", |ctx| {
            Ok(shout(ctx.parent_as::<String>("name")?))
        })
        .try_entity_fn_async("User", |ctx, rep| {
            let id = input_field::<String>(rep.fields(), "User", "id")?;
            let loader = ctx.loader::<String, NameLoader>()?;
            Ok(lookup(id, loader))
        })
        .build()
        .unwrap();

    // Query + field resolver + setup error (missingData) all work.
    let resp = run(
        &server,
        Request::new(r#"{ user(id: "1") { id name shout } missingData }"#),
    );
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"user":{"id":"1","name":"User 1","shout":"USER 1 (6)"},"missingData":null}"#
    );
    assert_eq!(resp.errors.len(), 1);

    // Mutation works.
    assert_eq!(
        data(&server, Request::new("mutation { touch(v: 41) }")),
        r#"{"touch":42}"#
    );

    // Entity batch: missing key short-circuits without boxing, while valid
    // representations still share one dataloader wave.
    let before = batches.load(Ordering::SeqCst);
    let resp = run(
        &server,
        Request::new(
            r#"{ _entities(representations: [
                { __typename: "User", id: "1" },
                { __typename: "User" },
                { __typename: "User", id: "2" },
                { __typename: "User", id: "boom" }
            ]) { ... on User { id name } } }"#,
        ),
    );
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"_entities":[{"id":"1","name":"User 1"},null,{"id":"2","name":"User 2"},null]}"#
    );
    assert_eq!(resp.errors.len(), 2, "{:?}", resp.errors);
    assert!(resp.errors[0].message.contains("User.id is missing"));
    assert_eq!(resp.errors[1].message, "boom");
    assert_eq!(batches.load(Ordering::SeqCst) - before, 1);
}

#[test]
fn sdl_ast_builds_standalone_and_merges_with_sdl_strings() {
    let base = artemis_parser::parse_type_system("type Query { hello: String! }")
        .into_result()
        .unwrap();
    let ext = artemis_parser::parse_type_system("extend type Query { extra: Int! }")
        .into_result()
        .unwrap();

    // Standalone AST document.
    let standalone = Server::builder()
        .sdl_ast(base.clone())
        .query("hello", |_| Ok("from-ast"))
        .build()
        .unwrap();
    assert_eq!(
        data(&standalone, Request::new("{ hello }")),
        r#"{"hello":"from-ast"}"#
    );

    // Hybrid: SDL string merged with an AST extension.
    let hybrid = Server::builder()
        .sdl("type Query { hello: String! }")
        .sdl_ast(ext)
        .query("hello", |_| Ok("from-sdl"))
        .query("extra", |_| Ok(42_i64))
        .build()
        .unwrap();
    assert_eq!(
        data(&hybrid, Request::new("{ hello extra }")),
        r#"{"hello":"from-sdl","extra":42}"#
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn async_trait_handlers_borrow_self_and_context_across_await() {
    use artemis_server::{
        AsyncEntityResolver, AsyncResolver, AsyncStreamResolver, Ctx, DetachedAsyncResolver,
        EntityCtx, EventStream, Representation, stream,
    };

    struct Prefix(String);

    struct RootItem {
        tag: String,
    }

    impl AsyncResolver for RootItem {
        type Output = Value;

        async fn resolve(&self, ctx: &Ctx<'_>) -> Result<Value, Error> {
            let id: String = ctx.arg("id")?;
            tokio::task::yield_now().await;
            let prefix = ctx.try_data::<Prefix>()?;
            Ok(Value::object([
                ("id", Value::from(format!("{}:{}:{id}", self.tag, prefix.0))),
                ("raw", Value::from(id)),
            ]))
        }
    }

    struct ItemLabel {
        suffix: String,
    }

    impl DetachedAsyncResolver for ItemLabel {
        type Output = String;

        fn resolve<'a>(
            &'a self,
            ctx: &Ctx<'_>,
        ) -> Result<impl Future<Output = Result<String, Error>> + Send + use<'a>, Error> {
            let raw: String = ctx.parent_as("raw")?;
            Ok(async move {
                tokio::task::yield_now().await;
                Ok(format!("{raw}-{}", self.suffix))
            })
        }
    }

    struct ItemEntity {
        tag: String,
    }

    impl AsyncEntityResolver for ItemEntity {
        type Output = Option<Value>;

        async fn resolve(
            &self,
            ctx: &EntityCtx<'_>,
            representation: Representation,
        ) -> Result<Option<Value>, Error> {
            let id = representation
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::new("missing id"))?
                .to_owned();
            tokio::task::yield_now().await;
            let prefix = ctx.try_data::<Prefix>()?;
            if id == "missing" {
                return Ok(None);
            }
            Ok(Some(Value::object([
                ("id", Value::from(format!("{}:{}:{id}", self.tag, prefix.0))),
                ("raw", Value::from(id)),
            ])))
        }
    }

    struct NumberStream {
        offset: i64,
    }

    impl AsyncStreamResolver for NumberStream {
        type Stream = EventStream<i64>;

        async fn resolve(&self, ctx: &Ctx<'_>) -> Result<EventStream<i64>, Error> {
            let count: i64 = ctx.arg("count")?;
            tokio::task::yield_now().await;
            let prefix = ctx.try_data::<Prefix>()?;
            let extra = i64::try_from(prefix.0.len()).unwrap_or(0);
            let offset = self.offset + extra;
            Ok(Box::pin(stream::iter(
                (0..count).map(move |i| Ok(i + offset)),
            )))
        }
    }

    struct EventStep {
        tag: String,
    }

    impl AsyncResolver for EventStep {
        type Output = String;

        async fn resolve(&self, ctx: &Ctx<'_>) -> Result<String, Error> {
            let n = ctx.parent().as_i64().unwrap_or(0);
            tokio::task::yield_now().await;
            let prefix = ctx.try_data::<Prefix>()?;
            Ok(format!("{}:{}:{n}", self.tag, prefix.0))
        }
    }

    let sdl = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
        type Query {
            item(id: ID!): Item!
            numbers(count: Int!): [Int!]!
        }
        type Subscription {
            ticks(count: Int!): String!
        }
        type Item @key(fields: "id") {
            id: ID!
            label: String!
        }
    "#;

    let server = Server::builder()
        .sdl(sdl)
        .app_data(Prefix("app".into()))
        .async_resolver("Query", "item", RootItem { tag: "q".into() })
        .detached_async_resolver(
            "Item",
            "label",
            ItemLabel {
                suffix: "ok".into(),
            },
        )
        .async_list_stream("Query", "numbers", NumberStream { offset: 10 })
        .async_subscription("ticks", NumberStream { offset: 1 })
        .async_subscription_event("ticks", EventStep { tag: "ev".into() })
        .async_entity("Item", ItemEntity { tag: "e".into() })
        .build()
        .unwrap();

    // Query + detached non-root field + async list stream
    assert_eq!(
        data(
            &server,
            Request::new(r#"{ item(id: "7") { id label } numbers(count: 3) }"#)
        ),
        r#"{"item":{"id":"q:app:7","label":"7-ok"},"numbers":[13,14,15]}"#
    );

    // Single entity (len == 1 fast path)
    assert_eq!(
        data(
            &server,
            Request::new(
                r#"{ _entities(representations: [{ __typename: "Item", id: "1" }]) { ... on Item { id label } } }"#
            )
        ),
        r#"{"_entities":[{"id":"e:app:1","label":"1-ok"}]}"#
    );

    // Multi-entity batch (len > 1 concurrent JoinAll path + missing + error)
    let resp = run(
        &server,
        Request::new(
            r#"{ _entities(representations: [
                { __typename: "Item", id: "1" },
                { __typename: "Item", id: "missing" },
                { __typename: "Item" }
            ]) { ... on Item { id label } } }"#,
        ),
    );
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        r#"{"_entities":[{"id":"e:app:1","label":"1-ok"},null,null]}"#
    );
    assert_eq!(resp.errors.len(), 1);
    assert_eq!(resp.errors[0].message, "missing id");

    // Async subscription + async subscription event
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let events: Vec<String> = rt.block_on(async {
        let mut s = server
            .subscribe(Request::new("subscription { ticks(count: 2) }"))
            .await
            .expect("stream");
        let mut out = Vec::new();
        while let Some(resp) = s.next().await {
            out.push(resp.to_json_string());
        }
        out
    });
    assert_eq!(
        events,
        vec![
            r#"{"data":{"ticks":"ev:app:4"}}"#,
            r#"{"data":{"ticks":"ev:app:5"}}"#,
        ]
    );
}
