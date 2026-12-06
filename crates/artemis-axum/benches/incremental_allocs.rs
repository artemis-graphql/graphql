//! Deterministic per-payload allocations for incremental delivery over
//! `multipart/mixed`, GraphQL over SSE, and `graphql-transport-ws` (in
//! process), against pulling the same payloads straight from
//! `Server::execute_incremental`.
//!
//! - **Per streamed payload**: `numbers(n: 2000)` minus `numbers(n: 1000)`
//!   divided by 1,000 (and `items(n: 200)` minus `items(n: 100)` divided by
//!   100), so request setup and teardown cancel out.
//! - **Whole `@defer` request**: `{ hello ... @defer { slow } }` across
//!   merged JSON, multipart, SSE and WebSocket.
//!
//! Run with:
//! `cargo bench -p artemis-axum --features ws --bench incremental_allocs`

mod stream;

use std::hint::black_box;

use artemis_axum::GraphQL;
use artemis_axum::ws::GraphQLWs;
use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};
use artemis_server::{Request, Server, Value, stream as server_stream};
use axum::body::Body;
use http_body_util::BodyExt;
use stream::{is_complete, sse_open, subscribe, ws_connect, ws_text};
use tower::ServiceExt;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

const SDL: &str = r"
type Item { id: ID! name: String! }
type Query {
  hello: String!
  slow: String!
  numbers(n: Int!): [Int!]!
  items(n: Int!): [Item!]!
}
";

const SHORT: u64 = 1_000;
const LONG: u64 = 2_000;
const OBJ_SHORT: u64 = 100;
const OBJ_LONG: u64 = 200;

type Run<'a> = Box<dyn Fn(&str) -> usize + 'a>;

fn server() -> Server {
    Server::builder()
        .sdl(SDL)
        .incremental_delivery(true)
        .query("hello", |_| Ok("world"))
        .query("slow", |_| Ok("later"))
        .list_stream("Query", "numbers", |ctx| {
            let n: i64 = ctx.arg("n")?;
            Ok(server_stream::iter(0..n))
        })
        .list_stream("Query", "items", |ctx| {
            let n: i64 = ctx.arg("n")?;
            Ok(server_stream::iter((0..n).map(|i| {
                Value::object([
                    ("id", Value::String(i.to_string())),
                    ("name", Value::String(format!("item {i}"))),
                ])
            })))
        })
        .build()
        .expect("valid server")
}

fn minus(long: AllocReport, short: AllocReport) -> AllocReport {
    AllocReport {
        allocs: long.allocs.saturating_sub(short.allocs),
        deallocs: long.deallocs.saturating_sub(short.deallocs),
        reallocs: long.reallocs.saturating_sub(short.reallocs),
        bytes_allocated: long.bytes_allocated.saturating_sub(short.bytes_allocated),
        bytes_deallocated: long
            .bytes_deallocated
            .saturating_sub(short.bytes_deallocated),
        peak_live_bytes: long.peak_live_bytes.saturating_sub(short.peak_live_bytes),
        net_live_bytes: long.net_live_bytes - short.net_live_bytes,
    }
}

async fn direct_all(server: &Server, query: &str, encode: bool) -> usize {
    let mut payloads = server
        .execute_incremental(Request::new(query))
        .await
        .unwrap();
    let mut n = 0;
    while let Some(payload) = payloads.next().await {
        if encode {
            black_box(payload.to_json_string());
        } else {
            black_box(&payload);
        }
        n += 1;
    }
    n
}

async fn multipart_all(http: &GraphQL, query: &str) -> usize {
    let req = http::Request::post("/graphql")
        .header("content-type", "application/json")
        .header("accept", "multipart/mixed")
        .body(Body::from(format!(r#"{{"query":"{query}"}}"#)))
        .unwrap();
    let response = http.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let mut parts = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.expect("multipart frame");
        if let Ok(data) = frame.into_data() {
            if data.starts_with(b"\r\n---\r\n") {
                parts += 1;
            }
            black_box(data);
        }
    }
    parts
}

async fn sse_all(http: &GraphQL, query: &str) -> usize {
    let mut sse = sse_open(http, query).await;
    let mut n = 0;
    while let Some(event) = sse.event().await {
        if !event.starts_with(b"event: complete") {
            n += 1;
        }
    }
    n
}

async fn ws_all(ws: &GraphQLWs, query: &str) -> usize {
    let client = ws_connect(ws, 64).await;
    client.send_text(&subscribe("1", query));
    let mut n = 0;
    loop {
        let frame = ws_text(&client).await;
        if is_complete(frame.to_text().unwrap()) {
            return n;
        }
        n += 1;
    }
}

async fn merged_json(http: &GraphQL, query: &str) -> usize {
    let req = http::Request::post("/graphql")
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(Body::from(format!(r#"{{"query":"{query}"}}"#)))
        .unwrap();
    let response = http.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), 200);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    black_box(bytes.len())
}

#[allow(clippy::too_many_lines)]
fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = server();
    let ws = GraphQLWs::new(server.clone()).max_operations(100);
    let http = GraphQL::new(server.clone()).sse_keep_alive(None);

    let short_num = format!("{{ numbers(n: {SHORT}) @stream(initialCount: 0) }}");
    let long_num = format!("{{ numbers(n: {LONG}) @stream(initialCount: 0) }}");
    let short_obj = format!("{{ items(n: {OBJ_SHORT}) @stream(initialCount: 0) {{ id name }} }}");
    let long_obj = format!("{{ items(n: {OBJ_LONG}) @stream(initialCount: 0) {{ id name }} }}");

    // Warm up.
    for _ in 0..2 {
        rt.block_on(direct_all(&server, &short_num, true));
        rt.block_on(multipart_all(&http, &short_num));
        rt.block_on(sse_all(&http, &short_num));
        rt.block_on(ws_all(&ws, &short_num));
    }

    let runs: [(&str, Run<'_>); 5] = [
        (
            "Server::execute_incremental (pull)",
            Box::new(|q| rt.block_on(direct_all(&server, q, false))),
        ),
        (
            "Server::execute_incremental (pull + JSON)",
            Box::new(|q| rt.block_on(direct_all(&server, q, true))),
        ),
        (
            "Multipart in process",
            Box::new(|q| rt.block_on(multipart_all(&http, q))),
        ),
        (
            "SSE in process",
            Box::new(|q| rt.block_on(sse_all(&http, q))),
        ),
        (
            "WebSocket in process",
            Box::new(|q| rt.block_on(ws_all(&ws, q))),
        ),
    ];

    let mut num_rows = Vec::new();
    for (name, run) in &runs {
        let (n_s, short) = measure_allocs(|| black_box(run(&short_num)));
        let (n_l, long) = measure_allocs(|| black_box(run(&long_num)));
        assert_eq!((n_l - n_s) as u64, LONG - SHORT, "{name}");
        num_rows.push((*name, LONG - SHORT, minus(long, short)));
    }
    println!("\n=== per streamed scalar payload: numbers(n: {LONG}) minus numbers(n: {SHORT}) ===");
    print_alloc_table(&num_rows);

    let mut obj_rows = Vec::new();
    for (name, run) in &runs {
        black_box(run(&short_obj));
        let (n_s, short) = measure_allocs(|| black_box(run(&short_obj)));
        let (n_l, long) = measure_allocs(|| black_box(run(&long_obj)));
        assert_eq!((n_l - n_s) as u64, OBJ_LONG - OBJ_SHORT, "{name} (obj)");
        obj_rows.push((*name, OBJ_LONG - OBJ_SHORT, minus(long, short)));
    }
    println!(
        "\n=== per streamed object payload: items(n: {OBJ_LONG}) minus items(n: {OBJ_SHORT}) ==="
    );
    print_alloc_table(&obj_rows);

    let deferred = "{ hello ... @defer { slow } }";
    let mut defer_rows = Vec::new();
    let (_, r) = measure_allocs(|| black_box(rt.block_on(server.execute(Request::new(deferred)))));
    defer_rows.push(("Server::execute (merged)", 1, r));

    let (_, r) = measure_allocs(|| black_box(rt.block_on(direct_all(&server, deferred, false))));
    defer_rows.push(("Server::execute_incremental (pull)", 1, r));

    let (_, r) = measure_allocs(|| black_box(rt.block_on(merged_json(&http, deferred))));
    defer_rows.push(("HTTP merged JSON", 1, r));

    let (_, r) = measure_allocs(|| black_box(rt.block_on(multipart_all(&http, deferred))));
    defer_rows.push(("Multipart in process", 1, r));

    let (_, r) = measure_allocs(|| black_box(rt.block_on(sse_all(&http, deferred))));
    defer_rows.push(("SSE in process", 1, r));

    let (_, r) = measure_allocs(|| black_box(rt.block_on(ws_all(&ws, deferred))));
    defer_rows.push(("WebSocket in process", 1, r));

    println!("\n=== whole @defer request: {{ hello ... @defer {{ slow }} }} ===");
    print_alloc_table(&defer_rows);
}
