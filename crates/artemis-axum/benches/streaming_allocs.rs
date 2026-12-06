//! Deterministic allocations per streamed frame, and memory per idle
//! connection and per idle operation, for `graphql-transport-ws` and
//! GraphQL over SSE (in process), against pulling straight from
//! `Server::subscribe`.
//!
//! - **Per frame**: a `count(to: 2000)` subscription read to the end,
//!   minus a `count(to: 1000)` one, divided by 1,000: setup and teardown
//!   cancel out, leaving what each further frame costs (the source's item,
//!   executing the selection, encoding, framing, and the harness's own
//!   receive).
//! - **Idle memory**: live heap bytes held by 1,000 open, acknowledged WS
//!   connections (no operation), by 100 open `feed` operations on one
//!   connection, and by 1,000 open SSE responses, divided by the count.
//!   The in-process socket's buffers (and the harness's client halves) are
//!   included; kernel socket buffers of a real connection are not.
//!
//! Run with:
//! `cargo bench -p artemis-axum --features ws --bench streaming_allocs`

mod stream;

use std::hint::black_box;
use std::time::Duration;

use artemis_axum::ws::GraphQLWs;
use artemis_axum::{GraphQL, Shutdown};
use artemis_bench::alloc::{
    AllocReport, AllocSnapshot, CountingAllocator, measure_allocs, print_alloc_table,
};
use artemis_server::Server;
use stream::fixtures::{self, Probe};
use stream::{direct_all, is_complete, sse_open, subscribe, wait_feeds, ws_connect, ws_text};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

const SHORT: u64 = 1_000;
const LONG: u64 = 2_000;
const LARGE_SHORT: u64 = 100;
const LARGE_LONG: u64 = 200;
const LARGE_ITEMS: u64 = 100;
const IDLE_CONNECTIONS: usize = 1_000;
const IDLE_OPERATIONS: usize = 100;

type Run<'a> = Box<dyn Fn(&str) -> usize + 'a>;

fn count(to: u64) -> String {
    format!("subscription {{ count(to: {to}) }}")
}

fn items(to: u64) -> String {
    format!("subscription {{ items(to: {to}, size: {LARGE_ITEMS}) {{ id name price tags }} }}")
}

/// `long` minus `short`, field by field.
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

#[allow(clippy::cast_precision_loss, clippy::cast_possible_wrap)]
fn per(before: AllocSnapshot, after: AllocSnapshot, n: usize) -> f64 {
    (after.live_bytes as i64 - before.live_bytes as i64) as f64 / n as f64
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (server, probe) = fixtures::server();
    let ws = GraphQLWs::new(server.clone()).max_operations(IDLE_OPERATIONS);
    let http = GraphQL::new(server.clone()).sse_keep_alive(None);
    let (short_q, long_q) = (count(SHORT), count(LONG));

    // Warm up (lazy statics, the runtime's task slabs, the plan cache).
    for _ in 0..3 {
        rt.block_on(direct_all(&server, &long_q, true));
        rt.block_on(ws_all(&ws, &long_q));
        rt.block_on(sse_all(&http, &long_q));
    }

    let runs: [(&str, Run<'_>); 4] = [
        (
            "Server::subscribe (pull)",
            Box::new(|q| rt.block_on(direct_all(&server, q, false))),
        ),
        (
            "Server::subscribe (pull + JSON)",
            Box::new(|q| rt.block_on(direct_all(&server, q, true))),
        ),
        (
            "WebSocket in process",
            Box::new(|q| rt.block_on(ws_all(&ws, q))),
        ),
        (
            "SSE in process",
            Box::new(|q| rt.block_on(sse_all(&http, q))),
        ),
    ];
    let mut rows = Vec::new();
    for (name, run) in &runs {
        let (n, short) = measure_allocs(|| black_box(run(&short_q)));
        assert_eq!(n as u64, SHORT, "{name}");
        let (n, long) = measure_allocs(|| black_box(run(&long_q)));
        assert_eq!(n as u64, LONG, "{name}");
        rows.push((*name, LONG - SHORT, minus(long, short)));
    }
    println!("\n=== per streamed frame: count(to: {LONG}) minus count(to: {SHORT}) ===");
    print_alloc_table(&rows);

    let (large_short, large_long) = (items(LARGE_SHORT), items(LARGE_LONG));
    let mut large_rows = Vec::new();
    for (name, run) in &runs {
        // Warm up large frame plan.
        black_box(run(&large_short));
        let (n, short) = measure_allocs(|| black_box(run(&large_short)));
        assert_eq!(n as u64, LARGE_SHORT, "{name} (large)");
        let (n, long) = measure_allocs(|| black_box(run(&large_long)));
        assert_eq!(n as u64, LARGE_LONG, "{name} (large)");
        large_rows.push((*name, LARGE_LONG - LARGE_SHORT, minus(long, short)));
    }
    println!(
        "\n=== per large streamed frame (100 items): items(to: {LARGE_LONG}) minus items(to: {LARGE_SHORT}) ==="
    );
    print_alloc_table(&large_rows);

    // Control and operation setup/teardown allocs on an open WS connection.
    let mut ctrl_rows = Vec::new();
    {
        let client = rt.block_on(ws_connect(&ws, 16));
        // Warm up.
        for _ in 0..3 {
            rt.block_on(async {
                client.send_text(r#"{"type":"ping"}"#);
                black_box(ws_text(&client).await);
            });
        }
        let ((), ping_rep) = measure_allocs(|| {
            rt.block_on(async {
                for _ in 0..100 {
                    client.send_text(r#"{"type":"ping"}"#);
                    black_box(ws_text(&client).await);
                }
            });
        });
        ctrl_rows.push(("WebSocket in process: ping -> pong", 100, ping_rep));

        let sub = subscribe("1", "{ hello }");
        for _ in 0..3 {
            rt.block_on(async {
                client.send_text(&sub);
                black_box(ws_text(&client).await);
                black_box(ws_text(&client).await);
            });
        }
        let ((), sub_rep) = measure_allocs(|| {
            rt.block_on(async {
                for _ in 0..100 {
                    client.send_text(&sub);
                    black_box(ws_text(&client).await);
                    black_box(ws_text(&client).await);
                }
            });
        });
        ctrl_rows.push(("WebSocket in process: subscribe { hello }", 100, sub_rep));
        drop(client);
    }
    println!("\n=== incoming control & single-result operation (per op, open connection) ===");
    print_alloc_table(&ctrl_rows);

    println!("\n=== memory held while idle (live heap bytes) ===");
    rt.block_on(idle(&server, &probe, &ws, &http));
}

async fn idle(server: &Server, probe: &Probe, ws: &GraphQLWs, http: &GraphQL) {
    {
        let before = AllocSnapshot::current();
        let mut clients = Vec::with_capacity(IDLE_CONNECTIONS);
        for _ in 0..IDLE_CONNECTIONS {
            clients.push(ws_connect(ws, 16).await);
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let after = AllocSnapshot::current();
        println!(
            "{:<52} {:>10.0} bytes",
            "WebSocket in process, per idle connection",
            per(before, after, IDLE_CONNECTIONS)
        );
        drop(clients);
        for _ in 0..IDLE_CONNECTIONS * 2 {
            tokio::task::yield_now().await;
        }

        let client = ws_connect(ws, 128).await;
        let before = AllocSnapshot::current();
        for i in 0..IDLE_OPERATIONS {
            client.send_text(&subscribe(&i.to_string(), "subscription { feed }"));
        }
        wait_feeds(probe, IDLE_OPERATIONS).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let after = AllocSnapshot::current();
        println!(
            "{:<52} {:>10.0} bytes",
            "WebSocket in process, per idle `feed` operation",
            per(before, after, IDLE_OPERATIONS)
        );
        drop(client);
        wait_feeds(probe, 0).await;

        let before = AllocSnapshot::current();
        let mut streams = Vec::with_capacity(IDLE_CONNECTIONS);
        for _ in 0..IDLE_CONNECTIONS {
            let mut sse = sse_open(http, "subscription { feed }").await;
            sse.opened().await;
            streams.push(sse);
        }
        wait_feeds(probe, IDLE_CONNECTIONS).await;
        let after = AllocSnapshot::current();
        println!(
            "{:<52} {:>10.0} bytes",
            "SSE in process, per idle `feed` response",
            per(before, after, IDLE_CONNECTIONS)
        );
        drop(streams);
        wait_feeds(probe, 0).await;

        let before = AllocSnapshot::current();
        let mut direct = Vec::with_capacity(IDLE_CONNECTIONS);
        for _ in 0..IDLE_CONNECTIONS {
            direct.push(
                server
                    .subscribe(artemis_server::Request::new("subscription { feed }"))
                    .await
                    .unwrap(),
            );
        }
        let after = AllocSnapshot::current();
        println!(
            "{:<52} {:>10.0} bytes",
            "Server::subscribe, per idle `feed` stream",
            per(before, after, IDLE_CONNECTIONS)
        );
        drop(direct);
        wait_feeds(probe, 0).await;
    }
    idle_prod(server, probe).await;
}

async fn idle_prod(server: &Server, probe: &Probe) {
    // Idle memory with keep-alive and graceful shutdown armed.
    let shutdown = Shutdown::new();
    let ws_prod = GraphQLWs::new(server.clone())
        .keep_alive(Some(Duration::from_secs(30)))
        .shutdown(shutdown.clone());
    let http_prod = GraphQL::new(server.clone())
        .sse_keep_alive(Some(Duration::from_secs(12)))
        .shutdown(shutdown);

    let before = AllocSnapshot::current();
    let mut clients = Vec::with_capacity(IDLE_CONNECTIONS);
    for _ in 0..IDLE_CONNECTIONS {
        clients.push(ws_connect(&ws_prod, 16).await);
    }
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let after = AllocSnapshot::current();
    println!(
        "{:<52} {:>10.0} bytes",
        "WebSocket in process (keep_alive+shutdown), /conn",
        per(before, after, IDLE_CONNECTIONS)
    );
    drop(clients);
    for _ in 0..IDLE_CONNECTIONS * 2 {
        tokio::task::yield_now().await;
    }

    let before = AllocSnapshot::current();
    let mut streams = Vec::with_capacity(IDLE_CONNECTIONS);
    for _ in 0..IDLE_CONNECTIONS {
        let mut sse = sse_open(&http_prod, "subscription { feed }").await;
        sse.opened().await;
        streams.push(sse);
    }
    wait_feeds(probe, IDLE_CONNECTIONS).await;
    let after = AllocSnapshot::current();
    println!(
        "{:<52} {:>10.0} bytes",
        "SSE in process (keep_alive+shutdown), /response",
        per(before, after, IDLE_CONNECTIONS)
    );
    drop(streams);
    wait_feeds(probe, 0).await;
}
