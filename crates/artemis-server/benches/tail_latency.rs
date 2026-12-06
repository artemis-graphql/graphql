//! `hdrhistogram`-backed concurrent load harness for `artemis-server`.
//!
//! Runs every request workload (see `benches/support`) under concurrency on
//! a multi-threaded tokio runtime, through the server and through
//! hand-wired `artemis-core`, and reports p50 / p95 / p99 / p99.9 per-request
//! latency for both plus the server's tail delta.
//!
//! Run with:
//! `cargo bench -p artemis-server --bench tail_latency`

mod support;

use std::sync::Arc;
use std::time::Instant;

use artemis_bench::latency::{LatencyRecorder, LatencySummary, format_ns, print_latency_table};
use support::Workload;

/// Concurrent in-flight requests.
const CONCURRENCY: usize = 64;
/// Requests per concurrent task (after warm-up).
const REQUESTS_PER_TASK: usize = 40;
const WARMUP_PER_TASK: usize = 5;

#[derive(Clone, Copy)]
enum Path {
    Server,
    Core,
}

async fn run_load(workload: &Arc<Workload>, path: Path) -> LatencySummary {
    let handles: Vec<_> = (0..CONCURRENCY)
        .map(|_| {
            let w = Arc::clone(workload);
            tokio::spawn(async move {
                let mut samples = Vec::with_capacity(REQUESTS_PER_TASK);
                for i in 0..WARMUP_PER_TASK + REQUESTS_PER_TASK {
                    let start = Instant::now();
                    let ok = match path {
                        Path::Server => w.run_server().await.data.is_some(),
                        Path::Core => w.run_core().await.data.is_some(),
                    };
                    assert!(ok, "{} produced no data", w.name);
                    if i >= WARMUP_PER_TASK {
                        samples.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
                    }
                }
                samples
            })
        })
        .collect();
    let mut recorder = LatencyRecorder::new();
    for h in handles {
        for ns in h.await.expect("load task") {
            recorder.record_ns(ns);
        }
    }
    recorder.summary()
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

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let workloads: Vec<Arc<Workload>> = Workload::all().into_iter().map(Arc::new).collect();
    let mut names = Vec::new();
    let mut summaries = Vec::new();
    rt.block_on(async {
        for w in &workloads {
            let core = run_load(w, Path::Core).await;
            let server = run_load(w, Path::Server).await;
            names.push(w.name);
            summaries.push((core, server));
        }
    });

    let labels: Vec<(String, String)> = names
        .iter()
        .map(|n| (format!("{n} (core)"), format!("{n} (server)")))
        .collect();
    let mut rows = Vec::new();
    for ((core_label, server_label), (core, server)) in labels.iter().zip(&summaries) {
        rows.push((core_label.as_str(), *core));
        rows.push((server_label.as_str(), *server));
    }

    println!(
        "\n=== artemis-server tail latency ({CONCURRENCY} concurrent, {} requests each path) ===",
        CONCURRENCY * REQUESTS_PER_TASK
    );
    print_latency_table(&rows);

    println!("\n=== abstraction tax: server minus core ===");
    println!(
        "{:<42} {:>12} {:>12} {:>12} {:>12}",
        "Workload", "Δ p50", "Δ p95", "Δ p99", "Δ p99.9"
    );
    println!("{}", "-".repeat(94));
    for (name, (core, server)) in names.iter().zip(&summaries) {
        println!(
            "{:<42} {:>12} {:>12} {:>12} {:>12}",
            name,
            signed_delta(server.p50_ns, core.p50_ns),
            signed_delta(server.p95_ns, core.p95_ns),
            signed_delta(server.p99_ns, core.p99_ns),
            signed_delta(server.p999_ns, core.p999_ns),
        );
    }
}
