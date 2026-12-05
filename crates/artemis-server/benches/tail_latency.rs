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
use support::{SubscriptionWorkload, Workload};
use tokio::sync::Barrier;

/// Concurrent in-flight requests.
const CONCURRENCY: usize = 64;
/// Requests per concurrent task per measured round.
const REQUESTS_PER_TASK: usize = 40;
/// Warm-up requests per task before each workload starts measuring.
const WARMUP_PER_TASK: usize = 10;
/// Symmetric interleaved rounds (`Core, Server, Server, Core`) to cancel
/// cold-start and ordering drift.
const ROUNDS: [Path; 4] = [Path::Core, Path::Server, Path::Server, Path::Core];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Path {
    Server,
    Core,
}

async fn run_round(
    workload: &Arc<Workload>,
    path: Path,
    requests: usize,
    record: bool,
) -> Vec<u64> {
    let barrier = Arc::new(Barrier::new(CONCURRENCY));
    let handles: Vec<_> = (0..CONCURRENCY)
        .map(|_| {
            let w = Arc::clone(workload);
            let b = Arc::clone(&barrier);
            tokio::spawn(async move {
                b.wait().await;
                let mut samples = if record {
                    Vec::with_capacity(requests)
                } else {
                    Vec::new()
                };
                for _ in 0..requests {
                    let start = Instant::now();
                    let ok = match path {
                        Path::Server => w.run_server().await.data.is_some(),
                        Path::Core => w.run_core().await.data.is_some(),
                    };
                    assert!(ok, "{} produced no data", w.name);
                    if record {
                        samples.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
                    }
                }
                samples
            })
        })
        .collect();
    let mut all = if record {
        Vec::with_capacity(CONCURRENCY * requests)
    } else {
        Vec::new()
    };
    for h in handles {
        all.extend(h.await.expect("load task"));
    }
    all
}

async fn measure_workload(workload: &Arc<Workload>) -> (LatencySummary, LatencySummary) {
    // Warm both paths before measuring so neither pays cold-start or
    // worker-thread wake-up costs.
    let _ = run_round(workload, Path::Core, WARMUP_PER_TASK, false).await;
    let _ = run_round(workload, Path::Server, WARMUP_PER_TASK, false).await;

    let mut core_rec = LatencyRecorder::new();
    let mut server_rec = LatencyRecorder::new();
    for path in ROUNDS {
        let samples = run_round(workload, path, REQUESTS_PER_TASK, true).await;
        let rec = match path {
            Path::Core => &mut core_rec,
            Path::Server => &mut server_rec,
        };
        for ns in samples {
            rec.record_ns(ns);
        }
    }
    (core_rec.summary(), server_rec.summary())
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
            let (core, server) = measure_workload(w).await;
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

    let rounds_per_path = ROUNDS.iter().filter(|&&p| p == Path::Core).count();
    println!(
        "\n=== artemis-server tail latency ({CONCURRENCY} concurrent, {} requests each path) ===",
        CONCURRENCY * REQUESTS_PER_TASK * rounds_per_path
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

    // Subscription event tail latency under concurrency.
    let sub_workloads: Vec<Arc<SubscriptionWorkload>> = SubscriptionWorkload::all()
        .into_iter()
        .map(Arc::new)
        .collect();
    let mut sub_names = Vec::new();
    let mut sub_summaries = Vec::new();
    rt.block_on(async {
        for w in &sub_workloads {
            let (core, server) = measure_subscription_workload(w).await;
            sub_names.push(w.name);
            sub_summaries.push((core, server));
        }
    });

    let sub_labels: Vec<(String, String)> = sub_names
        .iter()
        .map(|n| (format!("{n} (core)"), format!("{n} (server)")))
        .collect();
    let mut sub_rows = Vec::new();
    for ((core_label, server_label), (core, server)) in sub_labels.iter().zip(&sub_summaries) {
        sub_rows.push((core_label.as_str(), *core));
        sub_rows.push((server_label.as_str(), *server));
    }

    println!(
        "\n=== artemis-server subscription tail latency ({CONCURRENCY} concurrent, {} events each path) ===",
        CONCURRENCY * REQUESTS_PER_TASK * rounds_per_path
    );
    print_latency_table(&sub_rows);

    println!("\n=== subscription abstraction tax: server minus core ===");
    println!(
        "{:<42} {:>12} {:>12} {:>12} {:>12}",
        "Workload", "Δ p50", "Δ p95", "Δ p99", "Δ p99.9"
    );
    println!("{}", "-".repeat(94));
    for (name, (core, server)) in sub_names.iter().zip(&sub_summaries) {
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

async fn run_subscription_round(
    workload: &Arc<SubscriptionWorkload>,
    path: Path,
    events: usize,
    record: bool,
) -> Vec<u64> {
    let barrier = Arc::new(Barrier::new(CONCURRENCY));
    let handles: Vec<_> = (0..CONCURRENCY)
        .map(|_| {
            let w = Arc::clone(workload);
            let b = Arc::clone(&barrier);
            tokio::spawn(async move {
                let mut stream = match path {
                    Path::Server => w.subscribe_server().await,
                    Path::Core => w.subscribe_core().await,
                };
                for _ in 0..WARMUP_PER_TASK {
                    let _ = stream.next().await;
                }
                b.wait().await;
                let mut samples = if record {
                    Vec::with_capacity(events)
                } else {
                    Vec::new()
                };
                for _ in 0..events {
                    let start = Instant::now();
                    let resp = stream.next().await.expect("subscription event");
                    assert!(resp.data.is_some(), "{} produced no data", w.name);
                    if record {
                        samples.push(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
                    }
                }
                samples
            })
        })
        .collect();
    let mut all = if record {
        Vec::with_capacity(CONCURRENCY * events)
    } else {
        Vec::new()
    };
    for h in handles {
        all.extend(h.await.expect("sub load task"));
    }
    all
}

async fn measure_subscription_workload(
    workload: &Arc<SubscriptionWorkload>,
) -> (LatencySummary, LatencySummary) {
    let mut core_rec = LatencyRecorder::new();
    let mut server_rec = LatencyRecorder::new();
    for path in ROUNDS {
        let samples = run_subscription_round(workload, path, REQUESTS_PER_TASK, true).await;
        let rec = match path {
            Path::Core => &mut core_rec,
            Path::Server => &mut server_rec,
        };
        for ns in samples {
            rec.record_ns(ns);
        }
    }
    (core_rec.summary(), server_rec.summary())
}
