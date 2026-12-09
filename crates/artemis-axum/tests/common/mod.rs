//! Shared fixtures: a small server and in-process HTTP helpers.

#![allow(dead_code, unreachable_pub)]

use std::fmt::Write as _;

use artemis_axum::GraphQL;
use artemis_core::{Value, json};
use artemis_server::{Error, Server};
use axum::body::Body;
use http::{HeaderMap, Method, Request, StatusCode};
use tower::ServiceExt;

pub const GQL: &str = "application/graphql-response+json; charset=utf-8";
pub const JSON: &str = "application/json; charset=utf-8";

/// The `x-user` header value, attached by context hooks.
pub struct User(pub String);

pub fn server() -> Server {
    Server::builder()
        .sdl(
            r#"
            type Query {
                hello(name: String = "world"): String!
                me: String
                fail: String
                mustFail: String!
                ext(key: String!): String
            }
            type Mutation { incr(by: Int!): Int! }
            type Subscription { ticks: Int! }
            "#,
        )
        .query("hello", |ctx| {
            let name: String = ctx.arg("name")?;
            Ok(format!("Hello, {name}!"))
        })
        .query("me", |ctx| Ok(ctx.data_opt::<User>().map(|u| u.0.clone())))
        .query("fail", |_| {
            Err::<String, _>(Error::new("boom").with_code("BOOM"))
        })
        .query("mustFail", |_| Err::<String, _>(Error::new("bubbles")))
        .query("ext", |ctx| {
            let key: String = ctx.arg("key")?;
            Ok(ctx
                .request_extensions()
                .and_then(|e| e.get(key.as_str()))
                .map(Value::to_json_string))
        })
        .mutation("incr", |ctx| Ok(ctx.arg::<i64>("by")? + 1))
        .subscription("ticks", |_| Ok(artemis_server::stream::iter(0..3_i64)))
        .build()
        .expect("valid server")
}

pub fn service() -> GraphQL {
    GraphQL::new(server())
}

/// A decoded HTTP response.
#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Reply {
    pub fn content_type(&self) -> &str {
        self.headers
            .get("content-type")
            .map_or("", |v| v.to_str().unwrap())
    }

    pub fn json(&self) -> Value {
        json::parse(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    /// `data` (absent → `None`).
    pub fn data(&self) -> Option<Value> {
        self.json().as_object().unwrap().get("data").cloned()
    }

    /// The `errors[].message`s.
    pub fn error_messages(&self) -> Vec<String> {
        self.json()
            .as_object()
            .unwrap()
            .get("errors")
            .and_then(Value::as_list)
            .unwrap_or_default()
            .iter()
            .map(|e| {
                e.as_object()
                    .unwrap()
                    .get("message")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    /// Assert a well-formed GraphQL error response with one error
    /// containing `needle`.
    #[track_caller]
    pub fn assert_error(&self, status: StatusCode, needle: &str) {
        assert_eq!(self.status, status, "{}", self.body);
        assert!(self.data().is_none(), "{}", self.body);
        let messages = self.error_messages();
        assert!(
            messages.iter().any(|m| m.contains(needle)),
            "{needle:?} not in {messages:?}"
        );
    }
}

pub async fn send<S>(svc: S, request: Request<Body>) -> Reply
where
    S: tower::Service<Request<Body>, Response = axum::response::Response>,
    S::Error: std::fmt::Debug,
{
    let response = svc.oneshot(request).await.expect("infallible");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Reply {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

/// A POST with an `application/json` body and optional `Accept`.
pub fn post(body: &str, accept: Option<&str>) -> Request<Body> {
    let mut b = Request::post("/graphql").header("content-type", "application/json");
    if let Some(a) = accept {
        b = b.header("accept", a);
    }
    b.body(Body::from(body.to_owned())).unwrap()
}

/// A GET with a raw query string and optional `Accept`.
pub fn get(query_string: &str, accept: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method(Method::GET)
        .uri(format!("/graphql?{query_string}"));
    if let Some(a) = accept {
        b = b.header("accept", a);
    }
    b.body(Body::empty()).unwrap()
}

/// Percent-encode a query-string component.
pub fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub async fn post_reply(body: &str, accept: Option<&str>) -> Reply {
    send(service(), post(body, accept)).await
}

pub async fn get_reply(query_string: &str, accept: Option<&str>) -> Reply {
    send(service(), get(query_string, accept)).await
}
