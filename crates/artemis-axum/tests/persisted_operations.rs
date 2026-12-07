//! End-to-end `artemis-axum` transport tests for Automatic Persisted Queries
//! (APQ) and trusted operation stores over POST, GET, SSE, and WebSocket.

use artemis_axum::GraphQL;
use artemis_core::json;
use artemis_server::{
    ApqConfig, OperationManifest, PERSISTED_QUERY_HASH_MISMATCH_CODE,
    PERSISTED_QUERY_HASH_MISMATCH_MESSAGE, PERSISTED_QUERY_NOT_FOUND_CODE,
    PERSISTED_QUERY_NOT_FOUND_MESSAGE, PERSISTED_QUERY_NOT_IN_LIST_CODE,
    PERSISTED_QUERY_NOT_SUPPORTED_CODE, PERSISTED_QUERY_NOT_SUPPORTED_MESSAGE,
    PERSISTED_QUERY_ONLY_CODE, PERSISTED_QUERY_ONLY_MESSAGE,
    PERSISTED_QUERY_UNSUPPORTED_VERSION_MESSAGE, Server, TrustedOperationsConfig, Value,
    sha256_hex, stream,
};
use axum::body::Body;
use http::header::{ACCEPT, ALLOW, CACHE_CONTROL, CONTENT_TYPE};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn test_server_builder() -> artemis_server::ServerBuilder {
    Server::builder()
        .sdl(
            r#"
            type Query {
                hello(name: String = "world"): String!
                secret: String!
            }
            type Mutation {
                bump(n: Int!): Int!
            }
            type Subscription {
                ticks(count: Int = 2): Int!
            }
            "#,
        )
        .query("hello", |ctx| {
            let name: String = ctx.arg("name")?;
            Ok(format!("Hello, {name}!"))
        })
        .query("secret", |_| Ok("classified"))
        .mutation("bump", |ctx| {
            let n: i64 = ctx.arg("n")?;
            Ok(n + 1)
        })
        .subscription("ticks", |ctx| {
            let count: i64 = ctx.arg("count")?;
            Ok(stream::iter(1..=count))
        })
}

async fn send(service: &GraphQL, req: Request<Body>) -> (StatusCode, http::HeaderMap, Value) {
    let resp = service.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = json::parse_slice(&bytes).expect("valid JSON response");
    (status, headers, body)
}

fn post_json(body: &str) -> Request<Body> {
    Request::post("/graphql")
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/graphql-response+json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn get_uri(uri: &str) -> Request<Body> {
    Request::get(uri)
        .header(ACCEPT, "application/graphql-response+json")
        .body(Body::empty())
        .unwrap()
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// POST & GET APQ protocol end-to-end
// ---------------------------------------------------------------------------

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn apq_post_and_get_exchange_status_codes_and_cache_control() {
    let server = test_server_builder()
        .automatic_persisted_queries(ApqConfig::default())
        .build()
        .unwrap();
    let service = GraphQL::new(server);

    let query = "query Greet($name: String) { hello(name: $name) }";
    let hash = sha256_hex(query.as_bytes());
    let ext_json = format!(r#"{{"persistedQuery":{{"version":1,"sha256Hash":"{hash}"}}}}"#);

    // 1. POST hash-only miss -> 200 OK + Cache-Control: private, no-cache, must-revalidate.
    let (status, headers, body) = send(
        &service,
        post_json(&format!(r#"{{"extensions":{ext_json}}}"#)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(CACHE_CONTROL).unwrap(),
        "private, no-cache, must-revalidate"
    );
    let err = &body
        .as_object()
        .unwrap()
        .get("errors")
        .unwrap()
        .as_list()
        .unwrap()[0];
    assert_eq!(
        err.as_object().unwrap().get("message"),
        Some(&Value::from(PERSISTED_QUERY_NOT_FOUND_MESSAGE))
    );
    assert_eq!(
        err.as_object()
            .unwrap()
            .get("extensions")
            .unwrap()
            .as_object()
            .unwrap()
            .get("code"),
        Some(&Value::from(PERSISTED_QUERY_NOT_FOUND_CODE))
    );

    // 2. GET hash-only miss -> 200 OK + Cache-Control: private, no-cache, must-revalidate.
    let get_miss_uri = format!("/graphql?extensions={}", url_encode(&ext_json));
    let (status, headers, _) = send(&service, get_uri(&get_miss_uri)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(CACHE_CONTROL).unwrap(),
        "private, no-cache, must-revalidate"
    );

    // 3. POST hash mismatch -> 400 Bad Request.
    let bad_body = format!(r#"{{"query":"{{ secret }}","extensions":{ext_json}}}"#);
    let (status, _, body) = send(&service, post_json(&bad_body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err = &body
        .as_object()
        .unwrap()
        .get("errors")
        .unwrap()
        .as_list()
        .unwrap()[0];
    assert_eq!(
        err.as_object().unwrap().get("message"),
        Some(&Value::from(PERSISTED_QUERY_HASH_MISMATCH_MESSAGE))
    );
    assert_eq!(
        err.as_object()
            .unwrap()
            .get("extensions")
            .unwrap()
            .as_object()
            .unwrap()
            .get("code"),
        Some(&Value::from(PERSISTED_QUERY_HASH_MISMATCH_CODE))
    );

    // 4. POST unsupported version -> 400 Bad Request.
    let bad_ver =
        format!(r#"{{"extensions":{{"persistedQuery":{{"version":2,"sha256Hash":"{hash}"}}}}}}"#);
    let (status, _, body) = send(&service, post_json(&bad_ver)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err = &body
        .as_object()
        .unwrap()
        .get("errors")
        .unwrap()
        .as_list()
        .unwrap()[0];
    assert_eq!(
        err.as_object().unwrap().get("message"),
        Some(&Value::from(PERSISTED_QUERY_UNSUPPORTED_VERSION_MESSAGE))
    );

    // 5. POST register with query + hash + variables -> 200 OK with data.
    let reg_body =
        format!(r#"{{"query":"{query}","variables":{{"name":"POST"}},"extensions":{ext_json}}}"#);
    let (status, headers, body) = send(&service, post_json(&reg_body)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(CACHE_CONTROL).is_none());
    assert_eq!(
        body.to_json_string(),
        r#"{"data":{"hello":"Hello, POST!"}}"#
    );

    // 6. GET hash-only hit with variables -> 200 OK with data!
    let vars = r#"{"name":"GET"}"#;
    let get_hit_uri = format!(
        "/graphql?extensions={}&variables={}",
        url_encode(&ext_json),
        url_encode(vars)
    );
    let (status, _, body) = send(&service, get_uri(&get_hit_uri)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.to_json_string(), r#"{"data":{"hello":"Hello, GET!"}}"#);

    // 7. POST hash-only hit -> 200 OK with data!
    let (status, _, body) = send(
        &service,
        post_json(&format!(
            r#"{{"variables":{{"name":"HIT"}},"extensions":{ext_json}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.to_json_string(), r#"{"data":{"hello":"Hello, HIT!"}}"#);
}

#[tokio::test]
async fn persisted_mutation_over_get_is_rejected_with_405() {
    let mut_query = "mutation { bump(n: 41) }";
    let mut_hash = sha256_hex(mut_query.as_bytes());
    let ext_json = format!(r#"{{"persistedQuery":{{"version":1,"sha256Hash":"{mut_hash}"}}}}"#);

    // A) APQ: register mutation over POST, then attempt hash-only GET -> 405 Method Not Allowed.
    let apq_server = test_server_builder()
        .automatic_persisted_queries(ApqConfig::default())
        .build()
        .unwrap();
    let apq_service = GraphQL::new(apq_server);

    let (status, _, body) = send(
        &apq_service,
        post_json(&format!(
            r#"{{"query":"{mut_query}","extensions":{ext_json}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.to_json_string(), r#"{"data":{"bump":42}}"#);

    let (status, headers, _) = send(
        &apq_service,
        get_uri(&format!("/graphql?extensions={}", url_encode(&ext_json))),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers.get(ALLOW).unwrap(), "POST");

    // B) Trusted store allow-list (cold manifest entry!): GET with documentId -> 405 Method Not Allowed.
    let manifest = OperationManifest::new().with_operation("bump-op", mut_query);
    let trusted_server = test_server_builder()
        .trusted_operations(TrustedOperationsConfig::allow_list(manifest))
        .build()
        .unwrap();
    let trusted_service = GraphQL::new(trusted_server);

    let (status, headers, _) = send(&trusted_service, get_uri("/graphql?documentId=bump-op")).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers.get(ALLOW).unwrap(), "POST");

    // POST with the same documentId executes the mutation.
    let (status, _, body) = send(&trusted_service, post_json(r#"{"documentId":"bump-op"}"#)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.to_json_string(), r#"{"data":{"bump":42}}"#);
}

#[tokio::test]
async fn trusted_store_allow_list_over_post_and_get() {
    let mut manifest = OperationManifest::new();
    let q = "query Hi($name: String) { hello(name: $name) }";
    let hash = manifest.insert_hashed(q);

    let server = test_server_builder()
        .trusted_operations(TrustedOperationsConfig::allow_list(manifest))
        .build()
        .unwrap();
    let service = GraphQL::new(server);

    // Arbitrary POST query -> 400 PersistedQueryOnly.
    let (status, _, body) = send(&service, post_json(r#"{"query":"{ secret }"}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err = &body
        .as_object()
        .unwrap()
        .get("errors")
        .unwrap()
        .as_list()
        .unwrap()[0];
    assert_eq!(
        err.as_object().unwrap().get("message"),
        Some(&Value::from(PERSISTED_QUERY_ONLY_MESSAGE))
    );
    assert_eq!(
        err.as_object()
            .unwrap()
            .get("extensions")
            .unwrap()
            .as_object()
            .unwrap()
            .get("code"),
        Some(&Value::from(PERSISTED_QUERY_ONLY_CODE))
    );

    // Unknown documentId -> 400 PERSISTED_QUERY_NOT_IN_LIST + Cache-Control: private, no-cache, must-revalidate.
    let (status, headers, body) = send(&service, get_uri("/graphql?documentId=nope")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        headers.get(CACHE_CONTROL).unwrap(),
        "private, no-cache, must-revalidate"
    );
    let err = &body
        .as_object()
        .unwrap()
        .get("errors")
        .unwrap()
        .as_list()
        .unwrap()[0];
    assert_eq!(
        err.as_object()
            .unwrap()
            .get("extensions")
            .unwrap()
            .as_object()
            .unwrap()
            .get("code"),
        Some(&Value::from(PERSISTED_QUERY_NOT_IN_LIST_CODE))
    );

    // GraphQL-over-HTTP Appendix A GET with `documentId=sha256:<hex>` and variables -> 200 OK.
    let uri = format!(
        "/graphql?documentId=sha256:{hash}&variables={}",
        url_encode(r#"{"name":"AppendixA"}"#)
    );
    let (status, _, body) = send(&service, get_uri(&uri)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.to_json_string(),
        r#"{"data":{"hello":"Hello, AppendixA!"}}"#
    );

    // POST with `documentId` -> 200 OK.
    let (status, _, body) = send(
        &service,
        post_json(&format!(
            r#"{{"documentId":"{hash}","variables":{{"name":"PostId"}}}}"#
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.to_json_string(),
        r#"{"data":{"hello":"Hello, PostId!"}}"#
    );
}

#[tokio::test]
async fn default_off_server_answers_apq_probe_with_persisted_query_not_supported() {
    // Both APQ and trusted store are OFF by default.
    let server = test_server_builder().build().unwrap();
    let service = GraphQL::new(server);

    let hash = sha256_hex(b"{ hello }");
    let body_str =
        format!(r#"{{"extensions":{{"persistedQuery":{{"version":1,"sha256Hash":"{hash}"}}}}}}"#);
    let (status, headers, body) = send(&service, post_json(&body_str)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(CACHE_CONTROL).unwrap(),
        "private, no-cache, must-revalidate"
    );
    let err = &body
        .as_object()
        .unwrap()
        .get("errors")
        .unwrap()
        .as_list()
        .unwrap()[0];
    assert_eq!(
        err.as_object().unwrap().get("message"),
        Some(&Value::from(PERSISTED_QUERY_NOT_SUPPORTED_MESSAGE))
    );
    assert_eq!(
        err.as_object()
            .unwrap()
            .get("extensions")
            .unwrap()
            .as_object()
            .unwrap()
            .get("code"),
        Some(&Value::from(PERSISTED_QUERY_NOT_SUPPORTED_CODE))
    );
}

// ---------------------------------------------------------------------------
// SSE subscription with persisted operations
// ---------------------------------------------------------------------------

#[cfg(feature = "sse")]
#[tokio::test]
async fn sse_subscription_works_with_trusted_allow_list_and_apq() {
    let manifest =
        OperationManifest::new().with_operation("ticks-sub", "subscription { ticks(count: 2) }");
    let server = test_server_builder()
        .trusted_operations(TrustedOperationsConfig::allow_list(manifest))
        .build()
        .unwrap();
    let service = GraphQL::new(server);

    let req = Request::get("/graphql?documentId=ticks-sub")
        .header(ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = service.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        bytes,
        ":\n\n\
         event: next\ndata: {\"data\":{\"ticks\":1}}\n\n\
         event: next\ndata: {\"data\":{\"ticks\":2}}\n\n\
         event: complete\ndata:\n\n"
    );

    // APQ over SSE: miss -> register -> hash-only hit.
    let apq_server = test_server_builder()
        .automatic_persisted_queries(ApqConfig::default())
        .build()
        .unwrap();
    let apq_service = GraphQL::new(apq_server);
    let sub = "subscription { ticks(count: 2) }";
    let hash = sha256_hex(sub.as_bytes());
    let ext = format!(r#"{{"persistedQuery":{{"version":1,"sha256Hash":"{hash}"}}}}"#);

    let miss_req = Request::post("/graphql")
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "text/event-stream")
        .body(Body::from(format!(r#"{{"extensions":{ext}}}"#)))
        .unwrap();
    let miss_resp = apq_service.clone().oneshot(miss_req).await.unwrap();
    let miss_bytes = miss_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        std::str::from_utf8(&miss_bytes)
            .unwrap()
            .contains(PERSISTED_QUERY_NOT_FOUND_CODE)
    );

    let reg_req = Request::post("/graphql")
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "text/event-stream")
        .body(Body::from(format!(
            r#"{{"query":"{sub}","extensions":{ext}}}"#
        )))
        .unwrap();
    let reg_resp = apq_service.clone().oneshot(reg_req).await.unwrap();
    let reg_bytes = reg_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        std::str::from_utf8(&reg_bytes)
            .unwrap()
            .contains(r#"{"data":{"ticks":2}}"#)
    );

    let hit_req = Request::get(format!("/graphql?extensions={}", url_encode(&ext)))
        .header(ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let hit_resp = apq_service.oneshot(hit_req).await.unwrap();
    let hit_bytes = hit_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        hit_bytes,
        ":\n\n\
         event: next\ndata: {\"data\":{\"ticks\":1}}\n\n\
         event: next\ndata: {\"data\":{\"ticks\":2}}\n\n\
         event: complete\ndata:\n\n"
    );
}

#[cfg(feature = "graphiql")]
#[tokio::test]
async fn graphiql_does_not_intercept_persisted_get_requests() {
    let manifest = OperationManifest::new().with_operation("hi", "{ hello }");
    let server = test_server_builder()
        .trusted_operations(TrustedOperationsConfig::allow_list(manifest))
        .build()
        .unwrap();
    let service = GraphQL::new(server);

    // Browser-like Accept header with `documentId` executes GraphQL instead of serving HTML.
    let req = Request::get("/graphql?documentId=hi")
        .header(ACCEPT, "text/html, application/graphql-response+json;q=0.9")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send(&service, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/graphql-response+json")
    );
    assert_eq!(
        body.to_json_string(),
        r#"{"data":{"hello":"Hello, world!"}}"#
    );
}

// ---------------------------------------------------------------------------
// WebSocket (`graphql-transport-ws`) APQ & allow-list subscriptions
// ---------------------------------------------------------------------------

#[cfg(feature = "ws")]
mod ws_persisted {
    use std::time::Duration;

    use artemis_axum::ws::GraphQLWs;
    use artemis_server::{
        ApqConfig, OperationManifest, PERSISTED_QUERY_NOT_FOUND_CODE, PERSISTED_QUERY_ONLY_CODE,
        TrustedOperationsConfig, sha256_hex,
    };
    use axum::extract::ws::Message;
    use futures_core::Stream;
    use futures_sink::Sink;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::sync::mpsc;

    use super::test_server_builder;

    struct InMemSocket {
        rx: mpsc::UnboundedReceiver<Message>,
        tx: mpsc::UnboundedSender<Message>,
    }

    impl Stream for InMemSocket {
        type Item = Result<Message, axum::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx).map(|opt| opt.map(Ok))
        }
    }

    impl Sink<Message> for InMemSocket {
        type Error = axum::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            let _ = self.tx.send(item);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn spawn_ws(
        ws: GraphQLWs,
    ) -> (
        mpsc::UnboundedSender<Message>,
        mpsc::UnboundedReceiver<Message>,
        tokio::task::JoinHandle<()>,
    ) {
        let (c2s_tx, c2s_rx) = mpsc::unbounded_channel();
        let (s2c_tx, s2c_rx) = mpsc::unbounded_channel();
        let socket = InMemSocket {
            rx: c2s_rx,
            tx: s2c_tx,
        };
        let parts = http::Request::get("/graphql/ws")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let task = tokio::spawn(async move { ws.serve(parts, socket).await });
        (c2s_tx, s2c_rx, task)
    }

    async fn recv_text(rx: &mut mpsc::UnboundedReceiver<Message>) -> String {
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("ws recv timeout")
            .expect("ws channel open");
        match msg {
            Message::Text(t) => t.to_string(),
            other => panic!("expected text frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_apq_subscription_miss_register_and_hit() {
        let server = test_server_builder()
            .automatic_persisted_queries(ApqConfig::default())
            .build()
            .unwrap();
        let (tx, mut rx, task) = spawn_ws(GraphQLWs::new(server));

        tx.send(Message::Text(r#"{"type":"connection_init"}"#.into()))
            .unwrap();
        assert_eq!(recv_text(&mut rx).await, r#"{"type":"connection_ack"}"#);

        let sub = "subscription { ticks(count: 2) }";
        let hash = sha256_hex(sub.as_bytes());
        let ext = format!(r#"{{"persistedQuery":{{"version":1,"sha256Hash":"{hash}"}}}}"#);

        // 1. Hash-only subscribe miss -> error frame with PERSISTED_QUERY_NOT_FOUND.
        tx.send(Message::Text(
            format!(r#"{{"id":"1","type":"subscribe","payload":{{"extensions":{ext}}}}}"#).into(),
        ))
        .unwrap();
        let err_frame = recv_text(&mut rx).await;
        assert!(
            err_frame.contains(PERSISTED_QUERY_NOT_FOUND_CODE),
            "unexpected frame: {err_frame}"
        );

        // 2. Register with query + hash -> receives events and complete.
        tx.send(Message::Text(
            format!(
                r#"{{"id":"2","type":"subscribe","payload":{{"query":"{sub}","extensions":{ext}}}}}"#
            )
            .into(),
        ))
        .unwrap();
        assert_eq!(
            recv_text(&mut rx).await,
            r#"{"id":"2","type":"next","payload":{"data":{"ticks":1}}}"#
        );
        assert_eq!(
            recv_text(&mut rx).await,
            r#"{"id":"2","type":"next","payload":{"data":{"ticks":2}}}"#
        );
        assert_eq!(recv_text(&mut rx).await, r#"{"id":"2","type":"complete"}"#);

        // 3. Hash-only hit -> receives events and complete without sending query text!
        tx.send(Message::Text(
            format!(r#"{{"id":"3","type":"subscribe","payload":{{"extensions":{ext}}}}}"#).into(),
        ))
        .unwrap();
        assert_eq!(
            recv_text(&mut rx).await,
            r#"{"id":"3","type":"next","payload":{"data":{"ticks":1}}}"#
        );
        assert_eq!(
            recv_text(&mut rx).await,
            r#"{"id":"3","type":"next","payload":{"data":{"ticks":2}}}"#
        );
        assert_eq!(recv_text(&mut rx).await, r#"{"id":"3","type":"complete"}"#);

        drop(tx);
        let _ = task.await;
    }

    #[tokio::test]
    async fn ws_trusted_allow_list_subscription_with_document_id_and_rejection() {
        let manifest =
            OperationManifest::new().with_operation("ticks-2", "subscription { ticks(count: 2) }");
        let server = test_server_builder()
            .trusted_operations(TrustedOperationsConfig::allow_list(manifest))
            .build()
            .unwrap();
        let (tx, mut rx, task) = spawn_ws(GraphQLWs::new(server));

        tx.send(Message::Text(r#"{"type":"connection_init"}"#.into()))
            .unwrap();
        assert_eq!(recv_text(&mut rx).await, r#"{"type":"connection_ack"}"#);

        // Arbitrary subscription rejected with PersistedQueryOnly error frame.
        tx.send(Message::Text(
            r#"{"id":"bad","type":"subscribe","payload":{"query":"subscription { ticks(count: 1) }"}}"#
                .into(),
        ))
        .unwrap();
        let err_frame = recv_text(&mut rx).await;
        assert!(
            err_frame.contains(PERSISTED_QUERY_ONLY_CODE),
            "unexpected frame: {err_frame}"
        );

        // Allowed subscription via `documentId` streams events.
        tx.send(Message::Text(
            r#"{"id":"ok","type":"subscribe","payload":{"documentId":"ticks-2"}}"#.into(),
        ))
        .unwrap();
        assert_eq!(
            recv_text(&mut rx).await,
            r#"{"id":"ok","type":"next","payload":{"data":{"ticks":1}}}"#
        );
        assert_eq!(
            recv_text(&mut rx).await,
            r#"{"id":"ok","type":"next","payload":{"data":{"ticks":2}}}"#
        );
        assert_eq!(recv_text(&mut rx).await, r#"{"id":"ok","type":"complete"}"#);

        drop(tx);
        let _ = task.await;
    }
}
