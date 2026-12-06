//! End-to-end: boot the example subgraph on an ephemeral loopback port and
//! exercise it over real HTTP/1.1 with a hyper client.

use std::net::SocketAddr;
use std::sync::Arc;

use artemis_core::{Value, json};
use artemis_example_subgraph::{Inventory, USER_HEADER, serve};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::sync::oneshot;

const GQL: &str = "application/graphql-response+json; charset=utf-8";
const JSON: &str = "application/json; charset=utf-8";

struct Subgraph {
    addr: SocketAddr,
    inventory: Arc<Inventory>,
    client: Client<HttpConnector, Full<Bytes>>,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    headers: hyper::HeaderMap,
    body: String,
}

impl Reply {
    fn content_type(&self) -> &str {
        self.headers
            .get("content-type")
            .map_or("", |v| v.to_str().unwrap())
    }

    fn json(&self) -> Value {
        json::parse(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    fn at(&self, path: &[&str]) -> Value {
        let mut v = self.json();
        for key in path {
            v = match key.parse::<usize>() {
                Ok(i) => v.as_list().and_then(|l| l.get(i)).cloned(),
                Err(_) => v.as_object().and_then(|o| o.get(*key)).cloned(),
            }
            .unwrap_or_else(|| panic!("no {key} in {}", self.body));
        }
        v
    }

    fn has_data(&self) -> bool {
        self.json().as_object().unwrap().contains_key("data")
    }
}

impl Subgraph {
    async fn boot() -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let inventory = Inventory::seeded();
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(serve(listener, Arc::clone(&inventory), async {
            let _ = rx.await;
        }));
        Self {
            addr,
            inventory,
            client: Client::builder(TokioExecutor::new()).build_http(),
            shutdown: Some(tx),
            task: Some(task),
        }
    }

    async fn send(&self, request: Request<Full<Bytes>>) -> Reply {
        let response = self.client.request(request).await.expect("HTTP request");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            headers,
            body: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn post(&self, body: &str, headers: &[(&str, &str)]) -> Reply {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri(format!("http://{}/graphql", self.addr))
            .header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        self.send(b.body(Full::from(body.to_owned())).unwrap())
            .await
    }

    async fn get(&self, query_string: &str, headers: &[(&str, &str)]) -> Reply {
        let mut b = Request::builder()
            .method(Method::GET)
            .uri(format!("http://{}/graphql?{query_string}", self.addr));
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        self.send(b.body(Full::default()).unwrap()).await
    }

    /// POST a query with variables, accepting application/graphql-response+json.
    async fn query(&self, query: &str, variables: &str, headers: &[(&str, &str)]) -> Reply {
        let body = format!(
            "{{\"query\":{},\"variables\":{variables}}}",
            Value::from(query).to_json_string()
        );
        let mut all = vec![("accept", "application/graphql-response+json")];
        all.extend_from_slice(headers);
        self.post(&body, &all).await
    }

    async fn stop(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap().unwrap();
    }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[tokio::test]
async fn query_with_dataloader_and_custom_scalar() {
    let sg = Subgraph::boot().await;
    let before = sg.inventory.warehouse_batches();
    let r = sg
        .query(
            "{ products { sku name stock updatedAt warehouse { code city } } }",
            "null",
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.content_type(), GQL);
    assert!(r.headers.contains_key("content-length"));
    assert_eq!(r.at(&["data", "products"]).as_list().unwrap().len(), 4);
    assert_eq!(
        r.at(&["data", "products", "0"]).to_json_string(),
        r#"{"sku":"apollo-1","name":"Lunar Module","stock":3,"updatedAt":"2024-01-01T00:00:00Z","warehouse":{"code":"HOU","city":"Houston"}}"#
    );
    // Four products, two warehouses: one batch for the whole level.
    assert_eq!(sg.inventory.warehouse_batches() - before, 1);

    // The scalar parses input too.
    let r = sg
        .query(
            "query($s: DateTime) { products(updatedSince: $s) { sku } }",
            r#"{"s":"2024-01-03T00:00:00Z"}"#,
            &[],
        )
        .await;
    assert_eq!(
        r.at(&["data", "products"]).to_json_string(),
        r#"[{"sku":"artemis-2"},{"sku":"gemini-7"}]"#
    );
    let r = sg
        .query(
            "query($s: DateTime) { products(updatedSince: $s) { sku } }",
            r#"{"s":"yesterday"}"#,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        r.at(&["errors", "0", "message"])
            .as_str()
            .unwrap()
            .contains("RFC 3339"),
        "{}",
        r.body
    );
    sg.stop().await;
}

#[tokio::test]
async fn mutation_with_context_and_mapped_errors() {
    let sg = Subgraph::boot().await;
    let restock =
        "mutation($sku: ID!, $q: Int!) { restock(sku: $sku, quantity: $q) { sku stock } }";

    // Without the header: an UNAUTHENTICATED field error (data is null).
    let r = sg.query(restock, r#"{"sku":"artemis-2","q":5}"#, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.at(&["data"]), Value::Null);
    assert_eq!(
        r.at(&["errors", "0", "extensions", "code"]),
        Value::from("UNAUTHENTICATED")
    );

    let user = [(USER_HEADER, "ada")];
    let r = sg
        .query(restock, r#"{"sku":"artemis-2","q":5}"#, &user)
        .await;
    assert_eq!(
        r.body,
        r#"{"data":{"restock":{"sku":"artemis-2","stock":5}}}"#
    );
    let r = sg
        .query(
            "{ me { id } product(sku: \"artemis-2\") { stock } }",
            "null",
            &user,
        )
        .await;
    assert_eq!(
        r.body,
        r#"{"data":{"me":{"id":"ada"},"product":{"stock":5}}}"#
    );

    // Domain errors are mapped to codes; their messages are public.
    for (vars, code, message) in [
        (
            r#"{"sku":"nope","q":1}"#,
            "NOT_FOUND",
            "no product with SKU \"nope\"",
        ),
        (
            r#"{"sku":"apollo-1","q":0}"#,
            "BAD_USER_INPUT",
            "quantity must be positive, got 0",
        ),
    ] {
        let r = sg.query(restock, vars, &user).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.at(&["errors", "0", "message"]), Value::from(message));
        assert_eq!(
            r.at(&["errors", "0", "extensions", "code"]),
            Value::from(code)
        );
        assert_eq!(
            r.at(&["errors", "0", "path"]).to_json_string(),
            r#"["restock"]"#
        );
    }

    // The context hook can reject.
    let r = sg
        .query("{ me { id } }", "null", &[(USER_HEADER, " ")])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    sg.stop().await;
}

#[tokio::test]
async fn federation_service_and_entities() {
    let sg = Subgraph::boot().await;
    let r = sg.query("{ _service { sdl } }", "null", &[]).await;
    let sdl = r.at(&["data", "_service", "sdl"]);
    let sdl = sdl.as_str().unwrap();
    assert!(
        sdl.contains("@link(url: \"https://specs.apollo.dev/federation/v2.3\""),
        "{sdl}"
    );
    assert!(sdl.contains("type Product @key(fields: \"sku\")"), "{sdl}");
    assert!(sdl.contains("scalar DateTime"), "{sdl}");
    assert!(!sdl.contains("_entities"), "{sdl}");

    let before = sg.inventory.product_batches();
    let r = sg
        .query(
            "query($r: [_Any!]!) { _entities(representations: $r) { ... on Product { sku name warehouse { city } } } }",
            r#"{"r":[{"__typename":"Product","sku":"gemini-7"},{"__typename":"Product","sku":"missing"},{"__typename":"Product","sku":"apollo-1"}]}"#,
            &[],
        )
        .await;
    assert_eq!(
        r.body,
        r#"{"data":{"_entities":[{"sku":"gemini-7","name":"Gemini Capsule","warehouse":{"city":"Houston"}},null,{"sku":"apollo-1","name":"Lunar Module","warehouse":{"city":"Houston"}}]}}"#
    );
    // Three representations, one batch.
    assert_eq!(sg.inventory.product_batches() - before, 1);

    let r = sg
        .query(
            "query($r: [_Any!]!) { _entities(representations: $r) { ... on Product { sku } } }",
            r#"{"r":[{"__typename":"Product"}]}"#,
            &[],
        )
        .await;
    assert_eq!(
        r.at(&["errors", "0", "extensions", "code"]),
        Value::from("BAD_USER_INPUT"),
        "{}",
        r.body
    );
    sg.stop().await;
}

#[tokio::test]
async fn get_requests() {
    let sg = Subgraph::boot().await;
    let r = sg
        .get(
            &format!(
                "query={}&variables={}",
                enc("query($sku: ID!) { product(sku: $sku) { name } }"),
                enc(r#"{"sku":"artemis-1"}"#)
            ),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.content_type(), JSON);
    assert_eq!(r.body, r#"{"data":{"product":{"name":"Orion Capsule"}}}"#);

    let r = sg
        .get(
            &format!(
                "query={}",
                enc("mutation { restock(sku: \"apollo-1\", quantity: 1) { stock } }")
            ),
            &[(USER_HEADER, "ada")],
        )
        .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers["allow"], "POST");
    // The mutation did not run.
    let r = sg
        .query("{ product(sku: \"apollo-1\") { stock } }", "null", &[])
        .await;
    assert_eq!(r.body, r#"{"data":{"product":{"stock":3}}}"#);
    sg.stop().await;
}

#[tokio::test]
async fn both_response_media_types() {
    let sg = Subgraph::boot().await;
    let invalid = r#"{"query":"{ product { sku } }"}"#; // missing required argument
    let r = sg
        .post(invalid, &[("accept", "application/graphql-response+json")])
        .await;
    assert_eq!((r.status, r.content_type()), (StatusCode::BAD_REQUEST, GQL));
    assert!(!r.has_data(), "{}", r.body);
    // A request error is 4xx for legacy clients too, labelled
    // application/graphql-response+json (GraphQL-over-HTTP draft §5.1, §5.4).
    let r = sg.post(invalid, &[("accept", "application/json")]).await;
    assert_eq!((r.status, r.content_type()), (StatusCode::BAD_REQUEST, GQL));
    assert!(!r.has_data(), "{}", r.body);
    let r = sg.post(invalid, &[]).await;
    assert_eq!((r.status, r.content_type()), (StatusCode::BAD_REQUEST, GQL));

    let ok = r#"{"query":"{ product(sku: \"apollo-1\") { sku } }"}"#;
    for (accept, ct) in [
        ("application/graphql-response+json", GQL),
        ("application/json", JSON),
        (
            "application/graphql-response+json, application/json;q=0.9",
            GQL,
        ),
    ] {
        let r = sg.post(ok, &[("accept", accept)]).await;
        assert_eq!((r.status, r.content_type()), (StatusCode::OK, ct));
    }

    let r = sg
        .post("{", &[("accept", "application/graphql-response+json")])
        .await;
    assert_eq!((r.status, r.content_type()), (StatusCode::BAD_REQUEST, GQL));
    let r = sg.post(ok, &[("accept", "text/plain")]).await;
    assert_eq!(r.status, StatusCode::NOT_ACCEPTABLE);
    sg.stop().await;
}

#[tokio::test]
async fn health_and_routing() {
    let sg = Subgraph::boot().await;
    let req = Request::get(format!("http://{}/health", sg.addr))
        .body(Full::default())
        .unwrap();
    assert_eq!(sg.send(req).await.body, "ok");
    let req = Request::get(format!("http://{}/nope", sg.addr))
        .body(Full::default())
        .unwrap();
    assert_eq!(sg.send(req).await.status, StatusCode::NOT_FOUND);
    sg.stop().await;
}

/// Compose the subgraph's `_service { sdl }` with Apollo's `rover` into a
/// supergraph. Not run by default: needs `rover` on `PATH` (and network
/// access the first time, to download the composition plugin). Run with
/// `cargo test -p artemis-example-subgraph --test end_to_end -- --ignored`.
#[tokio::test]
#[ignore = "requires the `rover` CLI and network access to download composition"]
async fn rover_composes() {
    let sg = Subgraph::boot().await;
    let r = sg.query("{ _service { sdl } }", "null", &[]).await;
    let sdl = r
        .at(&["data", "_service", "sdl"])
        .as_str()
        .unwrap()
        .to_owned();
    let dir = std::env::temp_dir().join(format!("artemis-example-compose-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let sdl_path = dir.join("inventory.graphql");
    std::fs::write(&sdl_path, sdl).expect("write sdl");
    let config = format!(
        "federation_version: =2.3.2\nsubgraphs:\n  inventory:\n    routing_url: http://{}/graphql\n    schema:\n      file: {}\n",
        sg.addr,
        sdl_path.display()
    );
    let config_path = dir.join("supergraph.yaml");
    std::fs::write(&config_path, config).expect("write config");
    let output = std::process::Command::new("rover")
        .args([
            "supergraph",
            "compose",
            "--elv2-license",
            "accept",
            "--config",
        ])
        .arg(&config_path)
        .output()
        .expect("run rover");
    assert!(
        output.status.success(),
        "rover supergraph compose failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let supergraph = String::from_utf8_lossy(&output.stdout);
    assert!(supergraph.contains("join__Graph"));
    assert!(supergraph.contains("INVENTORY"));
    sg.stop().await;
}
