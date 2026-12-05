//! End-to-end: boot the codegen-based subgraph on an ephemeral loopback port
//! and exercise it over HTTP/1.1 (the request-level equivalence with the
//! hand-written subgraph is in `equivalence.rs`).

use std::sync::Arc;

use artemis_core::{Value, json};
use artemis_example_subgraph_codegen::{Inventory, USER_HEADER, serve};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use tokio::sync::oneshot;

async fn post(
    client: &Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
    addr: std::net::SocketAddr,
    query: &str,
    variables: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, String) {
    let body = format!(
        "{{\"query\":{},\"variables\":{variables}}}",
        Value::from(query).to_json_string()
    );
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{addr}/graphql"))
        .header("content-type", "application/json")
        .header("accept", "application/graphql-response+json");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let response = client
        .request(b.body(Full::from(body)).unwrap())
        .await
        .expect("HTTP request");
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn serves_queries_mutations_and_entities_over_http() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let inventory = Inventory::seeded();
    let (tx, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(serve(listener, Arc::clone(&inventory), async {
        let _ = rx.await;
    }));
    let client = Client::builder(TokioExecutor::new()).build_http();

    let (status, body) = post(
        &client,
        addr,
        "{ products(first: 1) { sku updatedAt warehouse { city } } }",
        "null",
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        r#"{"data":{"products":[{"sku":"apollo-1","updatedAt":"2024-01-01T00:00:00Z","warehouse":{"city":"Houston"}}]}}"#
    );

    let restock = "mutation { restock(sku: \"artemis-2\", quantity: 2) { stock } }";
    let (_, body) = post(&client, addr, restock, "null", &[]).await;
    let errors = json::parse(&body).unwrap();
    assert!(body.contains("UNAUTHENTICATED"), "{errors:?}");
    let (_, body) = post(&client, addr, restock, "null", &[(USER_HEADER, "ada")]).await;
    assert_eq!(body, r#"{"data":{"restock":{"stock":2}}}"#);

    let before = inventory.product_batches();
    let (_, body) = post(
        &client,
        addr,
        "query($r: [_Any!]!) { _entities(representations: $r) { ... on Product { sku stock } } }",
        r#"{"r":[{"__typename":"Product","sku":"artemis-2"},{"__typename":"Product","sku":"gemini-7"}]}"#,
        &[],
    )
    .await;
    assert_eq!(
        body,
        r#"{"data":{"_entities":[{"sku":"artemis-2","stock":2},{"sku":"gemini-7","stock":2}]}}"#
    );
    assert_eq!(inventory.product_batches() - before, 1);

    let (status, _) = post(
        &client,
        addr,
        "{ me { id } }",
        "null",
        &[(USER_HEADER, " ")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let _ = tx.send(());
    task.await.unwrap().unwrap();
}
