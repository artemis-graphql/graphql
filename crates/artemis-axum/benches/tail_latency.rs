//! `hdrhistogram`-backed concurrency harness for `artemis-axum`.
//!
//! Runs every workload (see `benches/support`) under concurrency three
//! ways — `artemis-server` directly, the `GraphQL` service in process, and
//! real HTTP/1.1 over loopback (axum + hyper, keep-alive connections) — and
//! reports p50 / p95 / p99 / p99.9 latency and requests per second for
//! each, then the transport/JSON delta versus calling the server directly.
//!
//! The server runs on its own 2-worker tokio runtime; the loopback client
//! on another 2-worker runtime, so client work does not steal server
//! threads. The in-process paths run on the server runtime; with
//! synchronous resolvers a request never yields, so their latencies are
//! service times without queueing, while loopback latencies include
//! queueing behind the other in-flight connections. Absolute numbers depend
//! on the machine; compare runs on the same one.
//!
//! Run with:
//! `cargo bench -p artemis-axum --bench tail_latency`

mod support;

use std::sync::Arc;
use std::time::Instant;

use artemis_axum::GraphQL;
use artemis_bench::latency::{LatencyRecorder, LatencySummary, format_ns, print_latency_table};
use axum::Router;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use support::Workload;

/// Concurrent in-flight requests.
const CONCURRENCY: usize = 32;
/// Requests per concurrent task (after warm-up).
const REQUESTS_PER_TASK: usize = 250;
const WARMUP_PER_TASK: usize = 25;

type HttpClient = Client<HttpConnector, Full<Bytes>>;

#[derive(Clone)]
enum Path {
    Direct(GraphQL),
    Service(GraphQL),
    Loopback(HttpClient, Arc<str>),
}

impl Path {
    async fn run(&self, w: &Workload) {
        match self {
            Self::Direct(svc) => {
                let response = w.run_direct(svc.server()).await;
                assert!(
                    response.data.is_some() || w.status != http::StatusCode::OK,
                    "{}",
                    w.name
                );
            }
            Self::Service(svc) => {
                let (status, _) = w.run_service(svc).await;
                assert_eq!(status, w.status, "{}", w.name);
            }
            Self::Loopback(client, origin) => {
                let response = client
                    .request(w.http_request_with::<Full<Bytes>>(origin))
                    .await
                    .expect("loopback request");
                assert_eq!(response.status(), w.status, "{}", w.name);
                response.into_body().collect().await.expect("body");
            }
        }
    }
}

struct Run {
    latency: LatencySummary,
    requests_per_sec: f64,
}

/// Run the workload from `CONCURRENCY` tasks. Requests per second are the
/// measured requests over the window from the first measured request's start
/// to the last one's end (warm-up excluded).
#[allow(clippy::cast_precision_loss)]
async fn run_load(workload: &Arc<Workload>, path: &Path) -> Run {
    let handles: Vec<_> = (0..CONCURRENCY)
        .map(|_| {
            let w = Arc::clone(workload);
            let path = path.clone();
            tokio::spawn(async move {
                for _ in 0..WARMUP_PER_TASK {
                    path.run(&w).await;
                }
                let mut samples = Vec::with_capacity(REQUESTS_PER_TASK);
                let begin = Instant::now();
                for _ in 0..REQUESTS_PER_TASK {
                    let start = Instant::now();
                    path.run(&w).await;
                    samples.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
                }
                (samples, begin, Instant::now())
            })
        })
        .collect();
    let mut recorder = LatencyRecorder::new();
    let mut window: Option<(Instant, Instant)> = None;
    for h in handles {
        let (samples, begin, end) = h.await.expect("load task");
        window = Some(window.map_or((begin, end), |(b, e)| (b.min(begin), e.max(end))));
        for ns in samples {
            recorder.record_ns(ns);
        }
    }
    let (begin, end) = window.expect("at least one task");
    Run {
        latency: recorder.summary(),
        requests_per_sec: (CONCURRENCY * REQUESTS_PER_TASK) as f64
            / end.duration_since(begin).as_secs_f64(),
    }
}

#[allow(clippy::cast_possible_wrap)]
fn signed_delta(a: u64, b: u64) -> String {
    let d = a as i64 - b as i64;
    if d < 0 {
        format!("-{}", format_ns(d.unsigned_abs()))
    } else {
        format!("+{}", format_ns(d.unsigned_abs()))
    }
}

fn runtime(name: &str) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name(name)
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

fn main() {
    let server_rt = runtime("server");
    let client_rt = runtime("client");

    let service = GraphQL::new(support::server());
    let listener = server_rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
        .expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route_service("/graphql", service.clone());
    server_rt.spawn(async move { axum::serve(listener, app).await });

    let client: HttpClient = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(CONCURRENCY)
        .build_http();
    let origin: Arc<str> = format!("http://{addr}").into();

    let workloads: Vec<Arc<Workload>> = Workload::all().into_iter().map(Arc::new).collect();
    let check_rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut results: Vec<(&'static str, Option<Run>, Run, Run)> = Vec::new();
    for w in &workloads {
        w.assert_equivalent(&check_rt, &service);
        let direct = (!w.rejected_before_execution())
            .then(|| server_rt.block_on(run_load(w, &Path::Direct(service.clone()))));
        let in_process = server_rt.block_on(run_load(w, &Path::Service(service.clone())));
        let loopback = client_rt.block_on(run_load(
            w,
            &Path::Loopback(client.clone(), Arc::clone(&origin)),
        ));
        results.push((w.name, direct, in_process, loopback));
    }

    let labels: Vec<[String; 3]> = results
        .iter()
        .map(|(n, ..)| {
            [
                format!("{n} (direct)"),
                format!("{n} (service)"),
                format!("{n} (loopback)"),
            ]
        })
        .collect();
    let mut rows = Vec::new();
    for (label, (_, direct, service, loopback)) in labels.iter().zip(&results) {
        if let Some(d) = direct {
            rows.push((label[0].as_str(), d.latency));
        }
        rows.push((label[1].as_str(), service.latency));
        rows.push((label[2].as_str(), loopback.latency));
    }
    println!(
        "\n=== artemis-axum tail latency ({CONCURRENCY} concurrent, {} requests per path) ===",
        CONCURRENCY * REQUESTS_PER_TASK
    );
    print_latency_table(&rows);

    println!("\n=== throughput (requests/s) ===");
    println!(
        "{:<42} {:>12} {:>12} {:>12}",
        "Workload", "direct", "service", "loopback"
    );
    println!("{}", "-".repeat(82));
    for (name, direct, service, loopback) in &results {
        println!(
            "{:<42} {:>12} {:>12.0} {:>12.0}",
            name,
            direct
                .as_ref()
                .map_or_else(|| "-".to_owned(), |d| format!("{:.0}", d.requests_per_sec)),
            service.requests_per_sec,
            loopback.requests_per_sec,
        );
    }

    println!("\n=== transport/JSON tax versus artemis-server directly ===");
    println!(
        "{:<42} {:>10} {:>12} {:>12} {:>12} {:>12}",
        "Workload", "path", "Δ p50", "Δ p95", "Δ p99", "Δ p99.9"
    );
    println!("{}", "-".repeat(106));
    for (name, direct, service, loopback) in &results {
        let Some(direct) = direct else {
            println!(
                "{name:<42} {:>10}   (rejected before execution; no direct path)",
                "-"
            );
            continue;
        };
        for (path, run) in [("service", service), ("loopback", loopback)] {
            let (a, b) = (&run.latency, &direct.latency);
            println!(
                "{:<42} {:>10} {:>12} {:>12} {:>12} {:>12}",
                name,
                path,
                signed_delta(a.p50_ns, b.p50_ns),
                signed_delta(a.p95_ns, b.p95_ns),
                signed_delta(a.p99_ns, b.p99_ns),
                signed_delta(a.p999_ns, b.p999_ns),
            );
        }
    }
}
