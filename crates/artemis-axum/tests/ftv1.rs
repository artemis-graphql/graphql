//! End-to-end HTTP tests for Apollo federated tracing (`ftv1`) through
//! `artemis-axum`: automatic header translation in [`GraphQL`] when
//! `.federated_tracing(true)` is enabled, and the [`federated_trace_request`]
//! helper for custom [`GraphQLRequest`] handlers.

use artemis_axum::{GraphQL, GraphQLRequest, GraphQLResponse, federated_trace_request};
use artemis_core::{Value, json};
use artemis_server::Server;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::routing::post;
use base64::Engine as _;
use http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use prost::Message as _;
use tower::ServiceExt;

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoTimestamp {
    #[prost(int64, tag = "1")]
    seconds: i64,
    #[prost(int32, tag = "2")]
    nanos: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoLocation {
    #[prost(uint32, tag = "1")]
    line: u32,
    #[prost(uint32, tag = "2")]
    column: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoError {
    #[prost(string, tag = "1")]
    message: String,
    #[prost(message, repeated, tag = "2")]
    location: Vec<ProtoLocation>,
    #[prost(uint64, tag = "3")]
    time_ns: u64,
    #[prost(string, tag = "4")]
    json: String,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum ProtoNodeId {
    #[prost(string, tag = "1")]
    ResponseName(String),
    #[prost(uint32, tag = "2")]
    Index(u32),
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoNode {
    #[prost(oneof = "ProtoNodeId", tags = "1, 2")]
    id: Option<ProtoNodeId>,
    #[prost(string, tag = "14")]
    original_field_name: String,
    #[prost(string, tag = "3")]
    r#type: String,
    #[prost(string, tag = "13")]
    parent_type: String,
    #[prost(uint64, tag = "8")]
    start_time: u64,
    #[prost(uint64, tag = "9")]
    end_time: u64,
    #[prost(message, repeated, tag = "11")]
    error: Vec<ProtoError>,
    #[prost(message, repeated, tag = "12")]
    child: Vec<ProtoNode>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProtoTrace {
    #[prost(message, optional, tag = "4")]
    start_time: Option<ProtoTimestamp>,
    #[prost(message, optional, tag = "3")]
    end_time: Option<ProtoTimestamp>,
    #[prost(uint64, tag = "11")]
    duration_ns: u64,
    #[prost(message, optional, tag = "14")]
    root: Option<ProtoNode>,
}

fn federated_server() -> Server {
    Server::builder()
        .sdl(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
            type Query { ping: String! }
            type Product @key(fields: "upc") {
                upc: String!
                name: String!
            }
            "#,
        )
        .query("ping", |_| Ok("pong"))
        .entity_fn("Product", |_ctx, rep| {
            let upc = rep.get("upc").and_then(Value::as_str).unwrap_or("");
            Ok(Value::object([
                ("upc", Value::from(upc)),
                ("name", Value::String(format!("Widget {upc}"))),
            ]))
        })
        .federated_tracing(true)
        .build()
        .expect("valid federated server")
}

fn decode_response_ftv1(body: &[u8]) -> Option<ProtoTrace> {
    let text = std::str::from_utf8(body).expect("utf-8 json");
    let parsed = json::parse(text).expect("valid json");
    let ftv1 = parsed
        .as_object()?
        .get("extensions")?
        .as_object()?
        .get("ftv1")?
        .as_str()?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(ftv1)
        .expect("valid base64");
    Some(ProtoTrace::decode(bytes.as_slice()).expect("valid Trace protobuf"))
}

#[tokio::test]
async fn graphql_service_forwards_ftv1_header_end_to_end() {
    let app = Router::new().route_service("/graphql", GraphQL::new(federated_server()));

    let entities_body = r#"{
        "query": "query($reps: [_Any!]!) { _entities(representations: $reps) { ... on Product { upc name } } }",
        "variables": { "reps": [{ "__typename": "Product", "upc": "p1" }] }
    }"#;

    // 1. With `apollo-federation-include-trace: ftv1` -> decoded protobuf trace in extensions.ftv1.
    let traced_req = Request::post("/graphql")
        .header("content-type", "application/json")
        .header("accept", "application/graphql-response+json")
        .header("apollo-federation-include-trace", "ftv1")
        .body(Body::from(entities_body))
        .unwrap();
    let traced_resp = app.clone().oneshot(traced_req).await.unwrap();
    assert_eq!(traced_resp.status(), StatusCode::OK);
    let traced_bytes = traced_resp.into_body().collect().await.unwrap().to_bytes();
    let trace = decode_response_ftv1(&traced_bytes).expect("extensions.ftv1 present");
    assert!(trace.start_time.is_some());
    assert!(trace.end_time.is_some());
    let root = trace.root.expect("root");
    let entities = root
        .child
        .iter()
        .find(|n| matches!(&n.id, Some(ProtoNodeId::ResponseName(s)) if s == "_entities"))
        .expect("_entities node");
    assert_eq!(entities.parent_type, "Query");
    let idx0 = entities
        .child
        .iter()
        .find(|n| n.id == Some(ProtoNodeId::Index(0)))
        .expect("index 0 node");
    assert!(
        idx0.child
            .iter()
            .any(|n| matches!(&n.id, Some(ProtoNodeId::ResponseName(s)) if s == "name"))
    );

    // 2. Without the header (or with an unsupported value) -> no extensions.ftv1.
    let plain_req = Request::post("/graphql")
        .header("content-type", "application/json")
        .header("accept", "application/graphql-response+json")
        .body(Body::from(entities_body))
        .unwrap();
    let plain_resp = app.clone().oneshot(plain_req).await.unwrap();
    assert_eq!(plain_resp.status(), StatusCode::OK);
    let plain_bytes = plain_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(decode_response_ftv1(&plain_bytes).is_none());

    let wrong_req = Request::post("/graphql")
        .header("content-type", "application/json")
        .header("accept", "application/graphql-response+json")
        .header("apollo-federation-include-trace", "ftv2")
        .body(Body::from(entities_body))
        .unwrap();
    let wrong_resp = app.clone().oneshot(wrong_req).await.unwrap();
    assert_eq!(wrong_resp.status(), StatusCode::OK);
    let wrong_bytes = wrong_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(decode_response_ftv1(&wrong_bytes).is_none());

    // 3. Request error with the header -> 400 response still includes error trace in extensions.ftv1.
    let bad_req = Request::post("/graphql")
        .header("content-type", "application/json")
        .header("accept", "application/graphql-response+json")
        .header("apollo-federation-include-trace", "ftv1")
        .body(Body::from(r#"{"query":"{ unknownField }"}"#))
        .unwrap();
    let bad_resp = app.oneshot(bad_req).await.unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
    let bad_bytes = bad_resp.into_body().collect().await.unwrap().to_bytes();
    let err_trace = decode_response_ftv1(&bad_bytes).expect("error trace present");
    assert_eq!(err_trace.root.unwrap().error.len(), 1);
}

#[tokio::test]
async fn graphql_request_extractor_with_helper_produces_ftv1_trace() {
    async fn handler(
        State(server): State<Server>,
        headers: HeaderMap,
        mut req: GraphQLRequest,
    ) -> GraphQLResponse {
        if let Some(trace) = federated_trace_request(&headers) {
            req = req.data(trace);
        }
        req.execute(&server).await
    }

    let app = Router::new()
        .route("/graphql", post(handler))
        .with_state(federated_server());

    let req = Request::post("/graphql")
        .header("content-type", "application/json")
        .header("apollo-federation-include-trace", "ftv1")
        .body(Body::from(r#"{"query":"{ ping }"}"#))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let trace = decode_response_ftv1(&bytes).expect("extensions.ftv1 via GraphQLRequest");
    assert!(
        trace
            .root
            .unwrap()
            .child
            .iter()
            .any(|n| matches!(&n.id, Some(ProtoNodeId::ResponseName(s)) if s == "ping"))
    );
}
