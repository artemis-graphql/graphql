//! Deterministic allocation-counting global allocator and measurement helpers.
//!
//! Install [`CountingAllocator`] as the `#[global_allocator]` in an allocation-tracking
//! benchmark binary to get deterministic per-operation allocation counts, bytes allocated,
//! and peak live heap deltas.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static DEALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static PEAK_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

/// A lightweight counting wrapper around [`std::alloc::System`].
///
/// # Example
/// ```no_run
/// use artemis_bench::alloc::{CountingAllocator, measure_allocs};
///
/// #[global_allocator]
/// static ALLOC: CountingAllocator = CountingAllocator;
///
/// let (val, report) = measure_allocs(|| vec![1u64, 2, 3]);
/// assert_eq!(val.len(), 3);
/// assert!(report.allocs >= 1);
/// ```
#[derive(Debug, Default, Clone, Copy)]
pub struct CountingAllocator;

#[inline]
fn record_live_increase(delta: u64) {
    let prev = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed);
    let current = prev.saturating_add(delta);
    PEAK_LIVE_BYTES.fetch_max(current, Ordering::Relaxed);
}

#[inline]
fn record_live_decrease(delta: u64) {
    // Saturating update prevents underflow if a deallocation occurs for memory
    // allocated before counters were observed.
    let mut cur = LIVE_BYTES.load(Ordering::Relaxed);
    while let Err(next) = LIVE_BYTES.compare_exchange_weak(
        cur,
        cur.saturating_sub(delta),
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        cur = next;
    }
}

#[allow(unsafe_code)]
// SAFETY: Delegates all allocation operations directly to `std::alloc::System`
// while maintaining atomic accounting counters.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Forwarded directly to `System::alloc` with identical `layout`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let size = layout.size() as u64;
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
            record_live_increase(size);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Forwarded directly to `System::alloc_zeroed` with identical `layout`.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            let size = layout.size() as u64;
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
            record_live_increase(size);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let size = layout.size() as u64;
        DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        DEALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
        record_live_decrease(size);
        // SAFETY: Forwarded directly to `System::dealloc` with identical `ptr` and `layout`.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Forwarded directly to `System::realloc` with identical arguments.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let old_size = layout.size() as u64;
            let new_size_u64 = new_size as u64;
            REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            if new_size_u64 >= old_size {
                let delta = new_size_u64 - old_size;
                ALLOC_BYTES.fetch_add(delta, Ordering::Relaxed);
                record_live_increase(delta);
            } else {
                let delta = old_size - new_size_u64;
                DEALLOC_BYTES.fetch_add(delta, Ordering::Relaxed);
                record_live_decrease(delta);
            }
        }
        new_ptr
    }
}

/// Raw snapshot of the global allocation counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AllocSnapshot {
    /// Total `alloc` + `alloc_zeroed` calls.
    pub alloc_count: u64,
    /// Total `dealloc` calls.
    pub dealloc_count: u64,
    /// Total `realloc` calls.
    pub realloc_count: u64,
    /// Total bytes allocated (including realloc growth).
    pub alloc_bytes: u64,
    /// Total bytes deallocated (including realloc shrinkage).
    pub dealloc_bytes: u64,
    /// Current live bytes tracked by the allocator.
    pub live_bytes: u64,
    /// Peak live bytes observed since the last peak reset.
    pub peak_live_bytes: u64,
}

impl AllocSnapshot {
    /// Capture the current values of the global counters.
    pub fn current() -> Self {
        Self {
            alloc_count: ALLOC_COUNT.load(Ordering::Relaxed),
            dealloc_count: DEALLOC_COUNT.load(Ordering::Relaxed),
            realloc_count: REALLOC_COUNT.load(Ordering::Relaxed),
            alloc_bytes: ALLOC_BYTES.load(Ordering::Relaxed),
            dealloc_bytes: DEALLOC_BYTES.load(Ordering::Relaxed),
            live_bytes: LIVE_BYTES.load(Ordering::Relaxed),
            peak_live_bytes: PEAK_LIVE_BYTES.load(Ordering::Relaxed),
        }
    }
}

/// Allocation statistics recorded across a measured closure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AllocReport {
    /// Number of `alloc` / `alloc_zeroed` calls during the closure.
    pub allocs: u64,
    /// Number of `dealloc` calls during the closure.
    pub deallocs: u64,
    /// Number of `realloc` calls during the closure.
    pub reallocs: u64,
    /// Total bytes allocated during the closure.
    pub bytes_allocated: u64,
    /// Total bytes deallocated during the closure.
    pub bytes_deallocated: u64,
    /// Peak live heap bytes above the baseline observed during the closure.
    pub peak_live_bytes: u64,
    /// Net live heap bytes remaining above the baseline after the closure returned.
    pub net_live_bytes: i64,
}

impl AllocReport {
    /// Compute the delta between a `before` and `after` snapshot.
    pub fn diff(before: AllocSnapshot, after: AllocSnapshot) -> Self {
        let net_live_bytes = i64::try_from(after.live_bytes)
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(before.live_bytes).unwrap_or(i64::MAX));
        Self {
            allocs: after.alloc_count.saturating_sub(before.alloc_count),
            deallocs: after.dealloc_count.saturating_sub(before.dealloc_count),
            reallocs: after.realloc_count.saturating_sub(before.realloc_count),
            bytes_allocated: after.alloc_bytes.saturating_sub(before.alloc_bytes),
            bytes_deallocated: after.dealloc_bytes.saturating_sub(before.dealloc_bytes),
            peak_live_bytes: after.peak_live_bytes.saturating_sub(before.live_bytes),
            net_live_bytes,
        }
    }

    /// Allocations per operation (including reallocs in total heap operations if desired;
    /// this returns `allocs / ops`).
    #[allow(clippy::cast_precision_loss)]
    pub fn allocs_per_op(&self, ops: u64) -> f64 {
        if ops == 0 {
            0.0
        } else {
            self.allocs as f64 / ops as f64
        }
    }

    /// Bytes allocated per operation.
    #[allow(clippy::cast_precision_loss)]
    pub fn bytes_per_op(&self, ops: u64) -> f64 {
        if ops == 0 {
            0.0
        } else {
            self.bytes_allocated as f64 / ops as f64
        }
    }
}

/// Measure allocations performed while executing `f`.
///
/// Resets the tracked peak live bytes to the current live bytes immediately before
/// invoking `f`, so [`AllocReport::peak_live_bytes`] reflects the peak delta incurred
/// during `f`. Note that this assumes single-threaded measurement (or isolated
/// benchmark sections) because counters are process-wide.
pub fn measure_allocs<F, R>(f: F) -> (R, AllocReport)
where
    F: FnOnce() -> R,
{
    let live_now = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_LIVE_BYTES.store(live_now, Ordering::Relaxed);
    let before = AllocSnapshot::current();
    let result = f();
    let after = AllocSnapshot::current();
    (result, AllocReport::diff(before, after))
}

/// Print a formatted allocation summary table to stdout.
pub fn print_alloc_table(rows: &[(&str, u64, AllocReport)]) {
    println!(
        "{:<42} {:>8} {:>10} {:>10} {:>12} {:>10} {:>12}",
        "Workload", "Ops", "Allocs", "Allocs/op", "Bytes", "Bytes/op", "Peak Live"
    );
    println!("{}", "-".repeat(110));
    for (name, ops, report) in rows {
        println!(
            "{:<42} {:>8} {:>10} {:>10.2} {:>12} {:>10.1} {:>12}",
            name,
            ops,
            report.allocs,
            report.allocs_per_op(*ops),
            report.bytes_allocated,
            report.bytes_per_op(*ops),
            report.peak_live_bytes,
        );
    }
}
