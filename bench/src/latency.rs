//! `hdrhistogram`-backed latency recording and percentile reporting helpers.

use std::time::{Duration, Instant};

use hdrhistogram::Histogram;

/// Records latency samples in nanoseconds and computes accurate tail percentiles.
pub struct LatencyRecorder {
    histogram: Histogram<u64>,
}

impl Default for LatencyRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyRecorder {
    /// Create a new auto-resizing latency recorder with 3 significant figures of precision.
    pub fn new() -> Self {
        let mut histogram = Histogram::<u64>::new(3).expect("valid sigfigs");
        histogram.auto(true);
        Self { histogram }
    }

    /// Record a single latency sample in nanoseconds.
    pub fn record_ns(&mut self, ns: u64) {
        let _ = self.histogram.record(ns);
    }

    /// Record a single [`Duration`] sample.
    pub fn record(&mut self, duration: Duration) {
        let ns = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.record_ns(ns);
    }

    /// Time a closure and record its wall-clock latency.
    pub fn time<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let start = Instant::now();
        let out = f();
        self.record(start.elapsed());
        out
    }

    /// Produce a summary of the recorded latency distribution.
    pub fn summary(&self) -> LatencySummary {
        LatencySummary {
            count: self.histogram.len(),
            min_ns: self.histogram.min(),
            mean_ns: self.histogram.mean(),
            p50_ns: self.histogram.value_at_quantile(0.50),
            p90_ns: self.histogram.value_at_quantile(0.90),
            p95_ns: self.histogram.value_at_quantile(0.95),
            p99_ns: self.histogram.value_at_quantile(0.99),
            p999_ns: self.histogram.value_at_quantile(0.999),
            max_ns: self.histogram.max(),
        }
    }

    /// Reset all recorded samples.
    pub fn reset(&mut self) {
        self.histogram.reset();
    }
}

/// Summary statistics for a recorded latency distribution (values in nanoseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LatencySummary {
    /// Number of recorded samples.
    pub count: u64,
    /// Minimum observed latency (ns).
    pub min_ns: u64,
    /// Arithmetic mean latency (ns).
    pub mean_ns: f64,
    /// 50th percentile / median latency (ns).
    pub p50_ns: u64,
    /// 90th percentile latency (ns).
    pub p90_ns: u64,
    /// 95th percentile latency (ns).
    pub p95_ns: u64,
    /// 99th percentile latency (ns).
    pub p99_ns: u64,
    /// 99.9th percentile latency (ns).
    pub p999_ns: u64,
    /// Maximum observed latency (ns).
    pub max_ns: u64,
}

/// Format a nanosecond duration into a compact human-readable string (`ns`, `us`, `ms`, `s`).
#[allow(clippy::cast_precision_loss)]
pub fn format_ns(ns: u64) -> String {
    if ns < 1_000 {
        format!("{ns} ns")
    } else if ns < 1_000_000 {
        format!("{:.2} us", ns as f64 / 1_000.0)
    } else if ns < 1_000_000_000 {
        format!("{:.2} ms", ns as f64 / 1_000_000.0)
    } else {
        format!("{:.2} s", ns as f64 / 1_000_000_000.0)
    }
}

/// Print a formatted percentile latency table to stdout.
pub fn print_latency_table(rows: &[(&str, LatencySummary)]) {
    println!(
        "{:<42} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "Workload", "Samples", "p50", "p95", "p99", "p99.9", "max"
    );
    println!("{}", "-".repeat(106));
    for (name, summary) in rows {
        println!(
            "{:<42} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10}",
            name,
            summary.count,
            format_ns(summary.p50_ns),
            format_ns(summary.p95_ns),
            format_ns(summary.p99_ns),
            format_ns(summary.p999_ns),
            format_ns(summary.max_ns),
        );
    }
}
