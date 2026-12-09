//! `hdrhistogram`-backed tail-latency harness for `artemis-dataloader`.
//!
//! Run with:
//! `cargo bench -p artemis-dataloader --bench tail_latency`

use std::collections::HashMap;
use std::future::Future;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use artemis_bench::corpora::dataloader::{unique_keys, zipf_keys};
use artemis_bench::latency::{LatencyRecorder, print_latency_table};
use artemis_dataloader::{BatchLoader, DataLoader, LoaderConfig, LoaderRegistry};

#[derive(Clone, Copy, Default)]
struct IdentityLoader;

impl BatchLoader for IdentityLoader {
    type Key = u64;
    type Value = u64;
    type Error = ();

    fn load(&self, keys: &[u64]) -> impl Future<Output = Result<HashMap<u64, u64>, ()>> + Send {
        let mut map = HashMap::with_capacity(keys.len());
        for &k in keys {
            map.insert(k, k.wrapping_mul(31));
        }
        std::future::ready(Ok(map))
    }
}

#[derive(Clone, Copy, Default)]
struct ModLoader(u64);

impl BatchLoader for ModLoader {
    type Key = u64;
    type Value = u64;
    type Error = ();

    fn load(&self, keys: &[u64]) -> impl Future<Output = Result<HashMap<u64, u64>, ()>> + Send {
        let mut map = HashMap::with_capacity(keys.len());
        for &k in keys {
            map.insert(k, k % self.0);
        }
        std::future::ready(Ok(map))
    }
}

async fn run_single_loader_workload(
    keys: &[u64],
    config: LoaderConfig,
    iterations: usize,
) -> artemis_bench::latency::LatencySummary {
    let mut recorder = LatencyRecorder::new();
    // Warmup
    for _ in 0..20 {
        let loader = DataLoader::with_config(IdentityLoader, config.clone());
        let futs: Vec<_> = keys.iter().map(|&k| loader.load(k)).collect();
        let _ = loader.dispatch().await;
        for f in futs {
            let _ = black_box(f.await);
        }
    }

    for _ in 0..iterations {
        let start = Instant::now();
        let loader = DataLoader::with_config(IdentityLoader, config.clone());
        let futs: Vec<_> = keys.iter().map(|&k| loader.load(k)).collect();
        let dispatched = loader.dispatch().await;
        let mut sum = 0u64;
        for f in futs {
            sum = sum.wrapping_add(f.await.unwrap().unwrap_or(0));
        }
        black_box((dispatched, sum));
        recorder.record(start.elapsed());
    }
    recorder.summary()
}

async fn run_concurrent_nested_levels(
    fanout: usize,
    iterations: usize,
) -> artemis_bench::latency::LatencySummary {
    let mut recorder = LatencyRecorder::new();

    for iter in 0..(iterations + 10) {
        let start = Instant::now();
        let registry = Arc::new(
            LoaderRegistry::new()
                .with_named("posts", DataLoader::new(ModLoader(64)))
                .with_named("authors", DataLoader::new(ModLoader(16)))
                .with_named("orgs", DataLoader::new(IdentityLoader)),
        );

        let mut handles = Vec::with_capacity(fanout);
        for post_id in 0..fanout as u64 {
            let reg = Arc::clone(&registry);
            handles.push(tokio::spawn(async move {
                let author_id = reg
                    .get_named::<ModLoader>("posts")
                    .unwrap()
                    .load(post_id)
                    .await
                    .unwrap()
                    .unwrap();
                let org_id = reg
                    .get_named::<ModLoader>("authors")
                    .unwrap()
                    .load(author_id)
                    .await
                    .unwrap()
                    .unwrap();
                reg.get_named::<IdentityLoader>("orgs")
                    .unwrap()
                    .load(org_id)
                    .await
                    .unwrap()
                    .unwrap()
            }));
        }

        loop {
            tokio::task::yield_now().await;
            if registry.has_pending() {
                registry.dispatch_all().await;
            } else if handles.iter().all(tokio::task::JoinHandle::is_finished) {
                break;
            }
        }

        let mut sum = 0u64;
        for h in handles {
            sum = sum.wrapping_add(h.await.unwrap());
        }
        black_box(sum);

        if iter >= 10 {
            recorder.record(start.elapsed());
        }
    }

    recorder.summary()
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let keys_100 = unique_keys(100);
    let keys_1k = unique_keys(1_000);
    let zipf_1k = zipf_keys(1_000, 200, 1.1, 42);

    let rows = rt.block_on(async {
        vec![
            (
                "dispatch unique (100 keys)",
                run_single_loader_workload(&keys_100, LoaderConfig::new(), 1_000).await,
            ),
            (
                "dispatch unique (1k keys)",
                run_single_loader_workload(&keys_1k, LoaderConfig::new(), 500).await,
            ),
            (
                "dispatch zipf (1k keys, 200 card)",
                run_single_loader_workload(&zipf_1k, LoaderConfig::new(), 500).await,
            ),
            (
                "dispatch max_batch=64 (1k keys)",
                run_single_loader_workload(
                    &keys_1k,
                    LoaderConfig::new().with_max_batch_size(64),
                    500,
                )
                .await,
            ),
            (
                "concurrent 3-level registry (128 tasks)",
                run_concurrent_nested_levels(128, 200).await,
            ),
        ]
    });

    println!("\n=== artemis-dataloader tail latency report (hdrhistogram) ===");
    print_latency_table(&rows);
}
