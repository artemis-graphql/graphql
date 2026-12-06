//! Streaming transports: throughput, per-frame latency, connection setup,
//! scale and a slow consumer, for `graphql-transport-ws` and GraphQL over
//! SSE, in process and over loopback, against pulling straight from
//! `Server::subscribe`.
//!
//! - **Throughput**: `subscription { count(to: N) }` (every event ready at
//!   once) read to the end; frames per second.
//! - **Per-frame latency**: one `feed` subscription; publish one event,
//!   wait for its frame, repeat (hdrhistogram p50/p95/p99/p99.9).
//! - **Setup**: in process, a connection to `connection_ack` / an event
//!   stream to its opening comment; over loopback including TCP connect
//!   and the HTTP upgrade.
//! - **Scale**: 1,000 connections with one `feed` subscription each, and
//!   100 `feed` operations on one connection: time from one publish until
//!   every client has its frame.
//! - **Slow consumer**: a `forever` subscription read slowly, then not at
//!   all: how far the source runs ahead of the client (the backpressure
//!   policy bounds it by the socket's buffers, not by memory).
//!
//! Memory and allocations are in `streaming_allocs` (a counting allocator
//! would skew these timings).
//!
//! Run with:
//! `cargo bench -p artemis-axum --features ws --bench streaming`

mod stream;

use std::sync::Arc;
use std::time::{Duration, Instant};

use artemis_axum::GraphQL;
use artemis_axum::ws::GraphQLWs;
use artemis_bench::latency::{LatencyRecorder, LatencySummary, print_latency_table};
use artemis_server::{Request, Server};
use stream::fixtures::{self, Probe};
use stream::{
    SseReader, direct_all, http_client, is_complete, serve_loopback, sse_loopback, sse_open,
    subscribe, wait_feeds, ws_connect, ws_loopback, ws_loopback_frame, ws_loopback_send, ws_text,
};

const THROUGHPUT_FRAMES: i64 = 50_000;
const LARGE_FRAMES: i64 = 2_000;
const LARGE_ITEMS: i64 = 100;
const LATENCY_SAMPLES: usize = 10_000;
const LOOPBACK_SAMPLES: usize = 3_000;
const SETUP_SAMPLES: usize = 2_000;
const LOOPBACK_SETUP_SAMPLES: usize = 300;
const CONTROL_SAMPLES: usize = 10_000;
const CHURN_SAMPLES: usize = 2_000;
const CONNECTIONS: usize = 1_000;
const OPERATIONS: usize = 100;
const FAN_OUT_ROUNDS: usize = 50;

struct Bench {
    server: Server,
    probe: Arc<Probe>,
    ws: GraphQLWs,
    http: GraphQL,
    addr: std::net::SocketAddr,
}

fn count_query() -> String {
    format!("subscription {{ count(to: {THROUGHPUT_FRAMES}) }}")
}

fn large_query() -> String {
    format!(
        "subscription {{ items(to: {LARGE_FRAMES}, size: {LARGE_ITEMS}) {{ id name price tags }} }}"
    )
}

#[allow(clippy::cast_precision_loss)]
fn print_throughput(rows: &[(&str, usize, Duration)]) {
    println!(
        "{:<42} {:>10} {:>12} {:>14} {:>12}",
        "Workload", "Frames", "Elapsed", "Frames/s", "ns/frame"
    );
    println!("{}", "-".repeat(94));
    for (name, frames, elapsed) in rows {
        let secs = elapsed.as_secs_f64();
        println!(
            "{:<42} {:>10} {:>12} {:>14.0} {:>12.0}",
            name,
            frames,
            format!("{:.1} ms", secs * 1e3),
            *frames as f64 / secs,
            secs * 1e9 / *frames as f64
        );
    }
}

async fn throughput_for(b: &Bench, title: &str, query: &str) {
    let mut rows = Vec::new();

    let t = Instant::now();
    let n = direct_all(&b.server, query, false).await;
    rows.push(("Server::subscribe (pull)", n, t.elapsed()));
    let t = Instant::now();
    let n = direct_all(&b.server, query, true).await;
    rows.push(("Server::subscribe (pull + JSON)", n, t.elapsed()));

    let client = ws_connect(&b.ws, 64).await;
    let t = Instant::now();
    client.send_text(&subscribe("1", query));
    let mut n = 0;
    loop {
        let frame = ws_text(&client).await;
        if is_complete(frame.to_text().unwrap()) {
            break;
        }
        n += 1;
    }
    rows.push(("WebSocket in process", n, t.elapsed()));

    let mut client = ws_loopback(b.addr).await;
    let t = Instant::now();
    ws_loopback_send(&mut client, &subscribe("1", query)).await;
    let mut n = 0;
    while !is_complete(&ws_loopback_frame(&mut client).await) {
        n += 1;
    }
    rows.push(("WebSocket loopback", n, t.elapsed()));

    let t = Instant::now();
    let mut sse = sse_open(&b.http, query).await;
    let mut n = 0;
    while let Some(event) = sse.event().await {
        if !event.starts_with(b"event: complete") {
            n += 1;
        }
    }
    rows.push(("SSE in process", n, t.elapsed()));

    let http = http_client();
    let t = Instant::now();
    let mut sse = sse_loopback(&http, b.addr, query).await;
    let mut n = 0;
    while let Some(event) = sse.event().await {
        if !event.starts_with(b"event: complete") {
            n += 1;
        }
    }
    rows.push(("SSE loopback", n, t.elapsed()));

    println!("\n== Throughput: {title}\n");
    print_throughput(&rows);
    print_breakdown(&rows);
}

#[allow(clippy::cast_precision_loss)]
fn print_breakdown(rows: &[(&str, usize, Duration)]) {
    let ns = |i: usize| rows[i].2.as_secs_f64() * 1e9 / rows[i].1 as f64;
    let pull = ns(0);
    let json = ns(1);
    let ws_in = ns(2);
    let ws_lb = ns(3);
    let sse_in = ns(4);
    let sse_lb = ns(5);
    println!(
        "\n  breakdown (ns/frame): execute {pull:.0} | +JSON {:.0} | WS +transport {:.0} (+loopback {:.0}) | SSE +transport {:.0} (+loopback {:.0})",
        json - pull,
        ws_in - json,
        ws_lb - ws_in,
        sse_in - json,
        sse_lb - sse_in,
    );
}

async fn throughput(b: &Bench) {
    let small = count_query();
    throughput_for(b, &small, &small).await;
    let large = large_query();
    throughput_for(
        b,
        &format!("items(to: {LARGE_FRAMES}, size: {LARGE_ITEMS})"),
        &large,
    )
    .await;
}

/// Publish one event and time until `frame` returns, `samples` times.
async fn feed_latency<F, Fut>(probe: &Probe, samples: usize, mut frame: F) -> LatencySummary
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    wait_feeds(probe, 1).await;
    let mut recorder = LatencyRecorder::new();
    for i in 0..samples {
        let t = Instant::now();
        assert_eq!(probe.publish(i64::try_from(i).unwrap()), 1);
        frame().await;
        recorder.record(t.elapsed());
    }
    recorder.summary()
}

async fn latency(b: &Bench) {
    let mut rows = Vec::new();
    let feed = "subscription { feed }";

    {
        let stream = tokio::sync::Mutex::new(b.server.subscribe(Request::new(feed)).await.unwrap());
        let summary = feed_latency(&b.probe, LATENCY_SAMPLES, || async {
            let response = stream.lock().await.next().await.unwrap();
            std::hint::black_box(response.to_json_string());
        })
        .await;
        rows.push(("Server::subscribe (pull + JSON)", summary));
    }
    wait_feeds(&b.probe, 0).await;

    {
        let client = ws_connect(&b.ws, 64).await;
        client.send_text(&subscribe("1", feed));
        let summary = feed_latency(&b.probe, LATENCY_SAMPLES, || async {
            std::hint::black_box(ws_text(&client).await);
        })
        .await;
        rows.push(("WebSocket in process", summary));
    }
    wait_feeds(&b.probe, 0).await;

    {
        let mut client = ws_loopback(b.addr).await;
        ws_loopback_send(&mut client, &subscribe("1", feed)).await;
        let client = tokio::sync::Mutex::new(client);
        let summary = feed_latency(&b.probe, LOOPBACK_SAMPLES, || async {
            std::hint::black_box(ws_loopback_frame(&mut *client.lock().await).await);
        })
        .await;
        rows.push(("WebSocket loopback", summary));
    }
    wait_feeds(&b.probe, 0).await;

    {
        let sse = tokio::sync::Mutex::new(sse_open(&b.http, feed).await);
        let summary = feed_latency(&b.probe, LATENCY_SAMPLES, || async {
            std::hint::black_box(sse.lock().await.event().await.unwrap());
        })
        .await;
        rows.push(("SSE in process", summary));
    }
    wait_feeds(&b.probe, 0).await;

    {
        let http = http_client();
        let sse = tokio::sync::Mutex::new(sse_loopback(&http, b.addr, feed).await);
        let summary = feed_latency(&b.probe, LOOPBACK_SAMPLES, || async {
            std::hint::black_box(sse.lock().await.event().await.unwrap());
        })
        .await;
        rows.push(("SSE loopback", summary));
    }
    wait_feeds(&b.probe, 0).await;

    println!("\n== Per-frame latency: publish one event -> its frame at the client\n");
    print_latency_table(&rows);
}

async fn setup(b: &Bench) {
    let mut rows = Vec::new();
    let one = "subscription { count(to: 1) }";

    let mut r = LatencyRecorder::new();
    for _ in 0..SETUP_SAMPLES {
        let t = Instant::now();
        let stream = b.server.subscribe(Request::new(one)).await.unwrap();
        r.record(t.elapsed());
        drop(stream);
    }
    rows.push(("Server::subscribe", r.summary()));

    let mut r = LatencyRecorder::new();
    for _ in 0..SETUP_SAMPLES {
        let t = Instant::now();
        let client = ws_connect(&b.ws, 16).await;
        r.record(t.elapsed());
        drop(client);
    }
    rows.push(("WebSocket in process (to ack)", r.summary()));

    let mut r = LatencyRecorder::new();
    for _ in 0..LOOPBACK_SETUP_SAMPLES {
        let t = Instant::now();
        let client = ws_loopback(b.addr).await;
        r.record(t.elapsed());
        drop(client);
    }
    rows.push(("WebSocket loopback (connect+upgrade+ack)", r.summary()));

    let mut r = LatencyRecorder::new();
    for _ in 0..SETUP_SAMPLES {
        let t = Instant::now();
        let mut sse = sse_open(&b.http, one).await;
        sse.opened().await;
        r.record(t.elapsed());
    }
    rows.push(("SSE in process (to opening comment)", r.summary()));

    let mut r = LatencyRecorder::new();
    for _ in 0..LOOPBACK_SETUP_SAMPLES {
        // A fresh client: a new TCP connection each time.
        let http = http_client();
        let t = Instant::now();
        let mut sse = sse_loopback(&http, b.addr, one).await;
        sse.opened().await;
        r.record(t.elapsed());
    }
    rows.push(("SSE loopback (connect+request+comment)", r.summary()));

    println!("\n== Connection setup\n");
    print_latency_table(&rows);

    let mut ctrl_rows = Vec::new();
    let client = ws_connect(&b.ws, 16).await;
    let mut r = LatencyRecorder::new();
    for _ in 0..CONTROL_SAMPLES {
        let t = Instant::now();
        client.send_text(r#"{"type":"ping"}"#);
        std::hint::black_box(ws_text(&client).await);
        r.record(t.elapsed());
    }
    ctrl_rows.push(("WebSocket in process: ping -> pong", r.summary()));

    let sub = subscribe("1", "{ hello }");
    let mut r = LatencyRecorder::new();
    for _ in 0..CHURN_SAMPLES {
        let t = Instant::now();
        client.send_text(&sub);
        std::hint::black_box(ws_text(&client).await); // next
        std::hint::black_box(ws_text(&client).await); // complete
        r.record(t.elapsed());
    }
    ctrl_rows.push(("WebSocket in process: subscribe { hello }", r.summary()));
    drop(client);

    println!("\n== Control & operation churn (in process)\n");
    print_latency_table(&ctrl_rows);
}

async fn scale(b: &Bench) {
    let mut rows = Vec::new();
    let feed = "subscription { feed }";

    // 1,000 connections, one feed subscription each.
    let t = Instant::now();
    let mut clients = Vec::with_capacity(CONNECTIONS);
    for _ in 0..CONNECTIONS {
        let client = ws_connect(&b.ws, 16).await;
        client.send_text(&subscribe("1", feed));
        clients.push(client);
    }
    wait_feeds(&b.probe, CONNECTIONS).await;
    let opened = t.elapsed();
    let mut r = LatencyRecorder::new();
    for round in 0..FAN_OUT_ROUNDS {
        let t = Instant::now();
        assert_eq!(b.probe.publish(i64::try_from(round).unwrap()), CONNECTIONS);
        for client in &clients {
            std::hint::black_box(ws_text(client).await);
        }
        r.record(t.elapsed());
    }
    rows.push(("WebSocket in process, 1,000 conns", r.summary()));
    drop(clients);
    wait_feeds(&b.probe, 0).await;
    println!(
        "\n1,000 in-process connections opened and subscribed in {:.1} ms",
        opened.as_secs_f64() * 1e3
    );

    let t = Instant::now();
    let mut clients = Vec::with_capacity(CONNECTIONS);
    for _ in 0..CONNECTIONS {
        let mut client = ws_loopback(b.addr).await;
        ws_loopback_send(&mut client, &subscribe("1", feed)).await;
        clients.push(client);
    }
    wait_feeds(&b.probe, CONNECTIONS).await;
    let opened = t.elapsed();
    let mut r = LatencyRecorder::new();
    for round in 0..FAN_OUT_ROUNDS {
        let t = Instant::now();
        assert_eq!(b.probe.publish(i64::try_from(round).unwrap()), CONNECTIONS);
        for client in &mut clients {
            std::hint::black_box(ws_loopback_frame(client).await);
        }
        r.record(t.elapsed());
    }
    rows.push(("WebSocket loopback, 1,000 conns", r.summary()));
    drop(clients);
    wait_feeds(&b.probe, 0).await;
    println!(
        "1,000 loopback connections opened and subscribed in {:.1} ms",
        opened.as_secs_f64() * 1e3
    );

    // 1,000 SSE streams over loopback (one HTTP/1.1 connection each).
    let http = http_client();
    let mut streams = Vec::with_capacity(CONNECTIONS);
    for _ in 0..CONNECTIONS {
        streams.push(sse_loopback(&http, b.addr, feed).await);
    }
    wait_feeds(&b.probe, CONNECTIONS).await;
    let mut r = LatencyRecorder::new();
    for round in 0..FAN_OUT_ROUNDS {
        let t = Instant::now();
        assert_eq!(b.probe.publish(i64::try_from(round).unwrap()), CONNECTIONS);
        for sse in &mut streams {
            std::hint::black_box(sse.event().await.unwrap());
        }
        r.record(t.elapsed());
    }
    rows.push(("SSE loopback, 1,000 streams", r.summary()));
    drop(streams);
    wait_feeds(&b.probe, 0).await;

    operations(b, &mut rows).await;

    println!("\n== Scale: one publish -> every client has its frame\n");
    print_latency_table(&rows);
}

/// 100 operations on one connection.
async fn operations(b: &Bench, rows: &mut Vec<(&'static str, LatencySummary)>) {
    let feed = "subscription { feed }";
    let client = ws_connect(&b.ws, 128).await;
    for i in 0..OPERATIONS {
        client.send_text(&subscribe(&i.to_string(), feed));
    }
    wait_feeds(&b.probe, OPERATIONS).await;
    let mut r = LatencyRecorder::new();
    for round in 0..FAN_OUT_ROUNDS * 4 {
        let t = Instant::now();
        assert_eq!(b.probe.publish(i64::try_from(round).unwrap()), OPERATIONS);
        for _ in 0..OPERATIONS {
            std::hint::black_box(ws_text(&client).await);
        }
        r.record(t.elapsed());
    }
    rows.push(("WebSocket in process, 100 ops/conn", r.summary()));
    drop(client);
    wait_feeds(&b.probe, 0).await;

    let mut client = ws_loopback(b.addr).await;
    for i in 0..OPERATIONS {
        ws_loopback_send(&mut client, &subscribe(&i.to_string(), feed)).await;
    }
    wait_feeds(&b.probe, OPERATIONS).await;
    let mut r = LatencyRecorder::new();
    for round in 0..FAN_OUT_ROUNDS * 4 {
        let t = Instant::now();
        assert_eq!(b.probe.publish(i64::try_from(round).unwrap()), OPERATIONS);
        for _ in 0..OPERATIONS {
            std::hint::black_box(ws_loopback_frame(&mut client).await);
        }
        r.record(t.elapsed());
    }
    rows.push(("WebSocket loopback, 100 ops/conn", r.summary()));
    drop(client);
    wait_feeds(&b.probe, 0).await;
}

async fn slow_consumer(b: &Bench) {
    println!("\n== Slow consumer: subscription {{ forever }} (events always ready)\n");
    let forever = "subscription { forever }";

    // In process, a 4-frame socket buffer.
    let before = b.probe.pulled();
    let client = ws_connect(&b.ws, 4).await;
    client.send_text(&subscribe("1", forever));
    let mut read = 0usize;
    let mut ahead = 0usize;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_micros(500)).await;
        std::hint::black_box(ws_text(&client).await);
        read += 1;
        ahead = ahead.max(b.probe.pulled() - before - read);
    }
    let paused = b.probe.pulled() - before;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let after_pause = b.probe.pulled() - before;
    println!(
        "WebSocket in process (4-frame buffer): read {read} slowly; the source ran at most {ahead} \
         events ahead; not reading for 200 ms pulled {} more",
        after_pause - paused
    );
    drop(client);

    // Over loopback, the kernel's socket buffers are the bound.
    let before = b.probe.pulled();
    let mut client = ws_loopback(b.addr).await;
    ws_loopback_send(&mut client, &subscribe("1", forever)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stalled = b.probe.pulled() - before;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let still = b.probe.pulled() - before;
    for _ in 0..1_000 {
        std::hint::black_box(ws_loopback_frame(&mut client).await);
    }
    println!(
        "WebSocket loopback, client not reading: {stalled} events pulled after 300 ms, {still} \
         after 600 ms (bounded by socket buffers: about {} bytes of frames)",
        still * r#"{"id":"1","type":"next","payload":{"data":{"forever":100000}}}"#.len()
    );
    drop(client);

    let before = b.probe.pulled();
    let http = http_client();
    let mut sse = sse_loopback(&http, b.addr, forever).await;
    sse.opened().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stalled = b.probe.pulled() - before;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let still = b.probe.pulled() - before;
    for _ in 0..1_000 {
        std::hint::black_box(sse.event().await.unwrap());
    }
    println!(
        "SSE loopback, client not reading: {stalled} events pulled after 300 ms, {still} after \
         600 ms (the body is polled only when hyper can write)"
    );
    drop::<SseReader<_>>(sse);
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (server, probe) = fixtures::server();
        let bench = Bench {
            ws: GraphQLWs::new(server.clone()).max_operations(1_000),
            http: GraphQL::new(server.clone()).sse_keep_alive(None),
            addr: serve_loopback(server.clone(), 1_000).await,
            server,
            probe,
        };
        // Warm up both transports.
        direct_all(&bench.server, "subscription { count(to: 1000) }", true).await;
        let mut sse = sse_open(&bench.http, "subscription { count(to: 1000) }").await;
        while sse.event().await.is_some() {}

        throughput(&bench).await;
        latency(&bench).await;
        setup(&bench).await;
        scale(&bench).await;
        slow_consumer(&bench).await;
    });
}
