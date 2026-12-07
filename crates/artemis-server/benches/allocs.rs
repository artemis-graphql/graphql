//! Deterministic allocation-counting harness for `artemis-server`.
//!
//! For each workload (see `benches/support`), reports allocation counts and
//! bytes for one operation through the server and through hand-wired
//! `artemis-core`, then the per-operation delta: the framework's
//! allocation tax. Subscription workloads report one event of an
//! established subscription.
//!
//! Run with:
//! `cargo bench -p artemis-server --bench allocs`

mod support;

use std::hint::black_box;

use artemis_bench::alloc::{AllocReport, CountingAllocator, measure_allocs, print_alloc_table};
use support::{CacheWorkload, PersistedWorkload, Startup, SubscriptionWorkload, Workload};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

#[allow(clippy::cast_possible_wrap)]
fn delta(a: u64, b: u64) -> i64 {
    a as i64 - b as i64
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    let mut rows: Vec<(String, u64, AllocReport)> = Vec::new();
    let mut deltas: Vec<(String, AllocReport, AllocReport)> = Vec::new();

    for w in Startup::all() {
        // Warm up lazily initialised state outside the measurement.
        black_box(w.server());
        black_box(w.core());
        let (_, server) = measure_allocs(|| black_box(w.server()));
        let (_, core) = measure_allocs(|| black_box(w.core()));
        rows.push((format!("startup {} (core)", w.name), 1, core));
        rows.push((format!("startup {} (server)", w.name), 1, server));
        deltas.push((format!("startup {}", w.name), server, core));
    }

    for w in Workload::all() {
        w.assert_equivalent(&rt);
        for _ in 0..3 {
            rt.block_on(w.run_server());
            rt.block_on(w.run_core());
        }
        let (_, server) = measure_allocs(|| rt.block_on(async { black_box(w.run_server().await) }));
        let (_, core) = measure_allocs(|| rt.block_on(async { black_box(w.run_core().await) }));
        rows.push((format!("{} (core)", w.name), 1, core));
        rows.push((format!("{} (server)", w.name), 1, server));
        deltas.push((w.name.to_owned(), server, core));
    }

    for w in SubscriptionWorkload::all() {
        w.assert_equivalent(&rt);
        let mut server = rt.block_on(w.subscribe_server());
        let mut core = rt.block_on(w.subscribe_core());
        for _ in 0..3 {
            rt.block_on(server.next());
            rt.block_on(core.next());
        }
        let (_, s) = measure_allocs(|| rt.block_on(async { black_box(server.next().await) }));
        let (_, c) = measure_allocs(|| rt.block_on(async { black_box(core.next().await) }));
        rows.push((format!("{} (core)", w.name), 1, c));
        rows.push((format!("{} (server)", w.name), 1, s));
        deltas.push((w.name.to_owned(), s, c));
    }

    println!("\n=== artemis-server deterministic allocation report ===");
    let table: Vec<(&str, u64, AllocReport)> =
        rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);

    println!("\n=== abstraction tax: server minus core, per operation ===");
    println!(
        "{:<42} {:>12} {:>14} {:>12}",
        "Workload", "Δ allocs", "Δ bytes", "Δ peak live"
    );
    println!("{}", "-".repeat(84));
    for (name, server, core) in &deltas {
        println!(
            "{:<42} {:>12} {:>14} {:>12}",
            name,
            delta(server.allocs, core.allocs),
            delta(server.bytes_allocated, core.bytes_allocated),
            delta(server.peak_live_bytes, core.peak_live_bytes),
        );
    }

    // Per-subscriber retained memory for 1,000 idle subscriptions.
    println!("\n=== artemis-server per-subscriber retained heap (1,000 idle subscriptions) ===");
    for w in SubscriptionWorkload::all() {
        let count: usize = 1000;
        let (server_streams, s_rep) = measure_allocs(|| {
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                v.push(rt.block_on(w.subscribe_server()));
            }
            v
        });
        let (core_streams, c_rep) = measure_allocs(|| {
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                v.push(rt.block_on(w.subscribe_core()));
            }
            v
        });
        let s_per = s_rep.net_live_bytes / i64::try_from(count).unwrap();
        let c_per = c_rep.net_live_bytes / i64::try_from(count).unwrap();
        println!(
            "  {:<40} core = {:>6} B/sub  server = {:>6} B/sub  Δ = {:>+6} B/sub",
            w.name,
            c_per,
            s_per,
            s_per - c_per,
        );
        drop(server_streams);
        drop(core_streams);
    }

    print_document_cache_allocs(&rt);
    print_persisted_operations_allocs(&rt);
}

fn print_document_cache_allocs(rt: &tokio::runtime::Runtime) {
    let mut cache_rows: Vec<(String, u64, AllocReport)> = Vec::new();
    for w in CacheWorkload::all() {
        w.assert_equivalent(rt);
        // Hit (already warmed by assert_equivalent).
        let (_, hit) = measure_allocs(|| {
            rt.block_on(async {
                black_box(
                    w.hit_server
                        .execute(artemis_server::Request::new(w.query.as_str()))
                        .await,
                )
            })
        });
        // Miss (fresh query admitted into cache).
        let (_, miss) = measure_allocs(|| {
            rt.block_on(async {
                black_box(
                    w.miss_server
                        .execute(artemis_server::Request::new(w.miss_queries[1].as_str()))
                        .await,
                )
            })
        });
        // Cache off.
        let (_, off) = measure_allocs(|| {
            rt.block_on(async {
                black_box(
                    w.off_server
                        .execute(artemis_server::Request::new(w.query.as_str()))
                        .await,
                )
            })
        });
        cache_rows.push((format!("{} (cache off)", w.name), 1, off));
        cache_rows.push((format!("{} (cache miss)", w.name), 1, miss));
        cache_rows.push((format!("{} (cache hit)", w.name), 1, hit));
    }

    // Measure a full-shard doorkeeper-rejected miss (one-shot flood) on a
    // small single-shard cache so deferred key-allocation savings stay tracked.
    let small_flood_server = artemis_server::Server::builder()
        .sdl("type Query { ok: Boolean! }")
        .query("ok", |_| Ok(true))
        .document_cache(Some(
            artemis_core::DocumentCacheConfig::new()
                .max_entries(4)
                .max_bytes(4096),
        ))
        .build()
        .unwrap();
    for i in 0..5 {
        let q = format!("{{ seed_{i}: ok }}");
        rt.block_on(small_flood_server.execute(artemis_server::Request::new(q.as_str())));
    }
    let (_, flood_reject) = measure_allocs(|| {
        rt.block_on(async {
            black_box(
                small_flood_server
                    .execute(artemis_server::Request::new("{ flood_one_shot: ok }"))
                    .await,
            )
        })
    });
    cache_rows.push((
        "tiny query (full-shard flood reject)".to_owned(),
        1,
        flood_reject,
    ));

    println!("\n=== document cache allocation report (hit vs miss vs off) ===");
    let cache_table: Vec<(&str, u64, AllocReport)> = cache_rows
        .iter()
        .map(|(n, o, r)| (n.as_str(), *o, *r))
        .collect();
    print_alloc_table(&cache_table);
}

fn print_persisted_operations_allocs(rt: &tokio::runtime::Runtime) {
    let mut rows: Vec<(String, u64, AllocReport)> = Vec::new();
    for w in PersistedWorkload::all() {
        w.warm_and_assert_equivalent(rt);
        let (_, apq) = measure_allocs(|| {
            rt.block_on(async { black_box(w.apq_server.execute(w.apq_request()).await) })
        });
        let (_, trusted) = measure_allocs(|| {
            rt.block_on(async { black_box(w.trusted_server.execute(w.trusted_request()).await) })
        });
        let (_, plain) = measure_allocs(|| {
            rt.block_on(async {
                black_box(
                    w.plain_server
                        .execute(artemis_server::Request::new(w.query.as_str()))
                        .await,
                )
            })
        });
        rows.push((format!("{} (plain cache hit)", w.name), 1, plain));
        rows.push((format!("{} (apq hit)", w.name), 1, apq));
        rows.push((format!("{} (trusted allow-list hit)", w.name), 1, trusted));
    }
    println!("\n=== persisted operations allocation report (APQ & trusted allow-list hits) ===");
    let table: Vec<(&str, u64, AllocReport)> =
        rows.iter().map(|(n, o, r)| (n.as_str(), *o, *r)).collect();
    print_alloc_table(&table);
}
