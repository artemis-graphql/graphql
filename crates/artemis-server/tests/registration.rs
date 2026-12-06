//! The registration API used by `artemis-macros`: `ServerBuilder::register`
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
