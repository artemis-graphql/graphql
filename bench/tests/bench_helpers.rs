//! Unit tests for `artemis-bench` helpers.

use std::time::Duration;

use artemis_bench::alloc::{AllocReport, AllocSnapshot};
use artemis_bench::corpora::dataloader;
use artemis_bench::latency::{LatencyRecorder, format_ns};

#[test]
fn latency_recorder_computes_percentiles() {
    let mut recorder = LatencyRecorder::new();
    for i in 1..=1000u64 {
        recorder.record_ns(i * 100);
    }
    recorder.record(Duration::from_micros(250));

    let summary = recorder.summary();
    assert_eq!(summary.count, 1001);
    assert!(summary.p50_ns >= 49_000 && summary.p50_ns <= 51_000);
    assert!(summary.p99_ns >= 98_000 && summary.p99_ns <= 102_000);
    assert!(summary.max_ns >= 250_000);

    assert_eq!(format_ns(500), "500 ns");
    assert_eq!(format_ns(1_500), "1.50 us");
    assert_eq!(format_ns(2_500_000), "2.50 ms");
}

#[test]
fn alloc_report_diff_and_per_op() {
    let before = AllocSnapshot {
        alloc_count: 10,
        dealloc_count: 5,
        realloc_count: 1,
        alloc_bytes: 1_000,
        dealloc_bytes: 400,
        live_bytes: 600,
        peak_live_bytes: 600,
    };
    let after = AllocSnapshot {
        alloc_count: 110,
        dealloc_count: 105,
        realloc_count: 3,
        alloc_bytes: 11_000,
        dealloc_bytes: 10_400,
        live_bytes: 600,
        peak_live_bytes: 2_600,
    };

    let report = AllocReport::diff(before, after);
    assert_eq!(report.allocs, 100);
    assert_eq!(report.deallocs, 100);
    assert_eq!(report.reallocs, 2);
    assert_eq!(report.bytes_allocated, 10_000);
    assert_eq!(report.peak_live_bytes, 2_000);
    assert_eq!(report.net_live_bytes, 0);
    assert!((report.allocs_per_op(50) - 2.0).abs() < f64::EPSILON);
    assert!((report.bytes_per_op(50) - 200.0).abs() < f64::EPSILON);
}

#[test]
fn dataloader_corpora_are_deterministic() {
    assert_eq!(dataloader::unique_keys(5), vec![0, 1, 2, 3, 4]);

    let dup_a = dataloader::duplicated_keys(100, 10, 42);
    let dup_b = dataloader::duplicated_keys(100, 10, 42);
    assert_eq!(dup_a, dup_b);
    assert!(dup_a.iter().all(|&k| k < 10));

    let zipf_a = dataloader::zipf_keys(500, 50, 1.1, 7);
    let zipf_b = dataloader::zipf_keys(500, 50, 1.1, 7);
    assert_eq!(zipf_a, zipf_b);
    let hot_count = zipf_a.iter().filter(|&&k| k < 5).count();
    assert!(
        hot_count > 150,
        "zipf distribution should concentrate on hot keys"
    );
}

#[test]
fn federation_representations_are_deterministic() {
    use artemis_bench::corpora::federation::{EntityMix, representations};
    assert_eq!(
        representations(2, EntityMix::SingleType),
        r#"[{ __typename: "Product", id: "p-0" }, { __typename: "Product", id: "p-1" }]"#
    );
    let mixed = representations(8, EntityMix::MixedTypes);
    assert_eq!(mixed.matches("\"Product\"").count(), 4);
    assert_eq!(mixed.matches("\"ProductResearch\"").count(), 2);
    assert_eq!(mixed.matches("\"User\"").count(), 2);
    assert_eq!(
        representations(3, EntityMix::Requires)
            .matches("yearsOfEmployment")
            .count(),
        3
    );
    assert_eq!(representations(0, EntityMix::Requires), "[]");
}
