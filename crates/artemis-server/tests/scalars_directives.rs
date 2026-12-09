//! Custom scalars and schema directive wiring.

mod common;

use std::sync::Arc;

use artemis_core::{FieldResolver, ResolveContext, ResolveFuture, ScalarCoercer};
use artemis_server::{
    AsFieldValue, DirectiveLocation, DirectiveSite, Error, FieldError, FromValue, Id, IntoValue,
    MapResult, ObjectField, Request, Server, TakeFieldValue, Value, codes,
};
use common::{data, json, run};

// ---------------------------------------------------------------------------
// Custom scalars
// ---------------------------------------------------------------------------

/// `Money`: an amount in cents internally, `"12.34"` on the wire.
fn money_serialize(v: &Value) -> Result<Value, Error> {
    let cents = v
        .as_i64()
        .ok_or_else(|| Error::internal_message("Money must be resolved as cents"))?;
    Ok(Value::String(format!("{}.{:02}", cents / 100, cents % 100)))
}

fn money_parse(v: &Value) -> Result<Value, Error> {
    let invalid =
        || Error::new("Money must be a string like \"12.34\"").with_code(codes::BAD_USER_INPUT);
    let s = v.as_str().ok_or_else(invalid)?;
    let (units, cents) = s.split_once('.').ok_or_else(invalid)?;
    if cents.len() != 2 {
        return Err(invalid());
    }
    let units: i64 = units.parse().map_err(|_| invalid())?;
    let cents: i64 = cents.parse().map_err(|_| invalid())?;
    Ok(Value::Int(units * 100 + cents))
}

/// `Upper`: a hand-written `ScalarCoercer` that upper-cases strings.
struct Upper;

impl ScalarCoercer for Upper {
    fn serialize(&self, value: &Value) -> Result<Value, FieldError> {
        value
            .as_str()
            .map(|s| Value::String(s.to_uppercase()))
            .ok_or_else(|| FieldError::new("Upper must be a string"))
    }

    fn parse_value(&self, value: &Value) -> Result<Value, FieldError> {
        self.serialize(value)
    }
}

fn scalar_server() -> Server {
    Server::builder()
        .sdl(
            r#"
            scalar Money @specifiedBy(url: "https://example.com/money")
            scalar Upper
            type Query {
                price: Money!
                prices: [Money!]!
                double(amount: Money!): Money!
                shout(word: Upper!): String!
                broken: Money
            }
            "#,
        )
        .scalar("Money", money_serialize, money_parse)
        .scalar_impl("Upper", Upper)
        .query("price", |_| Ok(1234))
        .query("prices", |_| Ok(vec![5, 100_000, 99]))
        .query("double", |ctx| Ok(ctx.arg::<i64>("amount")? * 2))
        .query("shout", |ctx| ctx.arg::<String>("word"))
        .query("broken", |_| Ok("not cents"))
        .build()
        .expect("builds")
}

#[test]
fn scalars_serialize_resolver_values() {
    let server = scalar_server();
    assert_eq!(
        data(&server, Request::new("{ price prices }")),
        r#"{"price":"12.34","prices":["0.05","1000.00","0.99"]}"#
    );
}

#[test]
fn scalars_parse_literals_and_variables() {
    let server = scalar_server();
    assert_eq!(
        data(
            &server,
            Request::new(r#"{ double(amount: "1.50") shout(word: "hey") }"#)
        ),
        r#"{"double":"3.00","shout":"HEY"}"#
    );
    assert_eq!(
        data(
            &server,
            Request::new("query($m: Money!) { double(amount: $m) }").variable("m", "0.25")
        ),
        r#"{"double":"0.50"}"#
    );
}

#[test]
fn invalid_scalar_input_is_rejected_with_the_scalar_message() {
    let server = scalar_server();
    let response = run(
        &server,
        Request::new("query($m: Money!) { double(amount: $m) }").variable("m", "1.5"),
    );
    assert_eq!(response.data, None);
    assert!(
        response.errors[0]
            .message
            .contains("Money must be a string like \"12.34\""),
        "{:?}",
        response.errors
    );
}

#[test]
fn scalar_serialization_failures_are_field_errors() {
    let server = scalar_server();
    let response = run(&server, Request::new("{ broken }"));
    assert_eq!(
        response.data.unwrap().to_json_string(),
        r#"{"broken":null}"#
    );
    // The internal message stays hidden.
    assert!(
        !response.errors[0].message.contains("cents"),
        "{:?}",
        response.errors
    );
}

// ---------------------------------------------------------------------------
// Directive wiring
// ---------------------------------------------------------------------------

const DIRECTIVE_SDL: &str = r#"
    directive @upper on FIELD_DEFINITION
    directive @prefix(with: String!) on FIELD_DEFINITION
    directive @auth(role: String!) on OBJECT | FIELD_DEFINITION

    type Query {
        greeting: String @upper
        motto: String @upper @prefix(with: ">> ")
        account: Account
        about: String @auth(role: "admin")
    }

    type Account @auth(role: "user") {
        name: String @upper
        balance: Int
    }
"#;

#[derive(Clone)]
struct Roles(Vec<&'static str>);

#[allow(clippy::unnecessary_wraps)] // must match the DirectiveWiring signature
fn upper_wiring(
    _: &DirectiveSite<'_>,
    next: Arc<dyn FieldResolver>,
) -> Result<Arc<dyn FieldResolver>, String> {
    Ok(Arc::new(MapResult::new(next, |r| {
        r.map(|v| match v {
            Value::String(s) => Value::String(s.to_uppercase()),
            other => other,
        })
    })))
}

fn prefix_wiring(
    site: &DirectiveSite<'_>,
    next: Arc<dyn FieldResolver>,
) -> Result<Arc<dyn FieldResolver>, String> {
    let prefix = site
        .arg("with")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("@prefix on {} needs a string `with:`", site.coordinate()))?
        .to_owned();
    Ok(Arc::new(MapResult::new(next, move |r| {
        r.map(|v| match v {
            Value::String(s) => Value::String(format!("{prefix}{s}")),
            other => other,
        })
    })))
}

/// Checks the caller's roles before running the wrapped resolver.
struct Authorized {
    role: String,
    next: Arc<dyn FieldResolver>,
}

impl FieldResolver for Authorized {
    fn resolve<'a>(&'a self, ctx: ResolveContext<'a>) -> ResolveFuture<'a> {
        let allowed = ctx
            .data_opt::<Roles>()
            .is_some_and(|r| r.0.contains(&self.role.as_str()));
        if allowed {
            self.next.resolve(ctx)
        } else {
            ResolveFuture::Ready(Err(FieldError::new(format!("requires role {}", self.role))
                .with_extension("code", Value::from(codes::FORBIDDEN))))
        }
    }
}

fn auth_wiring(
    site: &DirectiveSite<'_>,
    next: Arc<dyn FieldResolver>,
) -> Result<Arc<dyn FieldResolver>, String> {
    let role = site
        .arg("role")
        .and_then(Value::as_str)
        .ok_or("@auth needs role:")?
        .to_owned();
    // Object-level applications wrap outside field-level ones.
    assert!(site.location == DirectiveLocation::Object || site.field.name == "about");
    Ok(Arc::new(Authorized { role, next }))
}

fn directive_server() -> Server {
    Server::builder()
        .sdl(DIRECTIVE_SDL)
        .query("greeting", |_| Ok("hello"))
        .query("motto", |_| Ok("stay curious"))
        .query("about", |_| Ok("secret"))
        .query("account", |_| {
            Ok(Value::object([
                ("name", Value::from("ada")),
                ("balance", Value::Int(10)),
            ]))
        })
        .directive("upper", upper_wiring)
        .directive("prefix", prefix_wiring)
        .directive("auth", auth_wiring)
        .build()
        .expect("builds")
}

#[test]
fn field_directives_wrap_registered_resolvers_in_order() {
    let server = directive_server();
    // `@upper @prefix`: upper wraps first, prefix wraps upper.
    assert_eq!(
        data(&server, Request::new("{ greeting motto }")),
        r#"{"greeting":"HELLO","motto":">> STAY CURIOUS"}"#
    );
}

#[test]
fn object_directives_apply_to_every_field_including_property_fields() {
    let server = directive_server();
    assert_eq!(
        data(
            &server,
            Request::new("{ account { name balance } }").data(Roles(vec!["user"]))
        ),
        r#"{"account":{"name":"ADA","balance":10}}"#
    );
    assert_eq!(
        json(&server, "{ account { balance } about }"),
        concat!(
            r#"{"errors":[{"message":"requires role user","locations":[{"line":1,"column":13}],"path":["account","balance"],"extensions":{"code":"FORBIDDEN"}},"#,
            r#"{"message":"requires role admin","locations":[{"line":1,"column":23}],"path":["about"],"extensions":{"code":"FORBIDDEN"}}],"#,
            r#""data":{"account":{"balance":null},"about":null}}"#
        )
    );
}

#[test]
fn wirings_can_reject_sites_at_startup() {
    let err = Server::builder()
        .sdl("directive @prefix(with: String) on FIELD_DEFINITION type Query { a: String @prefix b: String @prefix(with: \"x\") }")
        .query("a", |_| Ok("a"))
        .query("b", |_| Ok("b"))
        .directive("prefix", prefix_wiring)
        .build()
        .unwrap_err();
    assert_eq!(err.diagnostics.len(), 1, "{err}");
    assert_eq!(
        err.diagnostics[0].coordinate.as_deref(),
        Some("@prefix on Query.a")
    );
    assert!(err.diagnostics[0].message.contains("needs a string"));
}

#[test]
fn id_and_int_scalar_conversions_and_range_errors() {
    // `Id` conversions: String and Int inputs, zero-copy AsFieldValue / TakeFieldValue, Borrow<str>.
    assert_eq!(
        Id::from_value(&Value::String("abc".into())).unwrap(),
        Id::from("abc")
    );
    assert_eq!(Id::from_value(&Value::Int(42)).unwrap(), Id::from("42"));
    assert_eq!(
        Id::from_value(&Value::Boolean(true))
            .unwrap_err()
            .to_string(),
        "expected ID, found Boolean"
    );
    let mut id = Id::from("xyz");
    assert!(matches!(id.as_field_value(), ObjectField::Str("xyz")));
    assert_eq!(id.take_field_value(), Value::String("xyz".into()));
    assert_eq!(Id::from(7_u32).into_value(), Value::String("7".into()));
    let mut map = std::collections::HashMap::new();
    map.insert(Id::from("k1"), 1);
    assert_eq!(map.get("k1"), Some(&1));

    // All five `Int` types (`i32`, `i64`, `u32`, `u64`, `usize`) share identical range errors.
    let server = Server::builder()
        .sdl(
            "
            type Query {
                echoId(id: ID!): ID!
                inI32(n: Int!): Int!
                inI64(n: Int!): Int!
                inU32(n: Int!): Int!
                inU64(n: Int!): Int!
                inUsize(n: Int!): Int!
                outI64: Int
                outU32: Int
                outU64: Int
                outUsize: Int
            }
            ",
        )
        .query("echoId", |ctx| ctx.arg::<Id>("id"))
        .query("inI32", |ctx| ctx.arg::<i32>("n"))
        .query("inI64", |ctx| ctx.arg::<i64>("n"))
        .query("inU32", |ctx| ctx.arg::<u32>("n"))
        .query("inU64", |ctx| ctx.arg::<u64>("n"))
        .query("inUsize", |ctx| ctx.arg::<usize>("n"))
        .query("outI64", |_| Ok(i64::from(i32::MAX) + 1))
        .query("outU32", |_| {
            Ok(u32::try_from(i64::from(i32::MAX) + 1).unwrap())
        })
        .query("outU64", |_| {
            Ok(u64::try_from(i64::from(i32::MAX) + 1).unwrap())
        })
        .query("outUsize", |_| {
            Ok(usize::try_from(i64::from(i32::MAX) + 1).unwrap())
        })
        .build()
        .expect("builds");

    assert_eq!(
        data(
            &server,
            Request::new(
                "{ echoId(id: 99) inI32(n: -5) inI64(n: -5) inU32(n: 5) inU64(n: 5) inUsize(n: 5) }",
            )
        ),
        r#"{"echoId":"99","inI32":-5,"inI64":-5,"inU32":5,"inU64":5,"inUsize":5}"#
    );

    // Negative `Int` fails identically for `u32`, `u64`, and `usize`.
    for field in ["inU32", "inU64", "inUsize"] {
        let resp = run(&server, Request::new(format!("{{ {field}(n: -1) }}")));
        assert_eq!(
            resp.errors[0].message, "argument \"n\": expected non-negative Int, found Int",
            "{field}"
        );
    }

    // Out-of-range outputs (> i32::MAX) fail identically for `i64`, `u32`, `u64`, and `usize`.
    let expected_overflow = "Int cannot represent non 32-bit signed integer value: 2147483648";
    for field in ["outI64", "outU32", "outU64", "outUsize"] {
        let resp = run(&server, Request::new(format!("{{ {field} }}")));
        assert_eq!(resp.errors[0].message, expected_overflow, "{field}");
    }
}
