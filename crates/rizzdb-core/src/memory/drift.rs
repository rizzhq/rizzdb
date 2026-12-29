//! Lock-free `MemoryDriftTracker` measuring real-vs-reserved allocation drift (`ADR-0113`).
//!
//! Inspired by Apache DataFusion's `MemoryDriftTracker` (`datafusion/execution/src/memory_pool/drift.rs`),
//! this tracker observes `drift = (allocated - baseline) - reserved` on every reservation delta or
//! explicit sample without taking any mutex on the hot path or on peak updates, making it safe to
//! call from lock-free [`MemoryManager`] counters and inside `CommitSection`.

use alloc::sync::Arc;
#[cfg(not(loom))]
use core::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

use super::MemoryManager;

/// Callback returning live process-wide allocated bytes (e.g. `CountingAlloc::live()`).
pub type AllocatedBytesFn = Arc<dyn Fn() -> usize + Send + Sync>;

/// Default positive drift increase (64 MiB) before counting another threshold breach.
pub const DEFAULT_DRIFT_THRESHOLD_BYTES: usize = 64 * 1024 * 1024;

/// Point-in-time observation of live and peak allocation drift (`allocated - reserved`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DriftSnapshot {
    /// Live process-wide allocated bytes reported by the allocator callback.
    pub allocated_bytes: usize,
    /// Process-wide baseline subtracted from `allocated_bytes` (set via [`MemoryDriftTracker::rearm`]).
    pub baseline_allocated_bytes: usize,
    /// Tracked reserved bytes at the time of observation.
    pub reserved_bytes: usize,
    /// Signed drift: `(allocated_bytes - baseline_allocated_bytes) - reserved_bytes`.
    pub drift_bytes: i64,
    /// Non-negative untracked bytes (`drift_bytes.max(0) as u64`).
    pub untracked_bytes: u64,
    /// Highest `drift_bytes` recorded since creation or the last [`MemoryDriftTracker::reset_peak`].
    pub peak_drift_bytes: i64,
    /// Highest non-negative untracked bytes recorded (`peak_drift_bytes.max(0) as u64`).
    pub peak_untracked_bytes: u64,
    /// Number of times positive drift rose by at least `threshold_bytes` above the re-armed watermark.
    pub threshold_breaches: u64,
    /// Total number of observations recorded.
    pub samples: u64,
}

/// Lock-free tracker comparing real heap allocations against engine-reserved memory (`ADR-0113`).
///
/// Tracks:
/// - signed current drift `(allocated - baseline) - reserved`,
/// - lock-free high-water peak drift,
/// - DataFusion-style re-arming watermark: when positive drift drops below `last_watermark`, the
///   watermark lowers so a subsequent rise of `threshold_bytes` is detected again.
pub struct MemoryDriftTracker {
    allocated: AllocatedBytesFn,
    threshold_bytes: usize,
    baseline_allocated: AtomicUsize,
    reserved: AtomicUsize,
    current_drift: AtomicI64,
    peak_drift: AtomicI64,
    last_watermark: AtomicI64,
    threshold_breaches: AtomicU64,
    samples: AtomicU64,
}

impl core::fmt::Debug for MemoryDriftTracker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MemoryDriftTracker")
            .field("threshold_bytes", &self.threshold_bytes)
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl MemoryDriftTracker {
    /// Creates a lock-free drift tracker backed by `allocated` with [`DEFAULT_DRIFT_THRESHOLD_BYTES`].
    #[must_use]
    pub fn new(allocated: AllocatedBytesFn) -> Self {
        Self::with_threshold(allocated, DEFAULT_DRIFT_THRESHOLD_BYTES)
    }

    /// Creates a lock-free drift tracker backed by `allocated` and an explicit breach threshold.
    #[must_use]
    pub fn with_threshold(allocated: AllocatedBytesFn, threshold_bytes: usize) -> Self {
        Self {
            allocated,
            threshold_bytes: threshold_bytes.max(1),
            baseline_allocated: AtomicUsize::new(0),
            reserved: AtomicUsize::new(0),
            current_drift: AtomicI64::new(0),
            peak_drift: AtomicI64::new(0),
            last_watermark: AtomicI64::new(0),
            threshold_breaches: AtomicU64::new(0),
            samples: AtomicU64::new(0),
        }
    }

    /// Invokes the process-allocated callback without unwinding so callers inside `unsafe impl
    /// Allocator` hooks (`AccountingAlloc`, `BoundedAlloc::release`) preserve unwind safety.
    #[inline]
    fn sample_allocated_no_unwind(&self) -> Option<usize> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.allocated)())).ok()
    }

    /// Re-arms the tracker around the current allocator live bytes and `reserved_bytes`: sets
    /// `baseline_allocated = allocated() - reserved_bytes` (so initial drift starts at `0`),
    /// clears peaks, lowers the breach watermark to `0`, and clears breach counts.
    ///
    /// Useful between queries or workload phases to isolate per-query `untracked_bytes` drift
    /// from steady-state engine/runtime allocations.
    pub fn rearm(&self, reserved_bytes: usize) -> DriftSnapshot {
        let alloc = self.sample_allocated_no_unwind().unwrap_or(0);
        let baseline = alloc.saturating_sub(reserved_bytes);
        self.baseline_allocated.store(baseline, Ordering::Release);
        self.reserved.store(reserved_bytes, Ordering::Release);
        self.current_drift.store(0, Ordering::Release);
        self.peak_drift.store(0, Ordering::Release);
        self.last_watermark.store(0, Ordering::Release);
        self.threshold_breaches.store(0, Ordering::Release);
        self.samples.store(0, Ordering::Release);
        self.observe_inner(reserved_bytes, false)
    }

    /// Resets `peak_drift`, `last_watermark`, and `threshold_breaches` while keeping the current
    /// baseline.
    pub fn reset_peak(&self) {
        let cur = self.current_drift.load(Ordering::Relaxed);
        self.peak_drift.store(cur, Ordering::Relaxed);
        self.last_watermark.store(cur.max(0), Ordering::Relaxed);
        self.threshold_breaches.store(0, Ordering::Relaxed);
    }

    /// Records a positive reservation delta on standalone consumers and observes current drift.
    pub fn grew(&self, additional: usize) -> DriftSnapshot {
        let mut cur = self.reserved.load(Ordering::Relaxed);
        let reserved = loop {
            let next = cur.saturating_add(additional);
            match self.reserved.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(actual) => cur = actual,
            }
        };
        self.observe_inner(reserved, false)
    }

    /// Records a negative reservation delta on standalone consumers and observes current drift.
    pub fn shrank(&self, shrink: usize) -> DriftSnapshot {
        let mut cur = self.reserved.load(Ordering::Relaxed);
        let reserved = loop {
            let next = cur.saturating_sub(shrink);
            match self.reserved.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(actual) => cur = actual,
            }
        };
        self.observe_inner(reserved, false)
    }

    /// Samples drift against an explicit `reserved_bytes` count (for example
    /// `MemoryManager::total_used()`), updating high-water peak and re-arming watermark lock-free.
    ///
    /// Guaranteed never to unwind even if the configured [`AllocatedBytesFn`] panics.
    #[inline]
    pub fn observe(&self, reserved_bytes: usize) -> DriftSnapshot {
        self.observe_inner(reserved_bytes, true)
    }

    #[inline]
    fn observe_inner(&self, reserved_bytes: usize, update_reserved: bool) -> DriftSnapshot {
        if update_reserved {
            self.reserved.store(reserved_bytes, Ordering::Relaxed);
        }
        let Some(allocated_bytes) = self.sample_allocated_no_unwind() else {
            let drift_bytes = self.current_drift.load(Ordering::Relaxed);
            let peak_drift_bytes = self.peak_drift.load(Ordering::Relaxed);
            return DriftSnapshot {
                allocated_bytes: 0,
                baseline_allocated_bytes: self.baseline_allocated.load(Ordering::Acquire),
                reserved_bytes,
                drift_bytes,
                untracked_bytes: drift_bytes.max(0) as u64,
                peak_drift_bytes,
                peak_untracked_bytes: peak_drift_bytes.max(0) as u64,
                threshold_breaches: self.threshold_breaches.load(Ordering::Relaxed),
                samples: self.samples.load(Ordering::Relaxed),
            };
        };
        let baseline_allocated_bytes = self.baseline_allocated.load(Ordering::Acquire);

        let alloc_i = i64::try_from(allocated_bytes).unwrap_or(i64::MAX);
        let base_i = i64::try_from(baseline_allocated_bytes).unwrap_or(i64::MAX);
        let res_i = i64::try_from(reserved_bytes).unwrap_or(i64::MAX);
        let drift = alloc_i.saturating_sub(base_i).saturating_sub(res_i);

        self.current_drift.store(drift, Ordering::Relaxed);
        let prev_peak = self.peak_drift.fetch_max(drift, Ordering::Relaxed);
        let peak_drift_bytes = prev_peak.max(drift);
        let samples = self
            .samples
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);

        // Lock-free re-arming watermark (DataFusion `drift.rs` pattern):
        // - If positive drift rises by >= threshold_bytes above `last_watermark`, advance watermark
        //   and count a breach.
        // - If positive drift falls below `last_watermark`, lower the watermark so future rises
        //   are caught again.
        let untracked_i = drift.max(0);
        let thresh_i = i64::try_from(self.threshold_bytes).unwrap_or(i64::MAX);
        let last = self.last_watermark.load(Ordering::Relaxed);
        let rose = untracked_i >= last.saturating_add(thresh_i);
        if (rose || untracked_i < last)
            && self
                .last_watermark
                .compare_exchange(last, untracked_i, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            && rose
        {
            self.threshold_breaches.fetch_add(1, Ordering::Relaxed);
        }

        DriftSnapshot {
            allocated_bytes,
            baseline_allocated_bytes,
            reserved_bytes,
            drift_bytes: drift,
            untracked_bytes: untracked_i as u64,
            peak_drift_bytes,
            peak_untracked_bytes: peak_drift_bytes.max(0) as u64,
            threshold_breaches: self.threshold_breaches.load(Ordering::Relaxed),
            samples,
        }
    }

    /// Convenience sample against `manager.total_used()`.
    #[inline]
    pub fn sample_manager(&self, manager: &MemoryManager) -> DriftSnapshot {
        self.observe(usize::try_from(manager.total_used()).unwrap_or(usize::MAX))
    }

    /// Returns a point-in-time snapshot without mutating watermarks or sample counts.
    #[must_use]
    pub fn snapshot(&self) -> DriftSnapshot {
        let allocated_bytes = self.sample_allocated_no_unwind().unwrap_or(0);
        let baseline_allocated_bytes = self.baseline_allocated.load(Ordering::Acquire);
        let reserved_bytes = self.reserved.load(Ordering::Relaxed);
        let alloc_i = i64::try_from(allocated_bytes).unwrap_or(i64::MAX);
        let base_i = i64::try_from(baseline_allocated_bytes).unwrap_or(i64::MAX);
        let res_i = i64::try_from(reserved_bytes).unwrap_or(i64::MAX);
        let drift_bytes = alloc_i.saturating_sub(base_i).saturating_sub(res_i);
        let peak_drift_bytes = self.peak_drift.load(Ordering::Relaxed).max(drift_bytes);
        DriftSnapshot {
            allocated_bytes,
            baseline_allocated_bytes,
            reserved_bytes,
            drift_bytes,
            untracked_bytes: drift_bytes.max(0) as u64,
            peak_drift_bytes,
            peak_untracked_bytes: peak_drift_bytes.max(0) as u64,
            threshold_breaches: self.threshold_breaches.load(Ordering::Relaxed),
            samples: self.samples.load(Ordering::Relaxed),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn drift_tracker_records_peak_and_rearms_on_drop() {
        let live = Arc::new(AtomicUsize::new(10_000));
        let live_c = Arc::clone(&live);
        let tracker = MemoryDriftTracker::with_threshold(
            Arc::new(move || live_c.load(Ordering::Relaxed)),
            1_000,
        );

        // Initial grow: allocated 10_000, reserved 4_000 -> drift +6_000 (breach #1).
        let s1 = tracker.grew(4_000);
        assert_eq!(s1.drift_bytes, 6_000);
        assert_eq!(s1.untracked_bytes, 6_000);
        assert_eq!(s1.peak_drift_bytes, 6_000);
        assert_eq!(s1.threshold_breaches, 1);

        // Small rise (+500 < threshold 1_000): peak updates, no new breach.
        live.store(10_500, Ordering::Relaxed);
        let s2 = tracker.observe(4_000);
        assert_eq!(s2.peak_drift_bytes, 6_500);
        assert_eq!(s2.threshold_breaches, 1);

        // Drift drops to 0 -> re-arms watermark down to 0.
        live.store(4_000, Ordering::Relaxed);
        let s3 = tracker.observe(4_000);
        assert_eq!(s3.drift_bytes, 0);
        assert_eq!(s3.peak_drift_bytes, 6_500);
        assert_eq!(s3.threshold_breaches, 1);

        // Subsequent rise of +1_500 triggers breach #2 thanks to re-arming!
        live.store(5_500, Ordering::Relaxed);
        let s4 = tracker.observe(4_000);
        assert_eq!(s4.drift_bytes, 1_500);
        assert_eq!(s4.threshold_breaches, 2);

        // Full rearm zeros baseline-adjusted drift and peaks.
        let s5 = tracker.rearm(4_000);
        assert_eq!(s5.drift_bytes, 0);
        assert_eq!(s5.peak_drift_bytes, 0);
        assert_eq!(s5.threshold_breaches, 0);
    }

    #[test]
    fn memory_manager_attached_drift_tracker_observes_reservations() {
        let live = Arc::new(AtomicUsize::new(100_000));
        let live_c = Arc::clone(&live);
        let tracker = Arc::new(MemoryDriftTracker::with_threshold(
            Arc::new(move || live_c.load(Ordering::Relaxed)),
            4_096,
        ));
        let mgr = MemoryManager::new(1 << 20);
        mgr.attach_drift_tracker(Arc::clone(&tracker));

        let g = mgr.reserve_hard(crate::MemoryClass::Query, 20_000).unwrap();
        // Allocated 100_000, reserved 20_000 -> drift 80_000.
        let snap = tracker.snapshot();
        assert_eq!(snap.reserved_bytes, 20_000);
        assert_eq!(snap.drift_bytes, 80_000);
        assert!(snap.samples >= 1);

        drop(g);
        let snap2 = tracker.snapshot();
        assert_eq!(snap2.reserved_bytes, 0);
        assert_eq!(snap2.drift_bytes, 100_000);
    }
}
