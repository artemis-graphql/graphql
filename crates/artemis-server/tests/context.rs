//! Request context and dependency injection: application data, request
//! data, typed arguments, parent access, request extensions.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use artemis_server::{OrderedMap, Request, Server, Value, codes};
use common::{data, run, v};

struct Db {
    greeting: &'static str,
    calls: AtomicUsize,
}

#[derive(Debug, PartialEq)]
struct CurrentUser(String);

struct Locale(&'static str);

const SDL: &str = r"
    type Query {
        greet(name: String!, times: Int = 1, tags: [String!]): String!
        whoami: String
        locale: String!
        missing: String
        traceId: String
        viewer: Viewer!
        slow(n: Int!): Int!
    }
    type Viewer { name: String! shout: String! }
";

fn server() -> Server {
    server_with(Arc::new(Db {
        greeting: "Hello",
        calls: AtomicUsize::new(0),
    }))
}

fn server_with(db: Arc<Db>) -> Server {
    Server::builder()
        .sdl(SDL)
        .app_data_arc(db)
        .app_data(Locale("en"))
        .query("greet", |ctx| {
            let db = ctx.try_data::<Db>()?;
            db.calls.fetch_add(1, Ordering::SeqCst);
            let name: String = ctx.arg("name")?;
            let times: i64 = ctx.arg("times")?;
            let tags: Option<Vec<String>> = ctx.arg("tags")?;
            let mut out = vec![format!("{}, {name}", db.greeting); usize::try_from(times)?];
            if let Some(tags) = tags {
                out.push(tags.join("+"));
            }
            Ok(out.join(" "))
        })
        .query("whoami", |ctx| {
            Ok(ctx.data::<CurrentUser>().map(|u| u.0.clone()))
        })
        .query("locale", |ctx| Ok(ctx.try_data::<Locale>()?.0))
        .query("missing", |ctx| {
            Ok(ctx.try_data::<CurrentUser>()?.0.clone())
        })
        .query("traceId", |ctx| {
            Ok(ctx
                .request_extensions()
                .and_then(|e| e.get("traceId"))
                .cloned()
                .unwrap_or(Value::Null))
        })
        .query("viewer", |ctx| {
            let user = ctx.try_data::<CurrentUser>()?;
            Ok(Value::object([("name", Value::from(user.0.as_str()))]))
        })
        .resolver("Viewer", "shout", |ctx| {
            Ok(ctx.parent_as::<String>("name")?.to_uppercase())
        })
        .query_async("slow", |ctx| {
            let db = ctx.data_arc::<Db>();
            let n = ctx.arg::<i64>("n");
            async move {
                let db = db?;
                Ok(n? * i64::try_from(db.greeting.len())?)
            }
        })
        .build()
        .expect("builds")
}

#[test]
fn application_data_and_typed_arguments() {
    let server = server();
    assert_eq!(
        data(
            &server,
            Request::new(r#"{ greet(name: "Ada", times: 2, tags: ["a", "b"]) }"#)
        ),
        r#"{"greet":"Hello, Ada Hello, Ada a+b"}"#
    );
    // Defaults are applied; an absent nullable argument is `None`.
    assert_eq!(
        data(&server, Request::new(r#"{ greet(name: "Bo") }"#)),
        r#"{"greet":"Hello, Bo"}"#
    );
    // Variables reach typed arguments too.
    assert_eq!(
        data(
            &server,
            Request::new("query($n: String!) { greet(name: $n) }").variable("n", "Cy")
        ),
        r#"{"greet":"Hello, Cy"}"#
    );
    assert_eq!(
        data(&server, Request::new("{ slow(n: 3) }")),
        r#"{"slow":15}"#
    );
}

#[test]
fn request_data_is_per_request_and_shadows_application_data() {
    let server = server();
    assert_eq!(
        data(&server, Request::new("{ whoami }")),
        r#"{"whoami":null}"#
    );
    assert_eq!(
        data(
            &server,
            Request::new("{ whoami viewer { name shout } }").data(CurrentUser("ada".into()))
        ),
        r#"{"whoami":"ada","viewer":{"name":"ada","shout":"ADA"}}"#
    );
    assert_eq!(
        data(&server, Request::new("{ locale }")),
        r#"{"locale":"en"}"#
    );
    assert_eq!(
        data(&server, Request::new("{ locale }").data(Locale("fr"))),
        r#"{"locale":"fr"}"#
    );
    // Shared `Arc` request data works too.
    assert_eq!(
        data(
            &server,
            Request::new("{ whoami }").data_arc(Arc::new(CurrentUser("bo".into())))
        ),
        r#"{"whoami":"bo"}"#
    );
}

#[test]
fn missing_context_values_are_internal_errors() {
    let response = run(&server(), Request::new("{ missing }"));
    assert_eq!(
        response.to_json_string(),
        concat!(
            r#"{"errors":[{"message":"Internal server error","locations":[{"line":1,"column":3}],"#,
            r#""path":["missing"],"extensions":{"code":"INTERNAL_SERVER_ERROR"}}],"data":{"missing":null}}"#
        )
    );

    // With internal errors exposed, the message names the missing type.
    let dev = Server::builder()
        .sdl("type Query { me: String }")
        .expose_internal_errors(true)
        .query("me", |ctx| Ok(ctx.try_data::<CurrentUser>()?.0.clone()))
        .build()
        .unwrap();
    let response = run(&dev, Request::new("{ me }"));
    assert!(
        response.errors[0].message.contains("CurrentUser"),
        "{:?}",
        response.errors
    );
}

#[test]
fn argument_type_mismatches_are_bad_user_input() {
    let server = Server::builder()
        .sdl("type Query { f(x: Int!): Int }")
        .query("f", |ctx| Ok(ctx.arg::<String>("x")?.len()))
        .build()
        .unwrap();
    let response = run(&server, Request::new("{ f(x: 3) }"));
    assert_eq!(
        response.errors[0].message,
        "argument \"x\": expected String, found Int"
    );
    assert_eq!(
        response.errors[0].extensions.get("code"),
        Some(&Value::from(codes::BAD_USER_INPUT))
    );
}

#[test]
fn request_extensions_are_visible() {
    let mut extensions = OrderedMap::new();
    extensions.insert("traceId".to_owned(), v(r#""abc-123""#));
    assert_eq!(
        data(
            &server(),
            Request::new("{ traceId }").extensions(extensions)
        ),
        r#"{"traceId":"abc-123"}"#
    );
}

#[test]
fn application_data_is_shared_across_requests() {
    let db = Arc::new(Db {
        greeting: "Hi",
        calls: AtomicUsize::new(0),
    });
    let server = server_with(Arc::clone(&db));
    for name in ["a", "b", "c"] {
        assert_eq!(
            data(
                &server,
                Request::new(format!(r#"{{ greet(name: "{name}") }}"#))
            ),
            format!(r#"{{"greet":"Hi, {name}"}}"#)
        );
    }
    assert_eq!(db.calls.load(Ordering::SeqCst), 3);
}

#[test]
fn server_and_execute_future_are_send_and_sync() {
    fn assert_send<T: Send>(_: &T) {}
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Server>();
    let server = server();
    let fut = server.execute(Request::new("{ locale }"));
    assert_send(&fut);
    drop(fut);
}

#[test]
fn concurrent_requests_see_their_own_data() {
    let server = server();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .build()
        .unwrap();
    let results = rt.block_on(async {
        let handles: Vec<_> = (0..32)
            .map(|i| {
                let server = server.clone();
                tokio::spawn(async move {
                    server
                        .execute(
                            Request::new("{ whoami viewer { shout } }")
                                .data(CurrentUser(format!("user{i}"))),
                        )
                        .await
                })
            })
            .collect();
        let mut out = Vec::new();
        for h in handles {
            out.push(h.await.unwrap());
        }
        out
    });
    for (i, r) in results.iter().enumerate() {
        assert_eq!(
            r.data.as_ref().unwrap().to_json_string(),
            format!(r#"{{"whoami":"user{i}","viewer":{{"shout":"USER{i}"}}}}"#)
        );
    }
}
