# Custom scalars and directives

## Scalars

A custom scalar declared in the SDL needs a coercion. Without one, the
build fails. `scalar_fn` takes two functions. `serialize` turns the value a
resolver produced into the wire value. `parse` turns an input (a literal or
a variable) into the value resolvers receive:

```rust
use artemis_server::{Error, Server, Value, codes};
use artemis_test::{ExpectedError, Tester};

fn serialize(v: &Value) -> Result<Value, Error> {
    match v {
        Value::Int(cents) => Ok(Value::from(format!("{}.{:02}", cents / 100, cents % 100))),
        _ => Err(Error::internal_message("Money is stored as cents")),
    }
}

fn parse(v: &Value) -> Result<Value, Error> {
    let s = v.as_str().ok_or_else(|| Error::new("Money must be a string"))?;
    let (whole, cents) = s.split_once('.').ok_or_else(|| Error::new("Money needs two decimals"))?;
    let cents = whole.parse::<i64>().ok().zip(cents.parse::<i64>().ok())
        .map(|(w, c)| w * 100 + c)
        .ok_or_else(|| Error::new(format!("invalid Money {s:?}")).with_code(codes::BAD_USER_INPUT))?;
    Ok(Value::Int(cents))
}

let server = Server::builder()
    .sdl("scalar Money type Query { double(amount: Money!): Money! }")
    .scalar_fn("Money", serialize, parse)
    .query("double", |ctx| Ok(ctx.arg::<i64>("amount")? * 2))
    .build()
    .unwrap();
let tester = Tester::new(server);

tester.execute_blocking(r#"{ double(amount: "1.25") }"#).assert_data(r#"{"double":"2.50"}"#);
tester
    .execute_blocking(r#"{ double(amount: "lots") }"#)
    .assert_request_error()
    .assert_error(ExpectedError::containing("Money needs two decimals"));
```

`scalar` takes an `artemis_core::ScalarCoercer` implementation instead. The
macros' `Scalar` derive and the codegenerator's `ScalarType::coercion`
register the same calls.

## Directives

A `DirectiveWiring` registered for `@name` runs once at build time for
every field the directive applies to. That covers fields that carry it
(`FIELD_DEFINITION`) and every field of an object type that carries it
(`OBJECT`). The wiring returns the resolver to use, usually the given one
wrapped. `MapResult` post-processes a result:

```rust
use std::sync::Arc;

use artemis_core::FieldResolver;
use artemis_server::{DirectiveSite, MapResult, Server, Value};
use artemis_test::Tester;

let server = Server::builder()
    .sdl(r#"
        directive @upper on FIELD_DEFINITION
        type Query { name: String @upper plain: String }
    "#)
    .directive("upper", |_site: &DirectiveSite<'_>, inner: Arc<dyn FieldResolver>| {
        let wrapped: Arc<dyn FieldResolver> = Arc::new(MapResult::new(inner, |result| {
            result.map(|v| match v {
                Value::String(s) => Value::String(s.to_uppercase()),
                other => other,
            })
        }));
        Ok(wrapped)
    })
    .query("name", |_| Ok("ada"))
    .query("plain", |_| Ok("ada"))
    .build()
    .unwrap();

Tester::new(server)
    .execute_blocking("{ name plain }")
    .assert_data(r#"{"name":"ADA","plain":"ada"}"#);
```

A wiring that returns `Err(message)` rejects the site, and the build fails
with a `DIRECTIVE_WIRING_FAILED` diagnostic. Wirings cover the
`FIELD_DEFINITION` and `OBJECT` locations only. Directives on other
locations are kept in the schema (`Schema::get_type(..)` and the applied
directives on each definition) but nothing is wired for them.
