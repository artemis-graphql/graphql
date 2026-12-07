#![allow(missing_docs, clippy::cast_precision_loss, clippy::too_many_lines)]

//! Multi-threaded contention and microbenchmark harness for `DocumentCache`.
//!
//! Measures:
//! 1. Isolated single-threaded `DocumentCache` operations (hit, miss, sha256,
//!    insert-admit, insert-reject-doorkeeper, insert-evict)
//! 2. Multi-threaded `DocumentCache` scaling across 1, 2, 4, and 8 threads on:
//!    - 1-query hot spot (maximum single-shard `RwLock` + atomic contention)
//!    - 8-query small hot set
//!    - 64-query spread hot set
//!    - Mixed 90% hot hit / 10% unique miss on a saturated cache
//! 3. Multi-threaded end-to-end `Server::execute` (hot set and mixed hit/miss)
//! 4. Validation-hook interplay on cache hits (default no extra hooks,
//!    `DocumentOnly` inner hook, `PerRequest` inner hook)
//!
//! Run with:
//! `cargo bench -p artemis-server --bench document_cache_contention`

mod support;

use std::hint::black_box;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use artemis_core::{
    DocumentCache, DocumentCacheConfig, Instrumentation, InstrumentationPhases,
    MaxDepthInstrumentation, NextValidate, ValidateContext, ValidateResult, Value,
};
use artemis_parser as ast;
use artemis_server::{Request, Server};
use support::CacheWorkload;

const THREAD_COUNTS: [usize; 4] = [1, 2, 4, 8];
const OPS_PER_THREAD: usize = 200_000;
const ROUNDS: usize = 5;

struct NoopPerRequest;

impl Instrumentation for NoopPerRequest {
    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        next.run(ctx)
    }
}

struct NoopPerRequestValidateOnly;

impl Instrumentation for NoopPerRequestValidateOnly {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::VALIDATE
    }

    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        next.run(ctx)
    }
}

fn median_and_spread(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(f64::total_cmp);
    let min = vals[0];
    let max = vals[vals.len() - 1];
    let med = vals[vals.len() / 2];
    (med, min, max)
}

fn bench_micro(label: &str, iters: usize, mut f: impl FnMut(usize)) {
    // Warm up
    for i in 0..(iters / 10).max(100) {
        f(i);
    }
    let mut ns_per_op = Vec::with_capacity(ROUNDS);
    for r in 0..ROUNDS {
        let start = Instant::now();
        let base = r * iters;
        for i in 0..iters {
            f(base + i);
        }
        let elapsed = start.elapsed().as_nanos() as f64;
        ns_per_op.push(elapsed / iters as f64);
    }
    let (med, min, max) = median_and_spread(ns_per_op);
    println!("  {label:<46} median={med:7.1} ns  [min={min:7.1}, max={max:7.1}]");
}

fn bench_mt_throughput(
    label: &str,
    threads: usize,
    ops_per_thread: usize,
    run_thread: impl Fn(usize, usize) + Send + Sync,
) {
    let mut mops = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        let barrier = Barrier::new(threads);
        let start = thread::scope(|s| {
            let b_ref = &barrier;
            let f_ref = &run_thread;
            let mut handles = Vec::with_capacity(threads);
            for tid in 0..threads {
                handles.push(s.spawn(move || {
                    b_ref.wait();
                    let t0 = Instant::now();
                    f_ref(tid, ops_per_thread);
                    t0.elapsed()
                }));
            }
            let mut max_dur = std::time::Duration::ZERO;
            for h in handles {
                let d = h.join().unwrap();
                if d > max_dur {
                    max_dur = d;
                }
            }
            max_dur
        });
        let total_ops = (threads * ops_per_thread) as f64;
        mops.push(total_ops / start.as_secs_f64() / 1e6);
    }
    let (med, min, max) = median_and_spread(mops);
    let ns_per_op = (threads as f64) * 1000.0 / med;
    println!(
        "  {label:<42} {threads}T: {med:6.2} Mops/s [{min:6.2}..{max:6.2}]  (~{ns_per_op:6.1} ns/op/T)"
    );
}

fn main() {
    let workloads = CacheWorkload::all();
    let small_q = workloads[0].query.clone();
    let complex_q = workloads[1].query.clone();
    let small_doc = Arc::new(ast::parse(&small_q).into_result().unwrap());
    let complex_doc = Arc::new(ast::parse(&complex_q).into_result().unwrap());

    println!("=== 1. Isolated DocumentCache single-threaded microbenchmarks ===");
    let cache = DocumentCache::new();
    // Seed all 32 shards with at least one entry so `get miss` hits a populated shard.
    for i in 0..256 {
        let q = format!("{{ pad_{i}: items(n: 1) {{ id }} }}");
        cache.insert(q, Arc::clone(&small_doc));
    }
    cache.insert(small_q.as_str(), Arc::clone(&small_doc));
    cache.insert(complex_q.as_str(), Arc::clone(&complex_doc));
    let digest = [0xABu8; 32];
    cache.insert_by_sha256(digest, small_q.len(), Arc::clone(&small_doc));

    bench_micro("get hit  (small, 61 B)", 500_000, |_| {
        black_box(cache.get(&small_q));
    });
    bench_micro("get hit  (complex, ~700 B)", 200_000, |_| {
        black_box(cache.get(&complex_q));
    });
    bench_micro("get miss (small, 61 B, populated)", 500_000, |_| {
        black_box(cache.get("{ missing(n: 1) { id name label price } }"));
    });
    bench_micro("get miss (complex, ~700 B, populated)", 200_000, |_| {
        black_box(cache.get(&workloads[1].miss_queries[0]));
    });
    bench_micro("get_by_sha256 hit (32 B)", 500_000, |_| {
        black_box(cache.get_by_sha256(&digest));
    });

    // Saturated cache: measure doorkeeper reject cost on one-shot flood
    let full_cache = DocumentCache::with_config(
        DocumentCacheConfig::new()
            .max_entries(1024)
            .max_bytes(4 * 1024 * 1024),
    );
    for i in 0..2048 {
        let q = format!("{{ seed_{i}: items(n: 1) {{ id }} }}");
        full_cache.insert(q, Arc::clone(&small_doc));
    }
    let flood_small: Vec<String> = (0..4096)
        .map(|i| {
            format!(
                r#"{{ flood_{i}: items(n: 1) {{ id name label(prefix: "no.") price viewer }} }}"#
            )
        })
        .collect();
    let flood_complex: Vec<String> = workloads[1].miss_queries.clone();

    bench_micro("insert full-shard reject (small)", 100_000, |i| {
        let q = &flood_small[i % flood_small.len()];
        black_box(full_cache.insert(q.as_str(), Arc::clone(&small_doc)));
    });
    bench_micro("insert full-shard reject (complex)", 50_000, |i| {
        let q = &flood_complex[i % flood_complex.len()];
        black_box(full_cache.insert(q.as_str(), Arc::clone(&complex_doc)));
    });

    // Cold insert (clear every 512 inserts so every insert admits)
    let cold_cache = DocumentCache::new();
    bench_micro("insert cold admit (small)", 50_000, |i| {
        if i % 512 == 0 {
            cold_cache.clear();
        }
        let q = &flood_small[i % 512];
        black_box(cold_cache.insert(q.as_str(), Arc::clone(&small_doc)));
    });
    bench_micro("insert cold admit (complex)", 20_000, |i| {
        if i % 512 == 0 {
            cold_cache.clear();
        }
        let q = &flood_complex[i % 512];
        black_box(cold_cache.insert(q.as_str(), Arc::clone(&complex_doc)));
    });

    println!("\n=== 2. Multi-threaded DocumentCache contention ===");
    // 2a. 1-query hot spot (all threads hammer 1 shard + 1 slot)
    let single_hot = Arc::new(DocumentCache::new());
    for _ in 0..20 {
        single_hot.insert(small_q.as_str(), Arc::clone(&small_doc));
        let _ = single_hot.get(&small_q);
    }
    for &t in &THREAD_COUNTS {
        let c = Arc::clone(&single_hot);
        let q = small_q.clone();
        bench_mt_throughput(
            "get hot-1 (small, 1 shard)",
            t,
            OPS_PER_THREAD,
            move |_, n| {
                for _ in 0..n {
                    black_box(c.get(&q));
                }
            },
        );
    }

    // 2b. 8-query small hot set (each query has its own distinct Arc<Document>)
    let hot8_queries: Arc<Vec<String>> = Arc::new(
        (0..8)
            .map(|i| {
                format!(
                    r#"{{ hot_{i}: items(n: 1) {{ id name label(prefix: "no.") price viewer }} }}"#
                )
            })
            .collect(),
    );
    let hot8_cache = Arc::new(DocumentCache::new());
    for q in hot8_queries.iter() {
        let doc = Arc::new(ast::parse(q).into_result().unwrap());
        hot8_cache.insert(q.as_str(), doc);
        for _ in 0..20 {
            let _ = hot8_cache.get(q);
        }
    }
    for &t in &THREAD_COUNTS {
        let c = Arc::clone(&hot8_cache);
        let qs = Arc::clone(&hot8_queries);
        bench_mt_throughput(
            "get hot-8 (small, <=8 shards)",
            t,
            OPS_PER_THREAD,
            move |tid, n| {
                for i in 0..n {
                    let q = &qs[(i + tid) & 7];
                    black_box(c.get(q));
                }
            },
        );
    }

    // 2c. 64-query spread hot set (distinct Arc<Document>s across all 32 shards)
    let hot64_queries: Arc<Vec<String>> = Arc::new(
        (0..64)
            .map(|i| format!(r#"{{ spread_{i}: items(n: 1) {{ id name label(prefix: "no.") price viewer }} }}"#))
            .collect(),
    );
    let hot64_cache = Arc::new(DocumentCache::new());
    for q in hot64_queries.iter() {
        let doc = Arc::new(ast::parse(q).into_result().unwrap());
        hot64_cache.insert(q.as_str(), doc);
        for _ in 0..20 {
            let _ = hot64_cache.get(q);
        }
    }
    for &t in &THREAD_COUNTS {
        let c = Arc::clone(&hot64_cache);
        let qs = Arc::clone(&hot64_queries);
        bench_mt_throughput(
            "get hot-64 (small, 32 shards)",
            t,
            OPS_PER_THREAD,
            move |tid, n| {
                for i in 0..n {
                    let q = &qs[(i + tid) & 63];
                    black_box(c.get(q));
                }
            },
        );
    }

    // 2d. Mixed 90% hot hit / 10% unique miss+insert on a saturated cache
    let mixed_cache = Arc::new(DocumentCache::with_config(
        DocumentCacheConfig::new()
            .max_entries(512)
            .max_bytes(2 * 1024 * 1024),
    ));
    for i in 0..1024 {
        let q = format!("{{ prefill_{i}: items(n: 1) {{ id }} }}");
        mixed_cache.insert(q, Arc::clone(&small_doc));
    }
    for q in hot8_queries.iter() {
        let doc = Arc::new(ast::parse(q).into_result().unwrap());
        for _ in 0..25 {
            mixed_cache.insert(q.as_str(), Arc::clone(&doc));
            let _ = mixed_cache.get(q);
        }
    }
    let miss_pool: Arc<Vec<String>> = Arc::new(flood_small);
    for &t in &THREAD_COUNTS {
        let c = Arc::clone(&mixed_cache);
        let hot = Arc::clone(&hot8_queries);
        let misses = Arc::clone(&miss_pool);
        let doc = Arc::clone(&small_doc);
        bench_mt_throughput(
            "mixed 90% hit / 10% miss+insert",
            t,
            OPS_PER_THREAD / 2,
            move |tid, n| {
                for i in 0..n {
                    if i % 10 == 0 {
                        let q = &misses[(i + tid * 97) % misses.len()];
                        if black_box(c.get(q)).is_none() {
                            black_box(c.insert(q.as_str(), Arc::clone(&doc)));
                        }
                    } else {
                        let q = &hot[(i + tid) & 7];
                        black_box(c.get(q));
                    }
                }
            },
        );
    }

    println!("\n=== 3. Validation-hook interplay on cache hit (small query, single-threaded) ===");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let make_srv = |mode: &str| {
        let mut b = Server::builder()
            .sdl("type Query { ok: Boolean! }")
            .query("ok", |_| Ok(Value::Boolean(true)));
        match mode {
            "default (cache only)" => {}
            "cache + DocumentOnly (MaxDepth)" => {
                b = b.instrumentation(MaxDepthInstrumentation::new(16));
            }
            "cache + PerRequest (VALIDATE only)" => {
                b = b.instrumentation(NoopPerRequestValidateOnly);
            }
            "cache + PerRequest (ALL phases)" => {
                b = b.instrumentation(NoopPerRequest);
            }
            "cache off" => {
                b = b.document_cache(None);
            }
            _ => unreachable!(),
        }
        b.build().unwrap()
    };
    let q_ok = "{ ok }";
    for mode in [
        "default (cache only)",
        "cache + DocumentOnly (MaxDepth)",
        "cache + PerRequest (VALIDATE only)",
        "cache + PerRequest (ALL phases)",
        "cache off",
    ] {
        let srv = make_srv(mode);
        rt.block_on(srv.execute(Request::new(q_ok)));
        bench_micro(mode, 50_000, |_| {
            let resp = rt.block_on(srv.execute(Request::new(q_ok)));
            black_box(resp);
        });
    }

    println!("\n=== 4. Multi-threaded Server::execute (4T & 8T) ===");
    let srv_hot = Arc::new(
        Server::builder()
            .sdl("type Query { ok: Boolean! }")
            .query("ok", |_| Ok(Value::Boolean(true)))
            .build()
            .unwrap(),
    );
    let srv_queries: Arc<Vec<String>> =
        Arc::new((0..8).map(|i| format!("{{ a{i}: ok }}")).collect());
    for q in srv_queries.iter() {
        rt.block_on(srv_hot.execute(Request::new(q.as_str())));
    }
    let srv_miss_queries: Arc<Vec<String>> =
        Arc::new((0..4096).map(|i| format!("{{ m{i}: ok }}")).collect());

    let srv_off = Arc::new(
        Server::builder()
            .sdl("type Query { ok: Boolean! }")
            .query("ok", |_| Ok(Value::Boolean(true)))
            .document_cache(None)
            .build()
            .unwrap(),
    );

    for &t in &[1, 4, 8] {
        let s = Arc::clone(&srv_hot);
        let qs = Arc::clone(&srv_queries);
        bench_mt_throughput(
            "Server::execute hot-8 (cache on)",
            t,
            25_000,
            move |tid, n| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                for i in 0..n {
                    let q = &qs[(i + tid) & 7];
                    black_box(rt.block_on(s.execute(Request::new(q.as_str()))));
                }
            },
        );
    }
    for &t in &[1, 4, 8] {
        let s = Arc::clone(&srv_off);
        let qs = Arc::clone(&srv_queries);
        bench_mt_throughput(
            "Server::execute hot-8 (cache off)",
            t,
            25_000,
            move |tid, n| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                for i in 0..n {
                    let q = &qs[(i + tid) & 7];
                    black_box(rt.block_on(s.execute(Request::new(q.as_str()))));
                }
            },
        );
    }
    for &t in &[1, 4, 8] {
        let s = Arc::clone(&srv_hot);
        let qs = Arc::clone(&srv_queries);
        let ms = Arc::clone(&srv_miss_queries);
        bench_mt_throughput(
            "Server::execute 80% hit / 20% miss",
            t,
            15_000,
            move |tid, n| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                for i in 0..n {
                    let q = if i % 5 == 0 {
                        &ms[(i + tid * 131) % ms.len()]
                    } else {
                        &qs[(i + tid) & 7]
                    };
                    black_box(rt.block_on(s.execute(Request::new(q.as_str()))));
                }
            },
        );
    }
}
