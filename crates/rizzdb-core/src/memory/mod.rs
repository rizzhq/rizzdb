//! Unified lock-free engine memory accounting with fixed per-component shares (`ADR-0088`).
//!
//! One [`MemoryManager`] per engine partitions `total_budget` into fixed shares ([`MemoryShares`])
//! across all memory classes ([`MemoryClass`]) so no component absorbs another's overage:
//! - [`MemoryClass::Cache`]: evictable read caches (`BlockCache`, `RowCache`) — default 37.5%.
//! - [`MemoryClass::WriteBuffer`]: LSM active/frozen memtables, `KeyLog`, and backfill sort
//!   buffers — default 18.75%.
//! - [`MemoryClass::IndexDelta`]: derived index active/frozen deltas (bitmap, JSON bitmap, FTS) —
//!   default 12.5%.
//! - [`MemoryClass::Query`]: SQL query operator buffers, `QueryMemoryPool`, portals, and `COPY` —
//!   default 12.5% (or explicitly overridden via `DatabaseConfig::query_memory_limit`).
//! - [`MemoryClass::ResidentMeta`]: pinned run metadata (until evicted through `Cache`),
//!   `ConflictTable`, and segment directory metadata — default 6.25%.
//! - [`MemoryClass::TxnSpill`]: transaction write-set buffers, `IdSpillBuffer`, `RowSpillBuffer`,
//!   and row-lock entries — default 6.25%.
//! - [`MemoryClass::MaintenanceRecovery`]: flush/compaction cluster & merge buffers,
//!   `BulkKeySorter`, and WAL recovery segment buffers — default 6.25%.
//!
//! All accounting uses lock-free atomics so any layer (including inside `CommitSection`, `Drop`,
//! and `loom`/`shuttle` schedules) can update counters in O(1) without introducing lock ranks.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use ::alloc::sync::Arc;
#[cfg(all(test, not(loom)))]
use core::sync::atomic::{AtomicBool, AtomicU64};
#[cfg(not(loom))]
use core::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
#[cfg(all(test, loom))]
use loom::sync::atomic::{AtomicBool, AtomicU64};
#[cfg(loom)]
use loom::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

mod accounting_vec;
pub mod alloc;
pub mod arbitrator;
mod arbitrator_accounting;
pub mod collections;
#[cfg(feature = "std")]
pub mod drift;
mod ledger;
pub mod slab_bitmap;
pub use alloc::{AccountingAlloc, AccountingBuf, AccountingVec, TrackedBuf, TrackedVec};
#[cfg(feature = "std")]
pub use alloc::{
    CountingAlloc, QueryAllocPauseGuard, QueryAllocScope, QueryAllocSnapshot, QueryAllocStats,
};
pub use arbitrator::{
    ArbitratorAccounting, ArbitratorSnapshot, DEFAULT_RELEASE_DELAY_NANOS, DEFAULT_SLAB_BYTES,
    ExternalUsage, HysteresisState, OutOfMemory, Slab, SlabOwner, SlabSlice,
    can_release_hysteresis, default_cache_ceiling, default_work_reserve,
};
#[cfg(feature = "std")]
pub use arbitrator::{MemoryArbitrator, MonotonicNanosHook, PressureGuard, WorkSlab};
#[cfg(feature = "std")]
pub use drift::{
    AllocatedBytesFn, DEFAULT_DRIFT_THRESHOLD_BYTES, DriftSnapshot, MemoryDriftTracker,
};
#[cfg(feature = "std")]
use ledger::{CacheShedGuard, ReclaimOwnerGuard, current_reclaim_thread_id};
use ledger::{ClaimOutcome, SharedMemoryLedger, clamp_non_neg};
pub use slab_bitmap::{
    MAX_SLAB_SLOTS, NUM_SIZE_CLASSES, SIZE_CLASS_BYTES, SLAB_NONE_IDX, SlabSlotBitmap,
    size_class_for, valid_slot_mask,
};

/// Pure capacity-doubling and byte-delta calculation for [`TrackedVec`] growth (`ADR-0113`).
///
/// Returns `(target_cap, delta_bytes)` matching `alloc::raw_vec` amortized growth so soft-limit
/// reclamation and budget errors request the exact delta `BoundedAlloc::grow` needs.
#[inline]
#[must_use]
pub(crate) fn compute_reserve_growth_bytes(
    elem: usize,
    len: usize,
    old_cap: usize,
    additional: usize,
    exact: bool,
) -> (usize, usize) {
    if elem == 0 {
        return (old_cap, 0);
    }
    let required_cap = len.saturating_add(additional);
    if required_cap <= old_cap {
        return (old_cap, 0);
    }
    let target_cap = if exact {
        required_cap
    } else {
        let min_non_zero = if elem == 1 {
            8
        } else if elem <= 1024 {
            4
        } else {
            1
        };
        old_cap
            .saturating_mul(2)
            .max(required_cap)
            .max(min_non_zero)
    };
    (
        target_cap,
        target_cap.saturating_sub(old_cap).saturating_mul(elem),
    )
}
pub use collections::{
    TrackedArc, TrackedHashMap, TrackedHashMapIntoIter, TrackedHashSet, TrackedHashSetIntoIter,
    TrackedString,
};

use crate::{Error, Result};

/// Categorized memory consumer classes tracked by [`MemoryManager`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MemoryClass {
    /// Evictable read caches (`BlockCache` and `RowCache`).
    Cache = 0,
    /// LSM active/frozen memtables, `KeyLog`, and online index backfill sort buffers.
    WriteBuffer = 1,
    /// Active and frozen derived index deltas (`BitmapSegmentStore`, `JsonBitmapStore`,
    /// `FtsStore`).
    IndexDelta = 2,
    /// SQL query operator buffers, `QueryMemoryPool` statements, portals, and `COPY` buffers.
    Query = 3,
    /// Pinned non-evictable metadata (run metadata before eviction, `ConflictTable`, segment
    /// descriptors).
    ResidentMeta = 4,
    /// Transaction write-set buffers, `IdSpillBuffer`, `RowSpillBuffer`, spill merge buffers,
    /// and row-lock entries.
    TxnSpill = 5,
    /// Background maintenance and recovery buffers (`FlushJob`, `Compaction`, `BulkKeySorter`,
    /// WAL replay segments).
    MaintenanceRecovery = 6,
}

impl MemoryClass {
    /// Number of distinct [`MemoryClass`] variants.
    pub const COUNT: usize = 7;

    /// All memory classes in discriminant order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Cache,
        Self::WriteBuffer,
        Self::IndexDelta,
        Self::Query,
        Self::ResidentMeta,
        Self::TxnSpill,
        Self::MaintenanceRecovery,
    ];

    /// Stable lowercase identifier for metrics and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cache => "cache",
            Self::WriteBuffer => "write_buffer",
            Self::IndexDelta => "index_delta",
            Self::Query => "query",
            Self::ResidentMeta => "resident_meta",
            Self::TxnSpill => "txn_spill",
            Self::MaintenanceRecovery => "maintenance_recovery",
        }
    }

    #[inline]
    const fn index(self) -> usize {
        self as usize
    }
}

/// Fixed per-class byte caps for one engine [`MemoryManager`] (`ADR-0088`).
///
/// All seven shares partition `total_budget` cleanly (`6/16 + 3/16 + 2/16 + 2/16 + 1/16 + 1/16 +
/// 1/16 = 16/16 <= 100%`) so their sum never exceeds `total_budget`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryShares {
    /// Evictable read caches (`BlockCache` + `RowCache`). Default: `6/16` (37.5%).
    pub cache: u64,
    /// LSM active/frozen memtables, `KeyLog`, and backfill sort buffers. Default: `3/16` (18.75%).
    pub write_buffer: u64,
    /// Active and frozen derived index deltas. Default: `2/16` (12.5%).
    pub index_delta: u64,
    /// SQL `QueryMemoryPool` share. Default: `2/16` (12.5%).
    pub query: u64,
    /// Pinned metadata (`ConflictTable`, segment descriptors, non-evictable run metadata).
    /// Default: `1/16` (6.25%).
    pub resident_meta: u64,
    /// Transaction write-set and spill buffers. Default: `1/16` (6.25%).
    pub txn_spill: u64,
    /// Transient flush, compaction, and recovery working buffers. Default: `1/16` (6.25%).
    pub maintenance_recovery: u64,
}

impl MemoryShares {
    /// Derives default fixed shares from `total_budget` (`u64::MAX` produces unlimited shares).
    #[must_use]
    pub const fn from_budget(total_budget: u64) -> Self {
        if total_budget == u64::MAX {
            return Self::unlimited();
        }
        let sixteenth = total_budget / 16;
        Self {
            cache: sixteenth * 6,
            write_buffer: sixteenth * 3,
            index_delta: sixteenth * 2,
            query: sixteenth * 2,
            resident_meta: sixteenth,
            txn_spill: sixteenth,
            maintenance_recovery: sixteenth,
        }
    }

    /// Unbounded shares (`u64::MAX` per class).
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            cache: u64::MAX,
            write_buffer: u64::MAX,
            index_delta: u64::MAX,
            query: u64::MAX,
            resident_meta: u64::MAX,
            txn_spill: u64::MAX,
            maintenance_recovery: u64::MAX,
        }
    }

    /// Returns a copy with `cache` overridden.
    #[must_use]
    pub const fn with_cache(mut self, bytes: u64) -> Self {
        self.cache = bytes;
        self
    }

    /// Returns a copy with `write_buffer` overridden.
    #[must_use]
    pub const fn with_write_buffer(mut self, bytes: u64) -> Self {
        self.write_buffer = bytes;
        self
    }

    /// Returns a copy with `index_delta` overridden.
    #[must_use]
    pub const fn with_index_delta(mut self, bytes: u64) -> Self {
        self.index_delta = bytes;
        self
    }

    /// Returns a copy with `query` overridden.
    #[must_use]
    pub const fn with_query(mut self, bytes: u64) -> Self {
        self.query = bytes;
        self
    }

    /// Returns a copy with `resident_meta` overridden.
    #[must_use]
    pub const fn with_resident_meta(mut self, bytes: u64) -> Self {
        self.resident_meta = bytes;
        self
    }

    /// Returns a copy with `txn_spill` overridden.
    #[must_use]
    pub const fn with_txn_spill(mut self, bytes: u64) -> Self {
        self.txn_spill = bytes;
        self
    }

    /// Returns a copy with `maintenance_recovery` overridden.
    #[must_use]
    pub const fn with_maintenance_recovery(mut self, bytes: u64) -> Self {
        self.maintenance_recovery = bytes;
        self
    }

    /// Sum of all seven fixed shares (saturating).
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.cache
            .saturating_add(self.write_buffer)
            .saturating_add(self.index_delta)
            .saturating_add(self.query)
            .saturating_add(self.resident_meta)
            .saturating_add(self.txn_spill)
            .saturating_add(self.maintenance_recovery)
    }

    /// Derives shares from `total_budget` while targeting `query_limit` for [`MemoryClass::Query`]
    /// and guaranteeing `total() <= total_budget` (`ADR-0113`).
    ///
    /// When `query_limit` exceeds the default `2/16` query slice, `query` is capped at `3/4` of
    /// `total_budget` (preserving at least `25%` for caches, write buffers, metadata, and
    /// maintenance so overriding `query_memory_limit` can never starve the engine to `0 B`), and
    /// the remaining six shares scale proportionally into `total_budget - query`.
    #[must_use]
    pub const fn from_budget_with_query(total_budget: u64, query_limit: u64) -> Self {
        if total_budget == u64::MAX {
            return Self::unlimited().with_query(query_limit);
        }
        let mut base = Self::from_budget(total_budget);
        let max_query = (total_budget as u128 * 3 / 4) as u64;
        let query = if query_limit > max_query {
            max_query
        } else {
            query_limit
        };
        if query <= base.query {
            base.query = query;
            return base;
        }
        let remaining = total_budget - query;
        let other_sum = base.cache as u128
            + base.write_buffer as u128
            + base.index_delta as u128
            + base.resident_meta as u128
            + base.txn_spill as u128
            + base.maintenance_recovery as u128;
        if other_sum == 0 || remaining == 0 {
            return Self {
                cache: 0,
                write_buffer: 0,
                index_delta: 0,
                query,
                resident_meta: 0,
                txn_spill: 0,
                maintenance_recovery: 0,
            };
        }
        let rem = remaining as u128;
        Self {
            cache: (base.cache as u128 * rem / other_sum) as u64,
            write_buffer: (base.write_buffer as u128 * rem / other_sum) as u64,
            index_delta: (base.index_delta as u128 * rem / other_sum) as u64,
            query,
            resident_meta: (base.resident_meta as u128 * rem / other_sum) as u64,
            txn_spill: (base.txn_spill as u128 * rem / other_sum) as u64,
            maintenance_recovery: (base.maintenance_recovery as u128 * rem / other_sum) as u64,
        }
    }

    /// Fixed byte cap for `class`.
    #[inline]
    #[must_use]
    pub const fn for_class(&self, class: MemoryClass) -> u64 {
        match class {
            MemoryClass::Cache => self.cache,
            MemoryClass::WriteBuffer => self.write_buffer,
            MemoryClass::IndexDelta => self.index_delta,
            MemoryClass::Query => self.query,
            MemoryClass::ResidentMeta => self.resident_meta,
            MemoryClass::TxnSpill => self.txn_spill,
            MemoryClass::MaintenanceRecovery => self.maintenance_recovery,
        }
    }

    /// Fixed byte caps indexed by [`MemoryClass`] discriminant.
    #[inline]
    #[must_use]
    pub const fn as_array(&self) -> [u64; MemoryClass::COUNT] {
        [
            self.cache,
            self.write_buffer,
            self.index_delta,
            self.query,
            self.resident_meta,
            self.txn_spill,
            self.maintenance_recovery,
        ]
    }
}

/// Point-in-time snapshot of [`MemoryManager`] shares, usage, peaks, and optional allocator drift
/// across all classes and physical slabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// Configured total memory budget in bytes (`u64::MAX` when unlimited).
    pub total_budget: u64,
    /// Fixed byte share cap per [`MemoryClass`].
    pub shares: [u64; MemoryClass::COUNT],
    /// Live accounted bytes per [`MemoryClass`] (`MemoryClass::Cache` includes both non-arbitrator
    /// caches and arbitrator slab-cache buckets).
    pub used: [u64; MemoryClass::COUNT],
    /// Live accounted non-cache physical slab bytes (`WorkSlab` + `WriteBuffer` slabs).
    pub slab_non_cache_used: u64,
    /// Peak accounted bytes observed per [`MemoryClass`].
    pub peak: [u64; MemoryClass::COUNT],
    /// Peak accounted non-cache physical slab bytes observed.
    pub peak_slab_non_cache: u64,
    /// Peak total accounted bytes across all classes and physical slabs observed simultaneously.
    pub peak_total: u64,
    /// Number of cache-reclaim passes triggered.
    pub reclaims: u64,
    /// Live process-wide allocated bytes reported by the installed [`ProcessAllocatedHook`]
    /// (e.g., `rizzdb-server`'s `CountingAlloc<System>`), or `None` when no hook is installed.
    pub process_allocated_bytes: Option<u64>,
    /// Live untracked bytes (`process_allocated_bytes.saturating_sub(total_used)`), or `0` when
    /// no [`ProcessAllocatedHook`] is installed.
    pub untracked_bytes: u64,
    /// Configured soft admission-control ceiling on live process-wide allocated bytes (`0` when
    /// disabled).
    pub soft_process_limit_bytes: u64,
}

impl MemorySnapshot {
    /// Fixed byte share cap for `class`.
    #[must_use]
    pub const fn share(&self, class: MemoryClass) -> u64 {
        self.shares[class.index()]
    }

    /// Live accounted bytes for `class`.
    #[must_use]
    pub const fn used(&self, class: MemoryClass) -> u64 {
        self.used[class.index()]
    }

    /// Peak accounted bytes for `class`.
    #[must_use]
    pub const fn peak(&self, class: MemoryClass) -> u64 {
        self.peak[class.index()]
    }

    /// Sum of live accounted bytes across all classes and non-cache physical slabs.
    #[must_use]
    pub fn total_used(&self) -> u64 {
        self.used
            .iter()
            .copied()
            .fold(self.slab_non_cache_used, u64::saturating_add)
    }

    /// Sum of live accounted bytes across all non-cache classes and non-cache physical slabs.
    #[must_use]
    pub fn non_cache_used(&self) -> u64 {
        self.total_used()
            .saturating_sub(self.used(MemoryClass::Cache))
    }

    /// Sum of non-cache, non-write-buffer, non-index-delta classes (`ResidentMeta + TxnSpill +
    /// Query + MaintenanceRecovery`).
    #[must_use]
    pub fn pressure_used(&self) -> u64 {
        self.used(MemoryClass::ResidentMeta)
            .saturating_add(self.used(MemoryClass::TxnSpill))
            .saturating_add(self.used(MemoryClass::Query))
            .saturating_add(self.used(MemoryClass::MaintenanceRecovery))
    }
}

/// Callback invoked outside `CommitSection` to reconcile evictable caches against their share.
#[cfg(feature = "std")]
pub type ReclaimHook = Arc<dyn Fn() + Send + Sync>;

/// Callback returning live process-wide allocated bytes (for example `CountingAlloc::live()` in
/// `rizzdb-server`), used for drift telemetry (`rizzdb_memory_untracked_bytes`) and optional soft
/// admission control (`ADR-0113`).
#[cfg(feature = "std")]
pub type ProcessAllocatedHook = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Engine-wide lock-free memory manager enforcing fixed shares across caches, write buffers,
/// index deltas, query pools, resident metadata, transaction spill buffers, and
/// maintenance/recovery buffers over one shared `SharedMemoryLedger` (`ADR-0088`, `ADR-0121`).
pub struct MemoryManager {
    total_budget: u64,
    shares: MemoryShares,
    ledger: Arc<SharedMemoryLedger>,
    #[cfg(feature = "std")]
    arbitrator: Arc<MemoryArbitrator>,
    active_consumers: [AtomicUsize; MemoryClass::COUNT],
}

impl core::fmt::Debug for MemoryManager {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MemoryManager")
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}

impl MemoryManager {
    /// Creates a new manager deriving default [`MemoryShares`] and a dynamic physical slab
    /// [`MemoryArbitrator`] from `total_budget` (`ADR-0088`, `ADR-0121`).
    #[must_use]
    pub fn new(total_budget: u64) -> Arc<Self> {
        Self::with_shares(total_budget, MemoryShares::from_budget(total_budget))
    }

    /// Creates a new manager with explicit per-class [`MemoryShares`] and an embedded physical
    /// slab [`MemoryArbitrator`] backed by the same `SharedMemoryLedger` (`ADR-0088`,
    /// `ADR-0121`).
    #[must_use]
    pub fn with_shares(total_budget: u64, shares: MemoryShares) -> Arc<Self> {
        let dynamic_cache_ceiling = if shares.cache == 0 {
            0
        } else if total_budget == u64::MAX {
            shares.cache
        } else {
            default_cache_ceiling(total_budget)
                .max(shares.cache)
                .min(total_budget)
        };
        let ledger = Arc::new(SharedMemoryLedger::new(total_budget, dynamic_cache_ceiling));
        #[cfg(feature = "std")]
        let arbitrator = {
            let work_reserve = if total_budget == u64::MAX {
                0
            } else {
                total_budget.saturating_sub(dynamic_cache_ceiling)
            };
            MemoryArbitrator::with_ledger(
                Arc::clone(&ledger),
                total_budget,
                DEFAULT_SLAB_BYTES,
                work_reserve,
                DEFAULT_RELEASE_DELAY_NANOS,
            )
        };
        Arc::new(Self {
            total_budget,
            shares,
            ledger,
            #[cfg(feature = "std")]
            arbitrator,
            active_consumers: core::array::from_fn(|_| AtomicUsize::new(0)),
        })
    }

    /// Creates an unbounded manager (`total_budget = u64::MAX`), useful for standalone pools or
    /// tests without an engine budget.
    #[must_use]
    pub fn unlimited() -> Arc<Self> {
        Self::with_shares(u64::MAX, MemoryShares::unlimited())
    }

    /// Embedded physical slab [`MemoryArbitrator`] (`ADR-0121`).
    #[cfg(feature = "std")]
    #[inline]
    #[must_use]
    pub fn arbitrator(&self) -> &Arc<MemoryArbitrator> {
        &self.arbitrator
    }

    /// Registers an optional monotonic clock hook (wired to `Clock` / `SimClock` by the engine)
    /// driving hysteresis release delay on [`Self::arbitrator`] and [`Self::cache_target`]
    /// (`ADR-0121`).
    #[cfg(feature = "std")]
    pub fn set_clock_nanos_hook(&self, hook: MonotonicNanosHook) {
        self.arbitrator.set_clock_hook(hook);
    }

    /// Configured total memory budget in bytes.
    #[inline]
    #[must_use]
    pub fn total_budget(&self) -> u64 {
        self.total_budget
    }

    /// Per-class baseline byte shares configured on this manager.
    #[inline]
    #[must_use]
    pub fn shares(&self) -> MemoryShares {
        self.shares
    }

    /// Baseline byte share cap for `class`.
    #[inline]
    #[must_use]
    pub fn share(&self, class: MemoryClass) -> u64 {
        self.shares.for_class(class)
    }

    /// Maximum dynamic idle capacity allowed for [`MemoryClass::Cache`] (`ADR-0121`): `0` if
    /// `shares.cache == 0`, `shares.cache` when unlimited, or `90%` (`total_budget - work_reserve`,
    /// at least `shares.cache` clamped to `total_budget`) for bounded budgets.
    #[inline]
    #[must_use]
    pub fn dynamic_cache_ceiling(&self) -> u64 {
        self.ledger.cache_ceiling
    }

    #[inline]
    fn has_reclaim_hook(&self) -> bool {
        self.ledger.has_reclaim_hook()
    }

    /// Remaining headroom in `class` (`0` if at or above cap, or capped by global `total_budget`
    /// and optional [`Self::soft_process_limit`]). When a cache reclaim hook is attached,
    /// non-cache classes treat evictable cache bytes above non-cache usage as reclaimable headroom
    /// (`ADR-0121`).
    #[inline]
    #[must_use]
    pub fn remaining(&self, class: MemoryClass) -> u64 {
        let class_cap = if class == MemoryClass::Cache {
            self.dynamic_cache_ceiling()
        } else {
            self.share(class)
        };
        let mut rem = class_cap.saturating_sub(self.used(class));
        if self.total_budget != u64::MAX {
            let global_rem = if class != MemoryClass::Cache && self.has_reclaim_hook() {
                self.total_budget.saturating_sub(self.non_cache_used())
            } else {
                self.total_budget.saturating_sub(self.total_used())
            };
            rem = rem.min(global_rem);
        }
        let soft_limit = self.ledger.soft_process_limit.load(Ordering::Acquire);
        if soft_limit > 0
            && let Some(actual) = self.process_allocated_bytes()
        {
            rem = rem.min(soft_limit.saturating_sub(actual));
        }
        rem
    }

    /// Whether `class` currently exceeds its baseline share cap (or dynamic ceiling for `Cache`).
    #[inline]
    #[must_use]
    pub fn is_over_share(&self, class: MemoryClass) -> bool {
        let cap = if class == MemoryClass::Cache {
            self.dynamic_cache_ceiling()
        } else {
            self.share(class)
        };
        self.used(class) > cap
    }

    /// Registers the cache-reclamation hook invoked when evictable caches must yield to dynamic
    /// non-cache pressure or the optional soft process limit. Subsequent calls are ignored.
    #[cfg(feature = "std")]
    pub fn set_reclaim_hook(&self, hook: ReclaimHook) {
        let _ = self.ledger.reclaim_hook.set(hook);
    }

    /// Registers an optional callback reporting live process-wide allocated bytes (for example
    /// `CountingAlloc::live()` in `rizzdb-server`, `ADR-0113`). Subsequent calls are ignored.
    #[cfg(feature = "std")]
    pub fn set_process_allocated_hook(&self, hook: ProcessAllocatedHook) {
        let _ = self.ledger.process_allocated_hook.set(hook);
    }

    /// Sets the optional soft admission-control ceiling on live process-wide allocated bytes
    /// (`0` disables the ceiling). When enabled alongside a `ProcessAllocatedHook`, bounded
    /// reservations trigger cache reclaim and then reject cleanly with
    /// [`Error::MemoryBudgetExceeded`] before live allocated memory crosses `limit_bytes`
    /// (`ADR-0113`).
    pub fn set_soft_process_limit(&self, limit_bytes: u64) {
        self.ledger
            .soft_process_limit
            .store(limit_bytes, Ordering::Release);
    }

    /// Configured soft admission-control ceiling in bytes (`0` when disabled).
    #[inline]
    #[must_use]
    pub fn soft_process_limit(&self) -> u64 {
        self.ledger.soft_process_limit.load(Ordering::Acquire)
    }

    /// Current live process-wide allocated bytes from the installed `ProcessAllocatedHook`,
    /// or `None` when no hook is installed.
    #[inline]
    #[must_use]
    pub fn process_allocated_bytes(&self) -> Option<u64> {
        self.ledger.process_allocated_bytes()
    }

    /// Live untracked bytes (`process_allocated_bytes - total_used`, saturating at `0`), or `0`
    /// when no [`ProcessAllocatedHook`] is installed.
    #[inline]
    #[must_use]
    pub fn untracked_bytes(&self) -> u64 {
        self.process_allocated_bytes()
            .map_or(0, |actual| actual.saturating_sub(self.total_used()))
    }

    /// Attaches a lock-free [`MemoryDriftTracker`] observed on every reservation delta
    /// (`add_bytes` / `sub_bytes`; `ADR-0113`). First registration wins.
    #[cfg(feature = "std")]
    pub fn attach_drift_tracker(&self, tracker: Arc<MemoryDriftTracker>) {
        let _ = self.ledger.drift_tracker.set(tracker);
    }

    /// Returns the attached [`MemoryDriftTracker`], if any.
    #[cfg(feature = "std")]
    #[inline]
    #[must_use]
    pub fn drift_tracker(&self) -> Option<&Arc<MemoryDriftTracker>> {
        self.ledger.drift_tracker.get()
    }

    /// Returns `true` if adding `delta` bytes would exceed the configured soft process limit.
    #[inline]
    #[must_use]
    pub fn soft_limit_exceeded(&self, delta: u64) -> bool {
        self.ledger.soft_limit_exceeded(delta)
    }

    /// Live accounted bytes in `class` (clamped to `>= 0` on read). For [`MemoryClass::Cache`],
    /// includes both non-arbitrator caches (`BlockCache` `LruIndex`, `RowCache`) and arbitrator
    /// slab-cache buckets (`CacheSlab`, `CacheMeta`, `CacheLarge`).
    #[inline]
    #[must_use]
    pub fn used(&self, class: MemoryClass) -> u64 {
        self.ledger.used(class)
    }

    /// Live accounted non-cache physical slab bytes (`WorkSlab` + `WriteBuffer` slabs).
    #[inline]
    #[must_use]
    pub fn slab_non_cache_used(&self) -> u64 {
        self.ledger.slab_non_cache_used()
    }

    /// Live accounted bytes across all classes and physical slabs (clamped to `>= 0` on read).
    #[inline]
    #[must_use]
    pub fn total_used(&self) -> u64 {
        self.ledger.total_used()
    }

    /// Live accounted bytes across all non-cache classes and non-cache physical slabs.
    #[inline]
    #[must_use]
    pub fn non_cache_used(&self) -> u64 {
        self.ledger.non_cache_used()
    }

    /// Live accounted bytes of non-cache, non-write-buffer, non-index-delta classes
    /// (`ResidentMeta + TxnSpill + Query + MaintenanceRecovery`).
    #[inline]
    #[must_use]
    pub fn pressure_used(&self) -> u64 {
        self.used(MemoryClass::ResidentMeta)
            .saturating_add(self.used(MemoryClass::TxnSpill))
            .saturating_add(self.used(MemoryClass::Query))
            .saturating_add(self.used(MemoryClass::MaintenanceRecovery))
    }

    /// Point-in-time snapshot of all class shares, live usage, peaks, and optional allocator drift.
    #[must_use]
    pub fn snapshot(&self) -> MemorySnapshot {
        let used =
            core::array::from_fn(|i| clamp_non_neg(self.ledger.used[i].load(Ordering::Relaxed)));
        let slab_non_cache_used = self.ledger.slab_non_cache_used();
        let total_used = used
            .iter()
            .copied()
            .fold(slab_non_cache_used, u64::saturating_add);
        let process_allocated_bytes = self.process_allocated_bytes();
        let untracked_bytes =
            process_allocated_bytes.map_or(0, |actual| actual.saturating_sub(total_used));
        MemorySnapshot {
            total_budget: self.total_budget,
            shares: self.shares.as_array(),
            used,
            slab_non_cache_used,
            peak: core::array::from_fn(|i| self.ledger.peak[i].load(Ordering::Relaxed)),
            peak_slab_non_cache: self.ledger.peak_arb_non_cache.load(Ordering::Relaxed),
            peak_total: self.ledger.peak_total.load(Ordering::Relaxed),
            reclaims: self.ledger.reclaims.load(Ordering::Relaxed),
            process_allocated_bytes,
            untracked_bytes,
            soft_process_limit_bytes: self.soft_process_limit(),
        }
    }

    #[inline]
    pub(crate) fn pending_pressure_bytes(&self) -> u64 {
        self.ledger.pending_pressure_bytes.load(Ordering::Acquire)
    }

    /// Target combined capacity for evictable caches (`BlockCache + SizeClassSlabCache + RowCache`).
    ///
    /// Under dynamic physical slab arbitration (`ADR-0121`), idle caches expand up to
    /// `max_cache_cap.min(dynamic_cache_ceiling)` (default `90%` of `total_budget`) and shrink
    /// immediately as non-cache usage or transient reclaim pressure rises, relaxing back upward
    /// only after `3/4` hysteresis and the monotonic release delay. When an optional
    /// [`Self::soft_process_limit`] is active and live process-wide allocated bytes (plus any
    /// pending reclaim pressure) exceed it, the cache target also shrinks by the excess
    /// (`ADR-0113`).
    #[must_use]
    pub fn cache_target(&self, max_cache_cap: u64, _write_buffer_share: u64) -> u64 {
        if max_cache_cap == 0 || self.shares.cache == 0 {
            return 0;
        }
        let pressure = self.pending_pressure_bytes();
        let dynamic = if self.total_budget == u64::MAX {
            if self.shares.cache == u64::MAX {
                max_cache_cap
            } else {
                max_cache_cap
                    .min(self.shares.cache)
                    .saturating_sub(pressure)
            }
        } else {
            let actual_non_cache = self.non_cache_used();
            let high_water = {
                #[cfg(feature = "std")]
                {
                    self.arbitrator.observe_combined_non_cache_high_water()
                }
                #[cfg(not(feature = "std"))]
                {
                    actual_non_cache.min(self.total_budget)
                }
            };
            let work_reserve = self
                .total_budget
                .saturating_sub(self.dynamic_cache_ceiling());
            let projected_non_cache = actual_non_cache.saturating_add(pressure);
            let reserved = high_water.max(projected_non_cache).max(work_reserve);
            self.total_budget.saturating_sub(reserved)
        };
        let mut target = max_cache_cap.min(dynamic);
        let soft_limit = self.ledger.soft_process_limit.load(Ordering::Acquire);
        if soft_limit > 0
            && let Some(actual) = self.process_allocated_bytes()
        {
            let projected = actual.saturating_add(pressure);
            if projected > soft_limit {
                let excess = projected - soft_limit;
                let cur_cache = self.used(MemoryClass::Cache);
                target = target.min(cur_cache.saturating_sub(excess));
            }
        }
        let shed = self.ledger.pending_cache_shed.load(Ordering::Acquire);
        if shed > 0 {
            let cur_cache = self.used(MemoryClass::Cache);
            target = target.min(cur_cache.saturating_sub(shed));
        }
        target
    }

    /// Effective LSM write-buffer threshold.
    ///
    /// Write buffers retain their baseline share (`write_buffer_share.min(self.shares.write_buffer)`,
    /// floored at `floor.min(write_buffer_share)` so stalls stay clearable) while dynamic cache
    /// arbitration yields evictable cache capacity on demand (`ADR-0088`, `ADR-0121`).
    #[must_use]
    pub fn effective_write_buffer(
        &self,
        _max_cache_cap: u64,
        write_buffer_share: u64,
        floor: u64,
    ) -> u64 {
        write_buffer_share
            .min(self.shares.write_buffer)
            .max(floor.min(write_buffer_share))
    }

    /// Returns a bounded per-operation working-buffer cap scaled to `total_budget`, clamped to
    /// `[min_bytes, configured_cap]` (and never exceeding `configured_cap`).
    #[must_use]
    pub fn scaled_buffer_cap(
        &self,
        configured_cap: usize,
        divisor: u64,
        min_bytes: usize,
    ) -> usize {
        if self.total_budget == u64::MAX || divisor == 0 {
            return configured_cap;
        }
        let share = usize::try_from(self.total_budget / divisor).unwrap_or(usize::MAX);
        let floor = min_bytes.min(configured_cap);
        configured_cap.min(share.max(floor))
    }

    /// Invokes the registered cache-reclaim hook if present. Concurrent callers from different
    /// threads serialize behind the active reclaim pass; re-entrant calls on the same thread are
    /// no-ops.
    pub fn reclaim(&self) {
        self.reclaim_with_pressure(0);
    }

    /// Invokes the registered cache-reclaim hook while advertising `needed_bytes` of additive
    /// headroom pressure so [`Self::cache_target`] shrinks evictable caches enough to admit
    /// concurrent pending allocations without latching `hysteresis.high_water` (`ADR-0113`,
    /// `ADR-0121`).
    pub fn reclaim_for_soft_limit(&self, needed_bytes: u64) {
        self.reclaim_with_pressure(needed_bytes);
        #[cfg(feature = "std")]
        {
            let _ = self.arbitrator.trim_free_list();
        }
    }

    /// Directly sheds up to `shed_bytes` from evictable caches via the registered reclaim hook,
    /// regardless of whether pressure originated from `CountingAlloc` or OS working-set RSS/cgroup
    /// probes (`docs/internals/memory-and-io.md`).
    pub fn reclaim_cache_bytes(&self, shed_bytes: u64) {
        #[cfg(not(feature = "std"))]
        let _ = shed_bytes;
        #[cfg(feature = "std")]
        {
            if shed_bytes == 0 {
                return;
            }
            let Some(hook) = self.ledger.reclaim_hook.get() else {
                return;
            };
            let me = current_reclaim_thread_id();
            {
                let mut owner = self
                    .ledger
                    .reclaim_owner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if *owner == Some(me) {
                    return;
                }
                while owner.is_some() {
                    owner = self
                        .ledger
                        .reclaim_cv
                        .wait(owner)
                        .unwrap_or_else(|e| e.into_inner());
                }
                *owner = Some(me);
            }
            let _owner_guard = ReclaimOwnerGuard {
                owner: &self.ledger.reclaim_owner,
                cv: &self.ledger.reclaim_cv,
            };
            self.ledger
                .pending_cache_shed
                .store(shed_bytes, Ordering::Release);
            let _shed_guard = CacheShedGuard {
                pending: &self.ledger.pending_cache_shed,
            };
            self.ledger.reclaims.fetch_add(1, Ordering::Relaxed);
            hook();
            let _ = self.arbitrator.trim_free_list();
        }
    }

    #[cfg(feature = "std")]
    #[inline]
    fn trim_free_list_if_pressured(&self, bytes: u64, already_soft: bool) -> usize {
        if already_soft || self.soft_limit_exceeded(bytes) {
            self.arbitrator.trim_free_list()
        } else {
            self.arbitrator.trim_free_list_to_budget(bytes)
        }
    }

    #[inline]
    fn free_list_reclaimable(&self, bytes: u64) -> bool {
        let free_bytes = self.ledger.free_list_bytes();
        self.total_budget != u64::MAX
            && free_bytes > 0
            && self
                .total_used()
                .saturating_add(bytes)
                .saturating_add(free_bytes)
                > self.total_budget
    }

    /// Attempts to reclaim evictable cache memory (and free-list slabs under soft-limit or
    /// `total_budget` pressure) to satisfy a pending `bytes` reservation in `class` (`ADR-0121`,
    /// `ADR-0139`).
    ///
    /// Returns `false` without evicting caches if `bytes` cannot fit within `class`'s own share
    /// (preventing over-share rejected requests from wiping warm caches). Returns `true` if a
    /// reclamation pass or free-list trim ran (signaling the caller to retry admission once).
    pub fn try_reclaim_for_class(&self, class: MemoryClass, bytes: u64) -> bool {
        if self.ledger.fail_allocations.load(Ordering::Acquire) {
            return false;
        }
        let within_class_cap = if class == MemoryClass::Cache {
            bytes <= self.dynamic_cache_ceiling()
        } else {
            let cap = self.share(class);
            cap == u64::MAX || self.used(class).saturating_add(bytes) <= cap
        };
        if !within_class_cap {
            return false;
        }
        let soft_exceeded = self.soft_limit_exceeded(bytes);
        let cache_reclaimable = self.total_budget != u64::MAX
            && self.used(MemoryClass::Cache) > 0
            && self.total_used().saturating_add(bytes) > self.total_budget;
        let free_list_reclaimable = self.free_list_reclaimable(bytes);
        if soft_exceeded
            || class == MemoryClass::Cache
            || cache_reclaimable
            || free_list_reclaimable
        {
            #[cfg(feature = "std")]
            let mut trimmed = self.trim_free_list_if_pressured(bytes, soft_exceeded);
            #[cfg(not(feature = "std"))]
            let trimmed = 0usize;
            let had_hook = self.has_reclaim_hook();
            if had_hook && (soft_exceeded || class == MemoryClass::Cache || cache_reclaimable) {
                self.reclaim_with_pressure(if soft_exceeded || cache_reclaimable {
                    bytes
                } else {
                    0
                });
                #[cfg(feature = "std")]
                {
                    trimmed = trimmed
                        .saturating_add(self.trim_free_list_if_pressured(bytes, soft_exceeded));
                }
            }
            return (had_hook
                && (soft_exceeded || class == MemoryClass::Cache || cache_reclaimable))
                || trimmed > 0;
        }
        false
    }

    /// Serializes cache reclamation and invokes `retry` while still holding `reclaim_owner` and
    /// transient pressure on [`Self::arbitrator`], preventing concurrent cache inserts from
    /// stealing reclaimed headroom between cache eviction and the caller's retry (`ADR-0113`,
    /// `ADR-0121`, `ADR-0139`).
    pub fn with_reclaim_retry<F>(&self, class: MemoryClass, bytes: u64, mut retry: F) -> bool
    where
        F: FnMut() -> bool,
    {
        if self.ledger.fail_allocations.load(Ordering::Acquire) {
            return false;
        }
        let within_class_cap = if class == MemoryClass::Cache {
            bytes <= self.dynamic_cache_ceiling()
        } else {
            let cap = self.share(class);
            cap == u64::MAX || self.used(class).saturating_add(bytes) <= cap
        };
        if !within_class_cap {
            return false;
        }
        let soft_exceeded = self.soft_limit_exceeded(bytes);
        let cache_reclaimable = self.total_budget != u64::MAX
            && self.used(MemoryClass::Cache) > 0
            && self.total_used().saturating_add(bytes) > self.total_budget;
        let free_list_reclaimable = self.free_list_reclaimable(bytes);
        if !(soft_exceeded
            || class == MemoryClass::Cache
            || cache_reclaimable
            || free_list_reclaimable)
        {
            return false;
        }
        #[cfg(not(feature = "std"))]
        {
            let _ = (
                &mut retry,
                soft_exceeded,
                cache_reclaimable,
                free_list_reclaimable,
            );
            false
        }
        #[cfg(feature = "std")]
        {
            let trimmed = self.trim_free_list_if_pressured(bytes, soft_exceeded);
            if (trimmed > 0 || free_list_reclaimable) && retry() {
                return true;
            }
            let Some(hook) = self.ledger.reclaim_hook.get() else {
                return false;
            };
            let needed = if class == MemoryClass::Cache {
                let work_reserve = if self.total_budget == u64::MAX {
                    0
                } else {
                    self.total_budget
                        .saturating_sub(self.dynamic_cache_ceiling())
                };
                bytes.saturating_add(work_reserve)
            } else if soft_exceeded || cache_reclaimable {
                bytes
            } else {
                0
            };
            let me = current_reclaim_thread_id();
            {
                let mut owner = self
                    .ledger
                    .reclaim_owner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if *owner == Some(me) {
                    return false;
                }
                while owner.is_some() {
                    owner = self
                        .ledger
                        .reclaim_cv
                        .wait(owner)
                        .unwrap_or_else(|e| e.into_inner());
                }
                *owner = Some(me);
            }
            let _owner_guard = ReclaimOwnerGuard {
                owner: &self.ledger.reclaim_owner,
                cv: &self.ledger.reclaim_cv,
            };
            // For non-cache classes, declare pressure AFTER owner and hold it across `retry()` so
            // concurrent `MemoryClass::Cache` inserts cannot steal reclaimed headroom before the
            // retry lands. For `MemoryClass::Cache` itself, holding pressure across `retry()` would
            // subtract our own request from `dynamic_cache_ceiling()`, self-blocking any claim
            // `> ceiling / 2`; instead scope pressure strictly around `hook()` while keeping
            // `_owner_guard` held across `retry()`.
            let _non_cache_pressure = if class != MemoryClass::Cache {
                Some(self.arbitrator.reserve_pressure(needed))
            } else {
                None
            };
            #[cfg(feature = "testing")]
            let trips_before = self.ledger.oom_failpoint.trips();
            if retry() {
                return true;
            }
            #[cfg(feature = "testing")]
            if self.ledger.oom_failpoint.trips() > trips_before {
                return false;
            }
            // Bounded retry handles concurrent fast-path callers consuming reclaimed cache
            // headroom between `hook()` and `retry()` while evictable cache remains.
            const MAX_RECLAIM_ATTEMPTS: usize = 4;
            for _ in 0..MAX_RECLAIM_ATTEMPTS {
                let cache_before = self.used(MemoryClass::Cache);
                self.ledger.reclaims.fetch_add(1, Ordering::Relaxed);
                {
                    let _cache_hook_pressure = if class == MemoryClass::Cache {
                        Some(self.arbitrator.reserve_pressure(needed))
                    } else {
                        None
                    };
                    hook();
                }
                // Slabs evicted by `hook()` return to `arbitrator.free_pool` (still heap-allocated);
                // trim them back to the OS allocator so `total_used + free_list_bytes <= total_budget`
                // and `soft_process_limit` hold before retrying.
                let _ = self.trim_free_list_if_pressured(bytes, soft_exceeded);
                #[cfg(feature = "testing")]
                let trips_before_attempt = self.ledger.oom_failpoint.trips();
                if retry() {
                    return true;
                }
                #[cfg(feature = "testing")]
                if self.ledger.oom_failpoint.trips() > trips_before_attempt {
                    return false;
                }
                let cache_after = self.used(MemoryClass::Cache);
                if cache_after == 0 || cache_after >= cache_before {
                    break;
                }
            }
            false
        }
    }

    fn reclaim_and_try_claim(&self, class: MemoryClass, bytes: u64) -> bool {
        self.with_reclaim_retry(class, bytes, || {
            matches!(
                self.try_claim_bounded_outcome(class, bytes),
                ClaimOutcome::Claimed
            )
        })
    }

    fn reclaim_with_pressure(&self, needed_bytes: u64) {
        #[cfg(not(feature = "std"))]
        let _ = needed_bytes;
        #[cfg(feature = "std")]
        {
            let Some(hook) = self.ledger.reclaim_hook.get() else {
                return;
            };
            let me = current_reclaim_thread_id();
            {
                let mut owner = self
                    .ledger
                    .reclaim_owner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if *owner == Some(me) {
                    return;
                }
                while owner.is_some() {
                    owner = self
                        .ledger
                        .reclaim_cv
                        .wait(owner)
                        .unwrap_or_else(|e| e.into_inner());
                }
                *owner = Some(me);
            }
            let _owner_guard = ReclaimOwnerGuard {
                owner: &self.ledger.reclaim_owner,
                cv: &self.ledger.reclaim_cv,
            };
            let _pressure_guard = self.arbitrator.reserve_pressure(needed_bytes);
            self.ledger.reclaims.fetch_add(1, Ordering::Relaxed);
            hook();
        }
    }

    /// Triggers [`Self::reclaim`] when evictable caches exceed their current dynamic target
    /// (`ADR-0121`).
    #[inline]
    pub fn reclaim_if_pressured(&self) {
        let ceiling = self.dynamic_cache_ceiling();
        if ceiling == u64::MAX {
            return;
        }
        if self.used(MemoryClass::Cache) > self.cache_target(ceiling, 0) {
            self.reclaim();
        }
    }

    /// Atomically adds `bytes` to `class` and `total_used`, updating peak watermarks.
    #[inline]
    pub fn add_bytes(&self, class: MemoryClass, bytes: u64) {
        self.ledger.add_mgr_bytes(class, bytes);
    }

    /// Atomically subtracts `bytes` from `class` and `total_used` using signed arithmetic
    /// (clamped to `>= 0` only on read) so concurrent add/sub reorderings never drift.
    #[inline]
    pub fn sub_bytes(&self, class: MemoryClass, bytes: u64) {
        self.ledger.sub_mgr_bytes(class, bytes);
    }

    /// Atomically applies a signed byte `delta` to `class` and `total_used`.
    #[inline]
    pub fn adjust_bytes(&self, class: MemoryClass, delta: i64) {
        if delta > 0 {
            self.add_bytes(class, delta as u64);
        } else if delta < 0 {
            self.sub_bytes(class, delta.unsigned_abs());
        }
    }

    /// Registers an active consumer in `class` and returns an RAII [`ConsumerGuard`] that
    /// unregisters it on drop (`ADR-0113`).
    pub fn register_consumer(self: &Arc<Self>, class: MemoryClass) -> ConsumerGuard {
        self.active_consumers[class.index()].fetch_add(1, Ordering::AcqRel);
        ConsumerGuard {
            manager: Arc::clone(self),
            class,
        }
    }

    /// Number of currently registered active consumers in `class`.
    #[inline]
    #[must_use]
    pub fn active_consumers(&self, class: MemoryClass) -> usize {
        self.active_consumers[class.index()].load(Ordering::Acquire)
    }

    /// Fair byte budget for one active consumer in `class`: `share(class) / active.max(1)`,
    /// floored at `min_bytes.min(share(class))` so work remains clearable (`ADR-0113`).
    #[inline]
    #[must_use]
    pub fn fair_budget(&self, class: MemoryClass, min_bytes: u64) -> u64 {
        let share = self.share(class);
        if share == u64::MAX {
            return u64::MAX;
        }
        let active = self.active_consumers(class).max(1) as u64;
        let slice = share / active;
        let floor = min_bytes.min(share);
        slice.max(floor)
    }

    /// Builds a [`Error::MemoryBudgetExceeded`] diagnostic for a rejected `requested` byte
    /// reservation in `class`, reporting whichever cap (soft process ceiling, class share or
    /// dynamic cache ceiling, or global `total_budget`) was hit.
    #[must_use]
    pub fn budget_exceeded_error(&self, class: MemoryClass, requested: u64) -> Error {
        let soft_limit = self.ledger.soft_process_limit.load(Ordering::Acquire);
        if soft_limit > 0
            && let Some(actual) = self.process_allocated_bytes()
        {
            let projected = actual.saturating_add(requested);
            if projected > soft_limit {
                return Error::MemoryBudgetExceeded {
                    used: usize::try_from(projected).unwrap_or(usize::MAX),
                    budget: usize::try_from(soft_limit).unwrap_or(usize::MAX),
                };
            }
        }
        let class_used = self.used(class).saturating_add(requested);
        let class_cap = if class == MemoryClass::Cache {
            #[cfg(feature = "std")]
            {
                self.arbitrator.lock_free_cache_target_bytes()
            }
            #[cfg(not(feature = "std"))]
            {
                let ceiling = self.dynamic_cache_ceiling();
                if ceiling == u64::MAX {
                    u64::MAX
                } else {
                    ceiling.saturating_sub(self.pending_pressure_bytes())
                }
            }
        } else {
            self.share(class)
        };
        if class_cap != u64::MAX && class_used > class_cap {
            return Error::MemoryBudgetExceeded {
                used: usize::try_from(class_used).unwrap_or(usize::MAX),
                budget: usize::try_from(class_cap).unwrap_or(usize::MAX),
            };
        }
        let total_used = self.total_used().saturating_add(requested);
        let total_cap = if self.total_budget == u64::MAX {
            class_cap
        } else {
            self.total_budget
        };
        Error::MemoryBudgetExceeded {
            used: usize::try_from(total_used).unwrap_or(usize::MAX),
            budget: usize::try_from(total_cap).unwrap_or(usize::MAX),
        }
    }

    /// Reserves `bytes` in `class` unconditionally.
    ///
    /// Reserved strictly for audited startup/recovery and deadlock-avoidance paths that cannot
    /// fail; steady-state code must use [`Self::try_reserve`], [`Self::reserve_hard`], or
    /// [`MemoryGuard::try_grow`] (`ADR-0113`).
    pub fn reserve_mandatory(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> MemoryGuard {
        self.add_bytes(class, bytes);
        #[cfg(feature = "std")]
        if bytes > 0 {
            let _ = self.arbitrator.trim_free_list_to_budget(0);
        }
        if class == MemoryClass::Cache {
            self.reclaim_if_pressured();
        }
        MemoryGuard {
            manager: Arc::clone(self),
            class,
            bytes,
        }
    }

    /// Forces subsequent non-zero bounded reservations (`try_reserve`, `reserve_hard`,
    /// `try_claim_bounded`, `MemoryGuard::try_grow`, and `MemoryArbitrator` physical slab claims)
    /// to fail as simulated OOM / allocation failure (`ADR-0011`).
    pub fn set_fail_allocations(&self, fail: bool) {
        self.ledger.fail_allocations.store(fail, Ordering::Release);
    }

    /// Whether simulated bounded-path allocation failure is currently active.
    #[inline]
    #[must_use]
    pub fn fail_allocations(&self) -> bool {
        self.ledger.fail_allocations.load(Ordering::Acquire)
    }

    /// Arms a deterministic 1-indexed `OnIndex(k)` OOM countdown failpoint across all non-zero
    /// bounded reservations (`try_reserve`, `reserve_hard`, `try_claim_bounded`,
    /// `MemoryGuard::try_grow`, and `MemoryArbitrator` physical slab claims). Pass `k = u64::MAX`
    /// to count reservation attempts without tripping.
    #[cfg(feature = "testing")]
    pub fn arm_oom_on_index(&self, k: u64, sticky: bool) {
        self.ledger.oom_failpoint.arm(k, sticky);
    }

    /// Disarms the `OnIndex(k)` OOM failpoint without resetting its counters.
    #[cfg(feature = "testing")]
    pub fn disarm_oom_failpoint(&self) {
        self.ledger.oom_failpoint.disarm();
    }

    /// Number of non-zero bounded reservation attempts observed since [`Self::arm_oom_on_index`].
    #[cfg(feature = "testing")]
    #[inline]
    #[must_use]
    pub fn oom_failpoint_seen(&self) -> u64 {
        self.ledger.oom_failpoint.seen()
    }

    /// Number of times the `OnIndex(k)` OOM failpoint fired since [`Self::arm_oom_on_index`].
    #[cfg(feature = "testing")]
    #[inline]
    #[must_use]
    pub fn oom_failpoint_trips(&self) -> u64 {
        self.ledger.oom_failpoint.trips()
    }

    /// Resets per-class and total peak watermarks to current live usage so per-operation drift
    /// oracles isolate one DDL or maintenance step from prior open/recovery peaks.
    #[cfg(feature = "testing")]
    pub fn reset_peaks(&self) {
        for class in MemoryClass::ALL {
            let cur = self.used(class);
            self.ledger.peak[class.index()].store(cur, Ordering::Relaxed);
        }
        self.ledger
            .peak_arb_non_cache
            .store(self.slab_non_cache_used(), Ordering::Relaxed);
        self.ledger
            .peak_total
            .store(self.total_used(), Ordering::Relaxed);
    }

    #[inline]
    fn oom_failpoint_armed(&self) -> bool {
        #[cfg(feature = "testing")]
        {
            self.ledger.oom_failpoint.is_armed()
        }
        #[cfg(not(feature = "testing"))]
        {
            false
        }
    }

    /// Attempts to reserve `bytes` in `class` within `class`'s fixed share
    /// (`used(class) + bytes <= share(class)`), the global cap
    /// (`total_used + bytes <= total_budget`), and any configured [`Self::soft_process_limit`].
    /// Returns `None` without charging if any cap would be exceeded.
    #[must_use]
    pub fn try_reserve(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> Option<MemoryGuard> {
        if bytes > 0 && self.ledger.fail_allocations.load(Ordering::Acquire) {
            return None;
        }
        let class_cap = if class == MemoryClass::Cache {
            self.dynamic_cache_ceiling()
        } else {
            self.share(class)
        };
        if bytes == 0
            || (class_cap == u64::MAX
                && self.total_budget == u64::MAX
                && self.ledger.soft_process_limit.load(Ordering::Acquire) == 0
                && !self.oom_failpoint_armed())
        {
            return Some(self.reserve_mandatory(class, bytes));
        }
        let claimed = match self.try_claim_bounded_outcome(class, bytes) {
            ClaimOutcome::Claimed => true,
            ClaimOutcome::InjectedFailure => false,
            ClaimOutcome::BudgetExhausted => self.reclaim_and_try_claim(class, bytes),
        };
        if claimed {
            return Some(MemoryGuard {
                manager: Arc::clone(self),
                class,
                bytes,
            });
        }
        None
    }

    /// Reserves `bytes` in `class` against `class`'s cap, `total_budget`, and any
    /// configured [`Self::soft_process_limit`], failing with [`Error::MemoryBudgetExceeded`] if
    /// any cap would be exceeded.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` when `used(class) + bytes > share(class)`,
    /// `total_used + bytes > total_budget`, or `process_allocated_bytes + bytes > soft_process_limit`.
    pub fn reserve_hard(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> Result<MemoryGuard> {
        if let Some(guard) = self.try_reserve(class, bytes) {
            return Ok(guard);
        }
        Err(self.budget_exceeded_error(class, bytes))
    }

    /// Reserves `bytes` for a transient raw VFS I/O buffer (`ADR-0113`): prefers
    /// [`MemoryClass::Cache`] when caching is enabled (reclaiming cold cache blocks so 32 KiB+
    /// raw reads do not starve tight decoded `Query`/`MaintenanceRecovery` shares), and falls
    /// back to `fallback` when `share(Cache) == 0` or `Cache` is temporarily throttled by
    /// post-spike hysteresis. Never swallows injected OOM failpoints (`ADR-0011`).
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` when neither `Cache` nor `fallback` can admit `bytes`, or when
    /// simulated OOM / `OnIndex(k)` failpoints fire.
    pub fn reserve_transient_io(
        self: &Arc<Self>,
        fallback: MemoryClass,
        bytes: u64,
    ) -> Result<MemoryGuard> {
        if bytes == 0 {
            return Ok(self.reserve_mandatory(fallback, 0));
        }
        if self.ledger.fail_allocations.load(Ordering::Acquire) {
            return Err(self.budget_exceeded_error(fallback, bytes));
        }
        if fallback != MemoryClass::Cache && self.share(MemoryClass::Cache) > 0 {
            #[cfg(feature = "testing")]
            let trips_before = self.oom_failpoint_trips();
            match self.try_claim_bounded_outcome(MemoryClass::Cache, bytes) {
                ClaimOutcome::Claimed => {
                    return Ok(MemoryGuard {
                        manager: Arc::clone(self),
                        class: MemoryClass::Cache,
                        bytes,
                    });
                }
                ClaimOutcome::InjectedFailure => {
                    return Err(self.budget_exceeded_error(MemoryClass::Cache, bytes));
                }
                ClaimOutcome::BudgetExhausted => {
                    if self.reclaim_and_try_claim(MemoryClass::Cache, bytes) {
                        return Ok(MemoryGuard {
                            manager: Arc::clone(self),
                            class: MemoryClass::Cache,
                            bytes,
                        });
                    }
                    #[cfg(feature = "testing")]
                    if self.oom_failpoint_trips() > trips_before {
                        return Err(self.budget_exceeded_error(MemoryClass::Cache, bytes));
                    }
                }
            }
        }
        self.reserve_hard(fallback, bytes)
    }

    /// Atomically and lock-freely claims `bytes` in `class` iff
    /// `used(class) + bytes <= cap(class)`, `total_used + bytes <= total_budget`, and (when
    /// configured) `process_allocated_bytes + bytes <= soft_process_limit`.
    ///
    /// Never acquires locks or invokes reclaim hooks so it is safe inside `Allocator::allocate`
    /// (`ADR-0113`); higher-level fallible boundaries (`try_reserve`, `MemoryGuard::try_grow`,
    /// `QueryMemoryPool`) invoke [`Self::with_reclaim_retry`] outside allocator boundaries.
    pub fn try_claim_bounded(&self, class: MemoryClass, bytes: u64) -> bool {
        matches!(
            self.try_claim_bounded_outcome(class, bytes),
            ClaimOutcome::Claimed
        )
    }

    fn try_claim_bounded_outcome(&self, class: MemoryClass, bytes: u64) -> ClaimOutcome {
        let cap = if class == MemoryClass::Cache {
            #[cfg(feature = "std")]
            {
                self.arbitrator.lock_free_cache_target_bytes()
            }
            #[cfg(not(feature = "std"))]
            {
                let ceiling = self.dynamic_cache_ceiling();
                if ceiling == u64::MAX {
                    u64::MAX
                } else {
                    ceiling.saturating_sub(self.pending_pressure_bytes())
                }
            }
        } else {
            self.share(class)
        };
        self.ledger.try_claim_mgr_bounded(class, cap, bytes)
    }

    /// Creates a live gauge slot within `class` (initially 0 bytes) that updates the manager by
    /// atomic delta on every [`MemorySlot::set`], [`MemorySlot::add`], [`MemorySlot::sub`], or
    /// [`MemorySlot::adjust`] and subtracts its remaining balance on drop.
    #[must_use]
    pub fn slot(self: &Arc<Self>, class: MemoryClass) -> MemorySlot {
        MemorySlot {
            manager: Arc::clone(self),
            class,
            current: AtomicI64::new(0),
        }
    }
}

/// RAII registration of one active consumer within a [`MemoryClass`] (`ADR-0113`).
///
/// Increments the class's lock-free active consumer counter on creation and decrements it on drop
/// so [`MemoryManager::fair_budget`] divides the class share dynamically among active consumers
/// without idle consumers hoarding budget.
#[derive(Debug)]
#[must_use]
pub struct ConsumerGuard {
    manager: Arc<MemoryManager>,
    class: MemoryClass,
}

impl ConsumerGuard {
    /// The [`MemoryClass`] this consumer is registered under.
    #[inline]
    #[must_use]
    pub fn class(&self) -> MemoryClass {
        self.class
    }

    /// Current fair byte budget for this consumer (`share(class) / active.max(1)`), floored at
    /// `min_bytes.min(share(class))`.
    #[inline]
    #[must_use]
    pub fn fair_budget(&self, min_bytes: u64) -> u64 {
        self.manager.fair_budget(self.class, min_bytes)
    }

    /// Current number of active consumers registered in this consumer's class (at least 1 while
    /// `self` is alive).
    #[inline]
    #[must_use]
    pub fn active_consumers(&self) -> usize {
        self.manager.active_consumers(self.class)
    }
}

impl Drop for ConsumerGuard {
    fn drop(&mut self) {
        self.manager.active_consumers[self.class.index()].fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII reservation of bytes against a [`MemoryManager`] class; releases automatically on drop.
#[derive(Debug)]
#[must_use]
pub struct MemoryGuard {
    manager: Arc<MemoryManager>,
    class: MemoryClass,
    bytes: u64,
}

impl MemoryGuard {
    /// Empty (0-byte) guard in `class`.
    pub fn empty(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            manager,
            class,
            bytes: 0,
        }
    }

    /// Bytes currently held by this guard.
    #[inline]
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The class charged by this guard.
    #[inline]
    #[must_use]
    pub fn class(&self) -> MemoryClass {
        self.class
    }

    /// Builds a [`Error::MemoryBudgetExceeded`] error for a failed growth of `delta` bytes on this
    /// guard.
    #[must_use]
    pub fn budget_exceeded_error(&self, delta: u64) -> Error {
        self.manager.budget_exceeded_error(self.class, delta)
    }

    /// Attempts to grow this reservation by `delta` bytes within both the class cap and global
    /// `total_budget` (`ADR-0113`, `ADR-0121`). Returns `false` without changing `self.bytes` if
    /// either cap would be exceeded or simulated allocation failure is active.
    #[must_use]
    pub fn try_grow(&mut self, delta: u64) -> bool {
        if delta == 0 {
            return true;
        }
        if self.manager.ledger.fail_allocations.load(Ordering::Acquire) {
            return false;
        }
        let Some(next) = self.bytes.checked_add(delta) else {
            return false;
        };
        let claimed = match self.manager.try_claim_bounded_outcome(self.class, delta) {
            ClaimOutcome::Claimed => true,
            ClaimOutcome::InjectedFailure => false,
            ClaimOutcome::BudgetExhausted => self.manager.reclaim_and_try_claim(self.class, delta),
        };
        if claimed {
            self.bytes = next;
            return true;
        }
        false
    }

    /// Attempts to resize this reservation to `new_bytes`, using [`Self::try_grow`] when growing
    /// and [`Self::shrink`] when shrinking (`ADR-0113`). Returns `false` without mutating
    /// `self.bytes` if growing exceeds the class share or global `total_budget`.
    #[must_use]
    pub fn try_resize(&mut self, new_bytes: u64) -> bool {
        if new_bytes > self.bytes {
            self.try_grow(new_bytes - self.bytes)
        } else {
            self.shrink(self.bytes - new_bytes);
            true
        }
    }

    /// Transfers all reserved bytes from `other` into `self` without releasing them back to the
    /// manager in between (requires the same [`MemoryManager`] and [`MemoryClass`]).
    pub fn absorb(&mut self, mut other: Self) {
        assert!(
            Arc::ptr_eq(&self.manager, &other.manager),
            "MemoryGuard::absorb across different MemoryManagers"
        );
        assert_eq!(
            self.class, other.class,
            "MemoryGuard::absorb across different MemoryClasses"
        );
        self.bytes = self.bytes.saturating_add(other.bytes);
        other.bytes = 0;
    }

    /// Grows this reservation unconditionally by `delta` bytes.
    ///
    /// Reserved strictly for audited startup/recovery and deadlock-avoidance paths; steady-state
    /// callers must use [`Self::try_grow`] (`ADR-0113`).
    pub fn grow_mandatory(&mut self, delta: u64) {
        if delta == 0 {
            return;
        }
        self.manager.add_bytes(self.class, delta);
        #[cfg(feature = "std")]
        {
            let _ = self.manager.arbitrator.trim_free_list_to_budget(0);
        }
        self.bytes = self.bytes.saturating_add(delta);
        if self.class == MemoryClass::Cache {
            self.manager.reclaim_if_pressured();
        }
    }

    /// Shrinks this reservation by up to `delta` bytes, releasing the difference back to the
    /// manager.
    pub fn shrink(&mut self, delta: u64) {
        let release = delta.min(self.bytes);
        if release > 0 {
            self.bytes -= release;
            self.manager.sub_bytes(self.class, release);
        }
    }

    /// Resizes this reservation unconditionally to `new_bytes`.
    ///
    /// Reserved strictly for audited startup/recovery and deadlock-avoidance paths; steady-state
    /// callers must use [`Self::try_resize`] (`ADR-0113`).
    pub fn resize_mandatory(&mut self, new_bytes: u64) {
        if new_bytes > self.bytes {
            self.grow_mandatory(new_bytes - self.bytes);
        } else if new_bytes < self.bytes {
            self.shrink(self.bytes - new_bytes);
        }
    }

    /// Releases all bytes held by this guard immediately.
    pub fn clear(&mut self) {
        self.shrink(self.bytes);
    }
}

impl Drop for MemoryGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.manager.sub_bytes(self.class, self.bytes);
            self.bytes = 0;
        }
    }
}

/// Lock-free gauge slot representing one sub-consumer within a [`MemoryClass`] (for example,
/// `BlockCache`, `RowCache`, `ConflictTable`, `metadata_bytes`, `IndexDelta`, or
/// `memtable_bytes`).
#[derive(Debug)]
pub struct MemorySlot {
    manager: Arc<MemoryManager>,
    class: MemoryClass,
    current: AtomicI64,
}

impl MemorySlot {
    /// Returns the owning [`MemoryManager`].
    #[inline]
    #[must_use]
    pub fn manager(&self) -> &Arc<MemoryManager> {
        &self.manager
    }

    /// Atomically replaces the slot's recorded byte count with `new_bytes`, updating the owning
    /// [`MemoryManager`] by the exact signed delta.
    #[inline]
    pub fn set(&self, new_bytes: u64) {
        let next = i64::try_from(new_bytes).unwrap_or(i64::MAX);
        let prev = self.current.swap(next, Ordering::Relaxed);
        let delta = next.saturating_sub(prev);
        self.manager.adjust_bytes(self.class, delta);
    }

    /// Atomically adds `bytes` to this slot and the owning [`MemoryManager`].
    #[inline]
    pub fn add(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.current.fetch_add(delta, Ordering::Relaxed);
        self.manager.add_bytes(self.class, bytes);
    }

    /// Atomically subtracts `bytes` from this slot and the owning [`MemoryManager`].
    #[inline]
    pub fn sub(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.current.fetch_sub(delta, Ordering::Relaxed);
        self.manager.sub_bytes(self.class, bytes);
    }

    /// Atomically adjusts this slot and the owning [`MemoryManager`] by a signed `delta`.
    #[inline]
    pub fn adjust(&self, delta: i64) {
        if delta > 0 {
            self.add(delta as u64);
        } else if delta < 0 {
            self.sub(delta.unsigned_abs());
        }
    }

    /// Current value recorded in this slot (clamped to `>= 0` on read).
    #[inline]
    #[must_use]
    pub fn get(&self) -> u64 {
        clamp_non_neg(self.current.load(Ordering::Relaxed))
    }
}

impl Drop for MemorySlot {
    fn drop(&mut self) {
        let prev = self.current.swap(0, Ordering::Relaxed);
        self.manager.adjust_bytes(self.class, prev.saturating_neg());
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn guard_tracks_class_and_releases_on_drop() {
        let mgr = MemoryManager::new(1024);
        {
            let mut g = mgr.reserve_mandatory(MemoryClass::TxnSpill, 200);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 200);
            assert_eq!(mgr.total_used(), 200);
            g.grow_mandatory(150);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 350);
            g.shrink(100);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 250);
            g.resize_mandatory(400);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 400);
            g.resize_mandatory(100);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 100);
        }
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);
        assert_eq!(mgr.total_used(), 0);
        assert_eq!(mgr.snapshot().peak(MemoryClass::TxnSpill), 400);
    }

    #[test]
    fn guard_try_grow_and_try_resize_enforce_class_global_and_oom() {
        let shares = MemoryShares::from_budget(1000).with_txn_spill(300);
        let mgr = MemoryManager::with_shares(1000, shares);

        let mut g = MemoryGuard::empty(Arc::clone(&mgr), MemoryClass::TxnSpill);
        assert!(g.try_grow(0));
        assert!(g.try_grow(200));
        assert_eq!(g.bytes(), 200);
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 200);

        // Class share (300) blocks +150 without changing g.bytes() or manager counters.
        assert!(!g.try_grow(150));
        assert_eq!(g.bytes(), 200);
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 200);
        assert!(matches!(
            g.budget_exceeded_error(150),
            Error::MemoryBudgetExceeded {
                used: 350,
                budget: 300
            }
        ));

        // Exact fit succeeds; try_resize shrinks and grows cleanly.
        assert!(g.try_resize(300));
        assert_eq!(g.bytes(), 300);
        assert!(g.try_resize(100));
        assert_eq!(g.bytes(), 100);
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 100);

        // Global total_budget (1000) blocks growth even when class share has headroom.
        let _other = mgr.reserve_mandatory(MemoryClass::WriteBuffer, 850);
        assert!(!g.try_grow(100));
        assert_eq!(g.bytes(), 100);
        assert!(g.try_grow(50));
        assert_eq!(g.bytes(), 150);

        // Overflow delta fails without mutating manager.
        assert!(!g.try_grow(u64::MAX));
        assert_eq!(g.bytes(), 150);

        // Simulated OOM blocks non-zero growth, allows shrinking.
        mgr.set_fail_allocations(true);
        assert!(!g.try_grow(1));
        assert!(g.try_resize(50));
        assert_eq!(g.bytes(), 50);
        mgr.set_fail_allocations(false);

        drop(g);
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);
    }

    #[test]
    fn consumer_guard_divides_fair_budget_and_unregisters_on_drop() {
        let shares = MemoryShares::from_budget(16 << 20).with_txn_spill(1 << 20);
        let mgr = MemoryManager::with_shares(16 << 20, shares);

        assert_eq!(mgr.active_consumers(MemoryClass::TxnSpill), 0);
        assert_eq!(mgr.fair_budget(MemoryClass::TxnSpill, 64 << 10), 1 << 20);

        let c1 = mgr.register_consumer(MemoryClass::TxnSpill);
        assert_eq!(c1.active_consumers(), 1);
        assert_eq!(c1.fair_budget(64 << 10), 1 << 20);

        let c2 = mgr.register_consumer(MemoryClass::TxnSpill);
        let c3 = mgr.register_consumer(MemoryClass::TxnSpill);
        let c4 = mgr.register_consumer(MemoryClass::TxnSpill);
        assert_eq!(mgr.active_consumers(MemoryClass::TxnSpill), 4);
        assert_eq!(c1.fair_budget(64 << 10), 256 << 10);

        // Many consumers still respect floor `min_bytes.min(share)`.
        let mut extra = Vec::new();
        for _ in 0..32 {
            extra.push(mgr.register_consumer(MemoryClass::TxnSpill));
        }
        assert_eq!(mgr.active_consumers(MemoryClass::TxnSpill), 36);
        assert_eq!(c1.fair_budget(64 << 10), 64 << 10);
        drop(extra);
        drop((c2, c3, c4));
        assert_eq!(mgr.active_consumers(MemoryClass::TxnSpill), 1);
        assert_eq!(c1.fair_budget(64 << 10), 1 << 20);
        drop(c1);
        assert_eq!(mgr.active_consumers(MemoryClass::TxnSpill), 0);

        // Tiny share floors at share itself (never exceeds class share).
        let tiny = MemoryManager::with_shares(16 << 10, MemoryShares::from_budget(16 << 10));
        assert_eq!(tiny.share(MemoryClass::TxnSpill), 1024);
        assert_eq!(tiny.fair_budget(MemoryClass::TxnSpill, 64 << 10), 1024);

        // Unlimited returns u64::MAX.
        let unl = MemoryManager::unlimited();
        assert_eq!(unl.fair_budget(MemoryClass::TxnSpill, 64 << 10), u64::MAX);
    }

    #[test]
    fn slots_aggregate_multiple_sub_consumers_without_drift() {
        let mgr = MemoryManager::new(4096);
        let meta = mgr.slot(MemoryClass::ResidentMeta);
        let conflict = mgr.slot(MemoryClass::ResidentMeta);
        meta.set(300);
        conflict.set(500);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 800);
        assert_eq!(mgr.total_used(), 800);
        meta.set(100);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 600);
        meta.add(50);
        meta.sub(25);
        assert_eq!(meta.get(), 125);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 625);
        drop(conflict);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 125);
        drop(meta);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 0);
        assert_eq!(mgr.total_used(), 0);
    }

    #[test]
    fn shares_from_budget_partition_at_most_100_percent() {
        for budget in [0u64, 1, 15, 16, 100, 1024, 1 << 20, u64::MAX - 1] {
            let s = MemoryShares::from_budget(budget);
            let sum: u64 = s.as_array().iter().copied().sum();
            assert!(
                sum <= budget,
                "shares sum {sum} exceeds total_budget {budget}"
            );
        }
    }

    #[test]
    fn dynamic_arbitration_expands_idle_cache_and_yields_on_pressure() {
        let mgr = MemoryManager::new(1024);
        assert_eq!(mgr.share(MemoryClass::Cache), 384);
        assert_eq!(mgr.share(MemoryClass::WriteBuffer), 192);
        assert_eq!(mgr.share(MemoryClass::IndexDelta), 128);
        assert_eq!(mgr.share(MemoryClass::Query), 128);
        assert_eq!(mgr.share(MemoryClass::ResidentMeta), 64);
        assert_eq!(mgr.share(MemoryClass::TxnSpill), 64);
        assert_eq!(mgr.share(MemoryClass::MaintenanceRecovery), 64);
        // Idle cache expands dynamically up to 90% of total_budget (`ADR-0121`).
        let idle_cap = mgr.dynamic_cache_ceiling();
        assert_eq!(idle_cap, default_cache_ceiling(1024));
        assert_eq!(mgr.cache_target(idle_cap, 192), idle_cap);

        let cache = mgr.slot(MemoryClass::Cache);
        cache.set(idle_cap);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        let mgr_hook = Arc::downgrade(&mgr);
        let cache_evicted = Arc::new(AtomicU64::new(0));
        let evicted_hook = Arc::clone(&cache_evicted);
        mgr.set_reclaim_hook(Arc::new(move || {
            let Some(mgr_hook) = mgr_hook.upgrade() else {
                return;
            };
            calls_hook.fetch_add(1, Ordering::Relaxed);
            let target = mgr_hook.cache_target(idle_cap, 192);
            let cur = mgr_hook.used(MemoryClass::Cache);
            if cur > target {
                let delta = cur - target;
                mgr_hook.sub_bytes(MemoryClass::Cache, delta);
                evicted_hook.fetch_add(delta, Ordering::Relaxed);
            }
        }));

        // Bounded Query reservation triggers cache reclaim when cache expanded into idle headroom.
        let q = mgr
            .reserve_hard(MemoryClass::Query, 128)
            .expect("cache yields to Query burst");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(cache_evicted.load(Ordering::Relaxed) >= 26);
        assert!(mgr.total_used() <= 1024);
        assert_eq!(mgr.effective_write_buffer(idle_cap, 192, 64), 192);
        drop(q);

        // Restore cache accounting to match `cache` slot before drop.
        let evicted = cache_evicted.load(Ordering::Relaxed);
        mgr.add_bytes(MemoryClass::Cache, evicted);
        drop(cache);
        assert_eq!(mgr.total_used(), 0);
    }

    #[test]
    fn hard_reserve_enforces_class_share_and_global_budget() {
        let shares = MemoryShares::from_budget(4000).with_query(500);
        let mgr = MemoryManager::with_shares(4000, shares);

        // Filling WriteBuffer and ResidentMeta within total_budget does not steal Query's share.
        let _wb = mgr.reserve_mandatory(MemoryClass::WriteBuffer, 1000);
        let _meta = mgr.reserve_mandatory(MemoryClass::ResidentMeta, 2000);

        let g1 = mgr.reserve_hard(MemoryClass::Query, 300).unwrap();
        assert_eq!(mgr.remaining(MemoryClass::Query), 200);
        assert!(matches!(
            mgr.reserve_hard(MemoryClass::Query, 250),
            Err(Error::MemoryBudgetExceeded {
                used: 550,
                budget: 500
            })
        ));
        assert_eq!(mgr.used(MemoryClass::Query), 300);
        drop(g1);
        assert_eq!(mgr.used(MemoryClass::Query), 0);

        // Exceeding total_budget blocks bounded reservations even when class share has headroom.
        let _extra = mgr.reserve_mandatory(MemoryClass::Cache, 800);
        assert_eq!(mgr.total_used(), 3800);
        assert!(matches!(
            mgr.reserve_hard(MemoryClass::Query, 300),
            Err(Error::MemoryBudgetExceeded {
                used: 4100,
                budget: 4000
            })
        ));
        assert_eq!(mgr.used(MemoryClass::Query), 0);
        assert_eq!(mgr.total_used(), 3800);
        let g2 = mgr.reserve_hard(MemoryClass::Query, 200).unwrap();
        assert_eq!(mgr.total_used(), 4000);
        drop(g2);
        assert_eq!(mgr.total_used(), 3800);
    }

    #[test]
    fn reclaim_is_non_reentrant() {
        let mgr = MemoryManager::new(1024);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let mgr2 = Arc::downgrade(&mgr);
        mgr.set_reclaim_hook(Arc::new(move || {
            calls2.fetch_add(1, Ordering::Relaxed);
            if let Some(mgr2) = mgr2.upgrade() {
                mgr2.reclaim();
            }
        }));
        mgr.reclaim();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // multi-threaded atomic stress test in leaf crate
    fn concurrent_slot_set_and_deltas_have_zero_drift() {
        let mgr = MemoryManager::new(1 << 20);
        let shared_slot = Arc::new(mgr.slot(MemoryClass::Cache));
        let delta_slot = Arc::new(mgr.slot(MemoryClass::WriteBuffer));

        std::thread::scope(|s| {
            for tid in 0..4u64 {
                let ss = Arc::clone(&shared_slot);
                let ds = Arc::clone(&delta_slot);
                s.spawn(move || {
                    for i in 0..5_000u64 {
                        ss.set(((i + tid) % 17) * 64);
                        ds.add(128);
                        ds.sub(128);
                    }
                });
            }
        });

        let expected_cache = shared_slot.get();
        assert_eq!(mgr.used(MemoryClass::Cache), expected_cache);
        assert_eq!(delta_slot.get(), 0);
        assert_eq!(mgr.used(MemoryClass::WriteBuffer), 0);
        drop(shared_slot);
        drop(delta_slot);
        assert_eq!(mgr.used(MemoryClass::Cache), 0);
        assert_eq!(mgr.used(MemoryClass::WriteBuffer), 0);
        assert_eq!(mgr.total_used(), 0);
    }

    #[test]
    fn from_budget_with_query_keeps_share_sum_within_total_budget() {
        for &(budget, query) in &[
            (16 << 20, 1 << 20),
            (16 << 20, 2 << 20),
            (16 << 20, 8 << 20),
            (16 << 20, 16 << 20),
            (16 << 20, 64 << 20),
            (256 << 20, 256 << 20),
            (100, 99),
            (100, 100),
            (100, 500),
            (0, 1024),
        ] {
            let shares = MemoryShares::from_budget_with_query(budget, query);
            assert!(
                shares.total() <= budget,
                "shares sum {} exceeded total budget {} for query={}",
                shares.total(),
                budget,
                query
            );
            assert_eq!(shares.query, query.min((budget as u128 * 3 / 4) as u64));
            if budget >= 64 {
                assert!(
                    shares.cache > 0,
                    "cache must not starve to 0 B for budget={budget}"
                );
            }
        }
        let unl = MemoryShares::from_budget_with_query(u64::MAX, 4 << 20);
        assert_eq!(unl.query, 4 << 20);
        assert_eq!(unl.cache, u64::MAX);
    }

    #[test]
    fn process_allocated_hook_reports_untracked_bytes_and_enforces_soft_limit() {
        let mgr = MemoryManager::new(16 << 20);
        assert_eq!(mgr.process_allocated_bytes(), None);
        assert_eq!(mgr.untracked_bytes(), 0);
        assert_eq!(mgr.soft_process_limit(), 0);

        let simulated_live = Arc::new(AtomicU64::new(500));
        let hook_live = Arc::clone(&simulated_live);
        mgr.set_process_allocated_hook(Arc::new(move || hook_live.load(Ordering::Acquire)));

        // 200 tracked vs 500 live -> 300 untracked.
        let _tracked = mgr.reserve_mandatory(MemoryClass::Cache, 200);
        assert_eq!(mgr.process_allocated_bytes(), Some(500));
        assert_eq!(mgr.untracked_bytes(), 300);
        let snap = mgr.snapshot();
        assert_eq!(snap.process_allocated_bytes, Some(500));
        assert_eq!(snap.untracked_bytes, 300);
        assert_eq!(snap.soft_process_limit_bytes, 0);

        // Configure a 600-byte soft ceiling with a reclaim hook that verifies `cache_target()`
        // shrinks during soft-limit reclaim and drops 250 bytes of live heap.
        mgr.set_soft_process_limit(600);
        assert_eq!(mgr.remaining(MemoryClass::Query), 100);
        let cache_target_before = mgr.cache_target(1024, 0);
        assert_eq!(cache_target_before, 1024);
        let seen_shrunk_target = Arc::new(AtomicU64::new(u64::MAX));
        let seen_shrunk_hook = Arc::clone(&seen_shrunk_target);
        let mgr_hook = Arc::downgrade(&mgr);
        let reclaim_calls = Arc::new(AtomicUsize::new(0));
        let reclaim_calls_hook = Arc::clone(&reclaim_calls);
        let reclaim_live = Arc::clone(&simulated_live);
        mgr.set_reclaim_hook(Arc::new(move || {
            let Some(mgr_hook) = mgr_hook.upgrade() else {
                return;
            };
            reclaim_calls_hook.fetch_add(1, Ordering::Relaxed);
            seen_shrunk_hook.store(mgr_hook.cache_target(1024, 0), Ordering::Release);
            // Evict 250 B on first reclaim pass.
            let cur = reclaim_live.load(Ordering::Acquire);
            if cur >= 450 {
                reclaim_live.store(cur - 250, Ordering::Release);
            }
        }));

        // Requesting 200 B exceeds 600 B (500 + 200 > 600), triggers reclaim (500 -> 250), and
        // succeeds on retry (250 + 200 <= 600).
        let g1 = mgr
            .reserve_hard(MemoryClass::Query, 200)
            .expect("reclaim clears soft limit");
        assert_eq!(reclaim_calls.load(Ordering::Relaxed), 1);
        assert!(
            seen_shrunk_target.load(Ordering::Acquire) < cache_target_before,
            "expected soft-limit reclaim to shrink cache_target during hook"
        );
        assert_eq!(mgr.cache_target(1024, 0), cache_target_before);
        simulated_live.store(450, Ordering::Release);

        // Reclaim hook will drop 450 -> 200, still too small for a 500 B request (200 + 500 > 600).
        let err = mgr.reserve_hard(MemoryClass::Query, 500).unwrap_err();
        assert!(matches!(
            err,
            Error::MemoryBudgetExceeded {
                used: 700,
                budget: 600
            }
        ));
        assert_eq!(reclaim_calls.load(Ordering::Relaxed), 2);
        drop(g1);
    }

    #[test]
    fn over_share_request_does_not_evict_cache_or_latch_hysteresis() {
        let shares = MemoryShares::from_budget(1024).with_query(128);
        let mgr = MemoryManager::with_shares(1024, shares);
        let idle_cap = mgr.dynamic_cache_ceiling();
        let cache = mgr.slot(MemoryClass::Cache);
        cache.set(idle_cap);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        let mgr_hook = Arc::downgrade(&mgr);
        mgr.set_reclaim_hook(Arc::new(move || {
            let Some(mgr_hook) = mgr_hook.upgrade() else {
                return;
            };
            calls_hook.fetch_add(1, Ordering::Relaxed);
            let target = mgr_hook.cache_target(idle_cap, 0);
            let cur = mgr_hook.used(MemoryClass::Cache);
            if cur > target {
                mgr_hook.sub_bytes(MemoryClass::Cache, cur - target);
            }
        }));

        // Requesting 512 B exceeds Query's 128 B share: must fail without touching warm cache or
        // latching hysteresis high_water.
        let err = mgr.reserve_hard(MemoryClass::Query, 512).unwrap_err();
        assert!(matches!(
            err,
            Error::MemoryBudgetExceeded {
                used: 512,
                budget: 128
            }
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(mgr.used(MemoryClass::Cache), idle_cap);
        assert_eq!(mgr.cache_target(idle_cap, 0), idle_cap);
        drop(cache);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // multi-threaded burst serialization test in leaf crate
    fn concurrent_bursts_serialize_reclaim_and_both_succeed_without_spurious_oom() {
        let shares = MemoryShares::from_budget(1024)
            .with_query(256)
            .with_txn_spill(256);
        let mgr = MemoryManager::with_shares(1024, shares);
        let idle_cap = mgr.dynamic_cache_ceiling();
        mgr.add_bytes(MemoryClass::Cache, idle_cap);

        let in_hook = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(std::sync::Barrier::new(2));
        let mgr_hook = Arc::downgrade(&mgr);
        let in_hook_c = Arc::clone(&in_hook);
        mgr.set_reclaim_hook(Arc::new(move || {
            let Some(mgr_hook) = mgr_hook.upgrade() else {
                return;
            };
            assert!(
                !in_hook_c.swap(true, Ordering::AcqRel),
                "reclaim hook executed concurrently"
            );
            let target = mgr_hook.cache_target(idle_cap, 0);
            let cur = mgr_hook.used(MemoryClass::Cache);
            if cur > target {
                mgr_hook.sub_bytes(MemoryClass::Cache, cur - target);
            }
            in_hook_c.store(false, Ordering::Release);
        }));

        std::thread::scope(|s| {
            let m1 = Arc::clone(&mgr);
            let b1 = Arc::clone(&entered);
            let t1 = s.spawn(move || {
                b1.wait();
                m1.reserve_hard(MemoryClass::Query, 200)
                    .expect("Query burst must succeed after serialized reclaim")
            });
            let m2 = Arc::clone(&mgr);
            let b2 = Arc::clone(&entered);
            let t2 = s.spawn(move || {
                b2.wait();
                m2.reserve_hard(MemoryClass::TxnSpill, 200)
                    .expect("TxnSpill burst must succeed after serialized reclaim")
            });
            let g1 = t1.join().unwrap();
            let g2 = t2.join().unwrap();
            assert!(mgr.total_used() <= 1024);
            drop(g1);
            drop(g2);
        });
        assert_eq!(mgr.pending_pressure_bytes(), 0);
        let rem_cache = mgr.used(MemoryClass::Cache);
        mgr.sub_bytes(MemoryClass::Cache, rem_cache);
        assert_eq!(mgr.total_used(), 0);
    }

    #[cfg(feature = "testing")]
    #[test]
    fn non_sticky_oom_failpoint_is_not_swallowed_by_reclaim_retry() {
        let shares = MemoryShares::from_budget(1024)
            .with_cache(512)
            .with_query(512);
        let mgr = MemoryManager::with_shares(1024, shares);
        let reclaims = Arc::new(AtomicUsize::new(0));
        {
            let m = Arc::downgrade(&mgr);
            let r = Arc::clone(&reclaims);
            mgr.set_reclaim_hook(Arc::new(move || {
                let Some(m) = m.upgrade() else {
                    return;
                };
                r.fetch_add(1, Ordering::Relaxed);
                let cur = m.used(MemoryClass::Cache);
                if cur > 0 {
                    m.sub_bytes(MemoryClass::Cache, cur);
                }
            }));
        }
        mgr.add_bytes(MemoryClass::Cache, 512);

        // 1. `try_reserve`: non-sticky k=1 failpoint must return None without invoking reclaim.
        mgr.arm_oom_on_index(1, false);
        assert!(
            mgr.try_reserve(MemoryClass::Query, 64).is_none(),
            "non-sticky failpoint must not be swallowed by try_reserve reclaim retry"
        );
        assert_eq!(mgr.oom_failpoint_trips(), 1);
        assert_eq!(reclaims.load(Ordering::Relaxed), 0);

        // 2. `MemoryGuard::try_grow`: non-sticky k=1 failpoint must return false without reclaim.
        mgr.disarm_oom_failpoint();
        let mut g = mgr.try_reserve(MemoryClass::Query, 64).unwrap();
        mgr.arm_oom_on_index(1, false);
        assert!(
            !g.try_grow(64),
            "non-sticky failpoint must not be swallowed by try_grow reclaim retry"
        );
        assert_eq!(mgr.oom_failpoint_trips(), 1);
        assert_eq!(reclaims.load(Ordering::Relaxed), 0);
        drop(g);

        // 3. `TrackedVec::try_reserve`: non-sticky k=1 failpoint must return Err without reclaim.
        mgr.arm_oom_on_index(1, false);
        let mut tv: crate::TrackedVec<u8> =
            crate::TrackedVec::new(Arc::clone(&mgr), MemoryClass::Query);
        assert!(
            tv.try_reserve(64).is_err(),
            "non-sticky failpoint must not be swallowed by TrackedVec reclaim retry"
        );
        assert_eq!(mgr.oom_failpoint_trips(), 1);
        assert_eq!(reclaims.load(Ordering::Relaxed), 0);
        mgr.disarm_oom_failpoint();
        drop(tv);

        mgr.sub_bytes(MemoryClass::Cache, 512);
        assert_eq!(mgr.total_used(), 0);
    }

    #[test]
    fn cache_class_reclaim_retry_does_not_self_block_above_half_ceiling() {
        let budget = 64 * 1024;
        let mgr = MemoryManager::new(budget);
        let ceiling = mgr.dynamic_cache_ceiling();
        let large_req = ceiling * 3 / 4; // strictly > ceiling / 2
        assert!(large_req * 2 > ceiling);

        mgr.add_bytes(MemoryClass::Cache, ceiling);
        {
            let m = Arc::downgrade(&mgr);
            mgr.set_reclaim_hook(Arc::new(move || {
                let Some(m) = m.upgrade() else {
                    return;
                };
                let target = m.cache_target(ceiling, 0);
                let cur = m.used(MemoryClass::Cache);
                if cur > target {
                    m.sub_bytes(MemoryClass::Cache, cur - target);
                }
            }));
        }

        let guard = mgr
            .try_reserve(MemoryClass::Cache, large_req)
            .expect("Cache try_reserve > ceiling/2 must not self-block under reclaim pressure");
        assert!(mgr.total_used() <= budget);
        drop(guard);

        let cur = mgr.used(MemoryClass::Cache);
        if cur < ceiling {
            mgr.add_bytes(MemoryClass::Cache, ceiling - cur);
        }
        let buf = crate::TrackedBuf::try_with_capacity(
            large_req as usize,
            Arc::clone(&mgr),
            MemoryClass::Cache,
        )
        .expect("Cache TrackedBuf > ceiling/2 must not self-block under reclaim pressure");
        assert!(mgr.total_used() <= budget);
        drop(buf);

        let rem = mgr.used(MemoryClass::Cache);
        mgr.sub_bytes(MemoryClass::Cache, rem);
        assert_eq!(mgr.total_used(), 0);
        assert_eq!(mgr.pending_pressure_bytes(), 0);
    }

    #[test]
    fn arbitrator_cache_target_tracks_external_non_cache_rise_and_drop() {
        let budget = 16 << 20;
        let mgr = MemoryManager::new(budget);
        let arb = mgr.arbitrator();
        let idle = arb.idle_cache_ceiling();
        assert_eq!(arb.cache_target_bytes(), idle);

        // Asynchronous rise in MemoryManager non-cache usage must shrink arbitrator cache target.
        let burst = 8 << 20;
        mgr.add_bytes(MemoryClass::Query, burst);
        assert_eq!(arb.cache_target_bytes(), budget - burst);

        // Asynchronous drop back to 0 must NOT stay pinned at `budget - burst`.
        mgr.sub_bytes(MemoryClass::Query, burst);
        assert_eq!(arb.cache_target_bytes(), idle);
        assert_eq!(mgr.total_used(), 0);
    }

    #[cfg(feature = "std")]
    #[test]
    #[allow(clippy::disallowed_methods)] // multi-threaded contention stress test in leaf crate
    fn shared_ledger_enforces_single_total_budget_and_reclaims_cache_for_work_slabs() {
        let slab = DEFAULT_SLAB_BYTES as u64; // 128 KiB
        let budget = slab * 4; // 512 KiB
        let shares = MemoryShares::from_budget(budget)
            .with_write_buffer(slab * 3)
            .with_query(slab * 2);
        let mgr = MemoryManager::with_shares(budget, shares);
        let arb = Arc::clone(mgr.arbitrator());

        // 1. Direct regression for dual-ledger 175% bypass: 384 KiB of non-cache MemoryGuard leaves
        //    room for at most ONE 128 KiB WorkSlab (512 KiB = 100%), never 4 WorkSlabs (896 KiB).
        let wb_guard = mgr
            .reserve_hard(MemoryClass::WriteBuffer, slab * 3)
            .expect("384 KiB fits in 512 KiB budget");
        let ws1 = arb
            .try_claim_work_slab()
            .expect("remaining 128 KiB fits one WorkSlab");
        assert_eq!(mgr.total_used(), budget);
        assert_eq!(mgr.non_cache_used(), budget);
        assert_eq!(mgr.slab_non_cache_used(), slab);
        assert_eq!(mgr.used(MemoryClass::Query), 0);
        assert_eq!(mgr.snapshot().total_used(), budget);
        assert!(
            arb.try_claim_work_slab().is_err(),
            "second WorkSlab must fail at 100% shared total_budget"
        );
        assert!(
            mgr.try_reserve(MemoryClass::Query, 1).is_none(),
            "1-byte Query claim must fail while WorkSlab + WriteBuffer saturate budget"
        );
        drop(ws1);
        drop(wb_guard);
        assert_eq!(mgr.total_used(), 0);
        assert_eq!(mgr.slab_non_cache_used(), 0);

        // 2. Arbitrator cache buckets (`CacheSlab`, `CacheMeta`, `CacheLarge`) charge
        //    `MemoryClass::Cache` and enforce `cache_target` on metadata charges.
        let cs1 = arb.try_claim_cache_slab().expect("cache slab 1");
        let cs2 = arb.try_claim_cache_slab().expect("cache slab 2");
        let cs3 = arb.try_claim_cache_slab().expect("cache slab 3");
        assert_eq!(mgr.used(MemoryClass::Cache), slab * 3);
        assert_eq!(mgr.total_used(), slab * 3);
        let target = arb.cache_target_bytes();
        let meta_headroom = target - (slab * 3);
        assert!(
            arb.try_charge_cache_meta(meta_headroom + 1).is_err(),
            "cache metadata must not exceed cache_target into work_reserve"
        );
        arb.try_charge_cache_meta(4096).expect("4 KiB meta fits");
        assert_eq!(mgr.used(MemoryClass::Cache), slab * 3 + 4096);
        arb.release_cache_meta(4096);

        // 3. WorkSlab burst triggers `reclaim_hook` outside `arb.state` when warm cache expanded
        //    into idle 90% headroom, without consuming `MemoryShares::query`.
        let held_cache = Arc::new(std::sync::Mutex::new(vec![cs1, cs2, cs3]));
        let held_hook = Arc::clone(&held_cache);
        let arb_hook = Arc::downgrade(&arb);
        mgr.set_reclaim_hook(Arc::new(move || {
            let Some(arb_hook) = arb_hook.upgrade() else {
                return;
            };
            let tgt = arb_hook.available_cache_target_bytes();
            let mut slabs = held_hook.lock().unwrap();
            while (slabs.len() as u64) * slab > tgt {
                if let Some(ev) = slabs.pop() {
                    arb_hook.return_cache_slab(ev);
                } else {
                    break;
                }
            }
        }));
        let w_burst1 = arb.try_claim_work_slab().expect("work slab 1");
        let w_burst2 = arb
            .try_claim_work_slab()
            .expect("work slab 2 reclaims warm cache slab via reclaim_hook");
        assert!(mgr.total_used() <= budget);
        assert_eq!(mgr.slab_non_cache_used(), slab * 2);
        drop((w_burst1, w_burst2));
        for rem in held_cache.lock().unwrap().drain(..) {
            arb.return_cache_slab(rem);
        }
        assert_eq!(mgr.total_used(), 0);

        // 4. Multi-threaded contention across TrackedBuf, WorkSlab, and CacheSlab never crosses
        //    `1.0x total_budget`.
        std::thread::scope(|s| {
            for tid in 0..6u64 {
                let m = Arc::clone(&mgr);
                let a = Arc::clone(&arb);
                s.spawn(move || {
                    for iter in 0..200u64 {
                        match (tid + iter) % 3 {
                            0 => {
                                let g = m.try_reserve(MemoryClass::WriteBuffer, 48 * 1024);
                                assert!(m.total_used() <= budget);
                                drop(g);
                            }
                            1 => {
                                let w = a.try_claim_work_slab();
                                assert!(m.total_used() <= budget);
                                drop(w);
                            }
                            _ => {
                                if let Ok(c) = a.try_claim_cache_slab() {
                                    assert!(m.total_used() <= budget);
                                    a.return_cache_slab(c);
                                }
                            }
                        }
                    }
                });
            }
        });
        let _ = arb.trim_free_list();
        assert_eq!(mgr.total_used(), 0);
        assert_eq!(mgr.slab_non_cache_used(), 0);
        assert_eq!(arb.snapshot().total_used_bytes, 0);
    }

    #[cfg(feature = "std")]
    #[test]
    fn soft_process_limit_trims_free_pool_after_reclaim_hook() {
        let slab = DEFAULT_SLAB_BYTES as u64;
        let budget = 8 * slab;
        let shares = MemoryShares::from_budget(budget)
            .with_cache(4 * slab)
            .with_query(4 * slab);
        let mgr = MemoryManager::with_shares(budget, shares);
        let arb = mgr.arbitrator();

        // Simulate a warm slab cache holding 2 physical slabs; when evicted, slabs return to
        // `arb.free_pool` and stay heap-allocated until `trim_free_list()` releases them.
        let held_slabs: Arc<std::sync::Mutex<Vec<Slab>>> = Arc::new(std::sync::Mutex::new(vec![
            arb.try_claim_cache_slab().expect("slab 1"),
            arb.try_claim_cache_slab().expect("slab 2"),
        ]));
        let held_count = Arc::new(AtomicU64::new(2));
        assert_eq!(arb.snapshot().free_list_slabs, 0);

        {
            let count = Arc::clone(&held_count);
            let arb_hook = Arc::downgrade(arb);
            mgr.set_process_allocated_hook(Arc::new(move || {
                let cache_n = count.load(Ordering::Acquire);
                let free_n = arb_hook
                    .upgrade()
                    .map_or(0, |a| a.free_list_slabs_atomic() as u64);
                (cache_n + free_n) * slab
            }));
        }
        {
            let held = Arc::clone(&held_slabs);
            let count = Arc::clone(&held_count);
            let arb_hook = Arc::downgrade(arb);
            mgr.set_reclaim_hook(Arc::new(move || {
                let Some(arb_hook) = arb_hook.upgrade() else {
                    return;
                };
                let evicted: Vec<Slab> = held.lock().unwrap().drain(..).collect();
                count.store(0, Ordering::Release);
                for s in evicted {
                    arb_hook.return_cache_slab(s);
                }
            }));
        }

        // Soft limit equals the 2 currently warm cache slabs; any additional 1-slab claim must
        // evict the cache slabs AND trim `free_pool` before retrying admission.
        mgr.set_soft_process_limit(2 * slab);

        let guard = mgr
            .try_reserve(MemoryClass::Query, slab)
            .expect("try_reserve must trim post-hook free_pool under soft_process_limit");
        assert_eq!(arb.snapshot().free_list_slabs, 0);
        assert!(arb.snapshot().slabs_trimmed_to_os >= 2);
        drop(guard);

        // Repeat the same scenario for `MemoryArbitrator::try_claim_work_slab`.
        {
            let mut h = held_slabs.lock().unwrap();
            h.push(arb.try_claim_cache_slab().expect("slab 3"));
            h.push(arb.try_claim_cache_slab().expect("slab 4"));
            held_count.store(2, Ordering::Release);
        }
        let work = arb
            .try_claim_work_slab()
            .expect("try_claim_work_slab must trim post-hook free_pool under soft_process_limit");
        assert_eq!(arb.snapshot().free_list_slabs, 0);
        drop(work);
        let _ = arb.trim_free_list();
    }

    #[cfg(feature = "std")]
    #[test]
    fn free_slab_pool_enforces_total_budget_without_soft_process_limit() {
        let slab = DEFAULT_SLAB_BYTES as u64;
        let budget = 8 * slab;
        let shares = MemoryShares::from_budget(budget)
            .with_cache(6 * slab)
            .with_query(8 * slab);
        let mgr = MemoryManager::with_shares(budget, shares);
        let arb = mgr.arbitrator();
        assert_eq!(mgr.soft_process_limit(), 0);

        // Warm cache claims 6 slabs (75% of total_budget) and evicts them into `free_pool`.
        let held_slabs: Arc<std::sync::Mutex<Vec<Slab>>> = Arc::new(std::sync::Mutex::new(
            (0..6)
                .map(|_| arb.try_claim_cache_slab().expect("cache slab"))
                .collect(),
        ));
        {
            let held = Arc::clone(&held_slabs);
            let arb_hook = Arc::downgrade(arb);
            mgr.set_reclaim_hook(Arc::new(move || {
                let Some(arb_hook) = arb_hook.upgrade() else {
                    return;
                };
                let evicted: Vec<Slab> = held.lock().unwrap().drain(..).collect();
                for s in evicted {
                    arb_hook.return_cache_slab(s);
                }
            }));
        }

        // Request 7 slabs of non-slab Query memory with `soft_process_limit == 0`:
        // must evict warm cache AND trim `free_pool` so `total_used + free_list_bytes <= budget`.
        let q1 = mgr
            .try_reserve(MemoryClass::Query, 7 * slab)
            .expect("non-slab claim must trim evicted slabs from free_pool");
        let snap = arb.snapshot();
        assert!(
            mgr.total_used().saturating_add(snap.free_list_bytes) <= budget,
            "physical bytes {} + free_list {} exceeded total_budget {}",
            mgr.total_used(),
            snap.free_list_bytes,
            budget
        );
        assert!(snap.free_list_slabs <= 1);
        drop(q1);

        // Even with NO reclaim hook and pre-populated free_pool slabs, growing a non-slab
        // reservation trims excess free-list slabs instead of overshooting `total_budget`.
        let mgr2 = MemoryManager::with_shares(budget, shares);
        let arb2 = mgr2.arbitrator();
        let slabs: Vec<Slab> = (0..6)
            .map(|_| arb2.try_claim_cache_slab().expect("slab"))
            .collect();
        for s in slabs {
            arb2.return_cache_slab(s);
        }
        assert_eq!(arb2.snapshot().free_list_slabs, 6);
        let q2 = mgr2
            .try_reserve(MemoryClass::Query, 6 * slab)
            .expect("try_reserve must trim free_pool even without reclaim_hook");
        let snap2 = arb2.snapshot();
        assert!(
            mgr2.total_used().saturating_add(snap2.free_list_bytes) <= budget,
            "physical bytes {} + free_list {} exceeded total_budget {}",
            mgr2.total_used(),
            snap2.free_list_bytes,
            budget
        );
        assert_eq!(snap2.free_list_slabs, 2);
        drop(q2);

        // Sub-4-slab budget never caches slabs above `total_budget`.
        let tiny_budget = 2 * slab;
        let tiny_mgr = MemoryManager::with_shares(
            tiny_budget,
            MemoryShares::from_budget(tiny_budget)
                .with_cache(tiny_budget)
                .with_query(tiny_budget),
        );
        let tiny_arb = tiny_mgr.arbitrator();
        let s1 = tiny_arb.try_claim_cache_slab().expect("tiny s1");
        let g = tiny_mgr
            .try_reserve(MemoryClass::Query, slab)
            .expect("tiny query");
        tiny_arb.return_cache_slab(s1);
        assert!(
            tiny_mgr
                .total_used()
                .saturating_add(tiny_arb.snapshot().free_list_bytes)
                <= tiny_budget
        );
        drop(g);

        // `try_claim_cache_large` and `try_charge_cache_meta` back fresh OS heap allocations and
        // must trim `FreeSlabPool` to enforce `total_used + free_list_bytes <= total_budget` even
        // when `soft_process_limit == 0`.
        let mgr3 = MemoryManager::with_shares(
            budget,
            MemoryShares::from_budget(budget).with_cache(7 * slab),
        );
        let arb3 = mgr3.arbitrator();
        let slabs3: Vec<Slab> = (0..7)
            .map(|_| arb3.try_claim_cache_slab().expect("slab3"))
            .collect();
        for s in slabs3 {
            arb3.return_cache_slab(s);
        }
        assert_eq!(arb3.snapshot().free_list_slabs, 7);
        arb3.try_claim_cache_large(5 * slab)
            .expect("try_claim_cache_large must trim free_pool");
        arb3.try_charge_cache_meta(slab)
            .expect("try_charge_cache_meta must trim free_pool");
        let snap3 = arb3.snapshot();
        assert!(
            mgr3.total_used().saturating_add(snap3.free_list_bytes) <= budget,
            "cache_large/meta {} + free_list {} exceeded total_budget {}",
            mgr3.total_used(),
            snap3.free_list_bytes,
            budget
        );
        assert!(snap3.free_list_slabs <= 2);
        arb3.release_cache_meta(slab);
        arb3.release_cache_large(5 * slab);
    }

    #[cfg(feature = "std")]
    #[test]
    fn reserve_transient_io_falls_back_during_post_spike_cache_hysteresis() {
        let budget = 4 * 1024 * 1024;
        let mgr = MemoryManager::new(budget);
        // Pin the entire budget in Query and trigger arbitrator observation so the 50 ms
        // hysteresis high-water mark latches at `budget`, driving `lock_free_cache_target_bytes()`
        // to 0 even right after the pin drops.
        let pin = mgr.reserve_mandatory(MemoryClass::Query, budget);
        let _ = mgr.arbitrator().observe_combined_non_cache_high_water();
        drop(pin);

        // Hard Cache reservation during hysteresis reports the effective 0-byte target cap rather
        // than the full 4 MiB total_budget.
        let cache_err = mgr
            .reserve_hard(MemoryClass::Cache, 16_384)
            .expect_err("Cache must stay throttled during hysteresis window");
        assert!(
            matches!(cache_err, Error::MemoryBudgetExceeded { budget: 0, .. }),
            "expected effective Cache cap 0, got {cache_err:?}"
        );

        // Transient I/O reservation falls back cleanly to Query during hysteresis and refunds to 0.
        let g = mgr
            .reserve_transient_io(MemoryClass::Query, 16_384)
            .expect("reserve_transient_io must fall back to Query during Cache hysteresis");
        assert_eq!(g.class(), MemoryClass::Query);
        assert_eq!(mgr.used(MemoryClass::Query), 16_384);
        drop(g);
        assert_eq!(mgr.total_used(), 0);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    #[test]
    fn loom_memory_slot_concurrent_set_zero_drift() {
        loom::model(|| {
            let mgr = MemoryManager::new(1024);
            let slot = Arc::new(mgr.slot(MemoryClass::Cache));
            let s1 = Arc::clone(&slot);
            let s2 = Arc::clone(&slot);
            let t1 = loom::thread::spawn(move || {
                s1.set(100);
            });
            let t2 = loom::thread::spawn(move || {
                s2.set(0);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            let final_slot = slot.get();
            assert_eq!(mgr.used(MemoryClass::Cache), final_slot);
            assert_eq!(mgr.total_used(), final_slot);
            drop(slot);
            assert_eq!(mgr.used(MemoryClass::Cache), 0);
            assert_eq!(mgr.total_used(), 0);
        });
    }

    #[test]
    fn loom_memory_slot_concurrent_add_sub_zero_drift() {
        loom::model(|| {
            let mgr = MemoryManager::new(1024);
            let slot = Arc::new(mgr.slot(MemoryClass::IndexDelta));
            let s1 = Arc::clone(&slot);
            let s2 = Arc::clone(&slot);
            let t1 = loom::thread::spawn(move || {
                s1.add(64);
                s1.sub(64);
            });
            let t2 = loom::thread::spawn(move || {
                s2.add(32);
                s2.sub(32);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            assert_eq!(slot.get(), 0);
            assert_eq!(mgr.used(MemoryClass::IndexDelta), 0);
            assert_eq!(mgr.total_used(), 0);
        });
    }

    #[test]
    fn loom_try_claim_bounded_enforces_global_cap() {
        loom::model(|| {
            let shares = MemoryShares::from_budget(160)
                .with_query(100)
                .with_cache(100);
            let mgr = MemoryManager::with_shares(160, shares);
            let m1 = Arc::clone(&mgr);
            let m2 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || m1.try_claim_bounded(MemoryClass::Query, 100));
            let t2 = loom::thread::spawn(move || m2.try_claim_bounded(MemoryClass::Cache, 100));
            let ok1 = t1.join().unwrap();
            let ok2 = t2.join().unwrap();
            // At most one of the two 100-byte claims can succeed under the 160-byte global cap.
            assert!(!(ok1 && ok2), "both claims succeeded past global budget");
            assert!(mgr.total_used() <= 160);
            assert_eq!(mgr.used(MemoryClass::Query), if ok1 { 100 } else { 0 });
            assert_eq!(mgr.used(MemoryClass::Cache), if ok2 { 100 } else { 0 });
            if ok1 {
                mgr.sub_bytes(MemoryClass::Query, 100);
            }
            if ok2 {
                mgr.sub_bytes(MemoryClass::Cache, 100);
            }
            assert_eq!(mgr.used(MemoryClass::Query), 0);
            assert_eq!(mgr.used(MemoryClass::Cache), 0);
            assert_eq!(mgr.total_used(), 0);
        });
    }

    #[test]
    fn loom_consumer_guard_concurrent_register_drop_zero_drift() {
        loom::model(|| {
            let shares = MemoryShares::from_budget(512).with_txn_spill(128);
            let mgr = MemoryManager::with_shares(512, shares);
            let m1 = Arc::clone(&mgr);
            let m2 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || {
                let c = m1.register_consumer(MemoryClass::TxnSpill);
                let budget = c.fair_budget(32);
                assert!(budget == 64 || budget == 128);
                drop(c);
            });
            let t2 = loom::thread::spawn(move || {
                let c = m2.register_consumer(MemoryClass::TxnSpill);
                let budget = c.fair_budget(32);
                assert!(budget == 64 || budget == 128);
                drop(c);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            assert_eq!(mgr.active_consumers(MemoryClass::TxnSpill), 0);
        });
    }

    #[test]
    fn loom_memory_guard_try_grow_enforces_share_zero_drift() {
        loom::model(|| {
            let shares = MemoryShares::from_budget(512).with_txn_spill(128);
            let mgr = MemoryManager::with_shares(512, shares);
            let m1 = Arc::clone(&mgr);
            let m2 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || {
                let mut g = MemoryGuard::empty(m1, MemoryClass::TxnSpill);
                let ok = g.try_grow(80);
                (ok, g)
            });
            let t2 = loom::thread::spawn(move || {
                let mut g = MemoryGuard::empty(m2, MemoryClass::TxnSpill);
                let ok = g.try_grow(80);
                (ok, g)
            });
            let (ok1, g1) = t1.join().unwrap();
            let (ok2, g2) = t2.join().unwrap();
            assert!(!(ok1 && ok2), "both guards grew past 128-byte class share");
            assert!(mgr.used(MemoryClass::TxnSpill) <= 128);
            assert_eq!(g1.bytes(), if ok1 { 80 } else { 0 });
            assert_eq!(g2.bytes(), if ok2 { 80 } else { 0 });
            drop(g1);
            drop(g2);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);
            assert_eq!(mgr.total_used(), 0);
        });
    }

    #[test]
    fn loom_concurrent_classes_global_budget_and_slot_zero_drift() {
        loom::model(|| {
            let shares = MemoryShares::from_budget(160)
                .with_query(120)
                .with_txn_spill(120)
                .with_cache(120);
            let mgr = MemoryManager::with_shares(160, shares);
            let m1 = Arc::clone(&mgr);
            let m2 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || {
                let g = m1.try_reserve(MemoryClass::Query, 100);
                drop(g);
            });
            let t2 = loom::thread::spawn(move || {
                let mut g = MemoryGuard::empty(Arc::clone(&m2), MemoryClass::TxnSpill);
                let _ = g.try_grow(100);
                let slot = m2.slot(MemoryClass::Cache);
                slot.set(40);
                drop(slot);
                drop(g);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            assert_eq!(mgr.used(MemoryClass::Query), 0);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);
            assert_eq!(mgr.used(MemoryClass::Cache), 0);
            assert_eq!(mgr.total_used(), 0);
        });
    }

    #[test]
    fn loom_reclaim_soft_limit_mutual_exclusion_and_admission() {
        loom::model(|| {
            let shares = MemoryShares::from_budget(256)
                .with_cache(128)
                .with_query(128);
            let mgr = MemoryManager::with_shares(256, shares);
            let live_proc = Arc::new(AtomicU64::new(96));
            let in_hook = Arc::new(AtomicBool::new(false));

            mgr.add_bytes(MemoryClass::Cache, 64);
            mgr.set_soft_process_limit(100);
            {
                let p = Arc::clone(&live_proc);
                mgr.set_process_allocated_hook(Arc::new(move || p.load(Ordering::Acquire)));
            }
            {
                let m = Arc::clone(&mgr);
                let p = Arc::clone(&live_proc);
                let h = Arc::clone(&in_hook);
                mgr.set_reclaim_hook(Arc::new(move || {
                    assert!(
                        !h.swap(true, Ordering::AcqRel),
                        "reclaim hook entered concurrently"
                    );
                    let target = m.cache_target(128, 0);
                    let cur = m.used(MemoryClass::Cache);
                    if cur > target {
                        let evict = cur - target;
                        p.fetch_sub(evict, Ordering::AcqRel);
                        m.sub_bytes(MemoryClass::Cache, evict);
                    }
                    h.store(false, Ordering::Release);
                }));
            }

            let m1 = Arc::clone(&mgr);
            let m2 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || {
                let g = m1.try_reserve(MemoryClass::Query, 40);
                drop(g);
            });
            let t2 = loom::thread::spawn(move || {
                m2.reclaim_for_soft_limit(40);
            });
            t1.join().unwrap();
            t2.join().unwrap();

            assert!(!in_hook.load(Ordering::Acquire));
            assert!(mgr.ledger.reclaim_owner.lock().unwrap().is_none());
            assert_eq!(mgr.pending_pressure_bytes(), 0);
            assert_eq!(mgr.used(MemoryClass::Query), 0);
            assert_eq!(mgr.total_used(), mgr.used(MemoryClass::Cache));
        });
    }

    #[test]
    fn loom_try_claim_total_budget_rollback_and_consumer_fair_budget() {
        loom::model(|| {
            let shares = MemoryShares::from_budget(100)
                .with_query(100)
                .with_maintenance_recovery(100);
            let mgr = MemoryManager::with_shares(100, shares);

            let m1 = Arc::clone(&mgr);
            let m2 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || {
                let c = m1.register_consumer(MemoryClass::MaintenanceRecovery);
                let fair = c.fair_budget(16);
                assert!(fair <= 100);
                let g = m1.try_reserve(MemoryClass::MaintenanceRecovery, 80);
                let ok = g.is_some();
                drop(g);
                drop(c);
                ok
            });
            let t2 = loom::thread::spawn(move || {
                let c = m2.register_consumer(MemoryClass::MaintenanceRecovery);
                let fair = c.fair_budget(16);
                assert!(fair <= 100);
                let g = m2.try_reserve(MemoryClass::Query, 80);
                let ok = g.is_some();
                drop(g);
                drop(c);
                ok
            });
            let _ = t1.join().unwrap();
            let _ = t2.join().unwrap();

            assert_eq!(mgr.active_consumers(MemoryClass::MaintenanceRecovery), 0);
            assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 0);
            assert_eq!(mgr.used(MemoryClass::Query), 0);
            assert_eq!(mgr.total_used(), 0);
        });
    }

    #[cfg(feature = "std")]
    #[test]
    fn loom_shared_ledger_concurrent_mgr_and_work_slab_cap() {
        loom::model(|| {
            let slab = DEFAULT_SLAB_BYTES as u64;
            let budget = slab + 4096;
            let shares = MemoryShares::from_budget(budget).with_query(slab);
            let mgr = MemoryManager::with_shares(budget, shares);
            let arb = Arc::clone(mgr.arbitrator());

            let m1 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || m1.try_reserve(MemoryClass::Query, 8192));
            let a2 = Arc::clone(&arb);
            let t2 = loom::thread::spawn(move || a2.try_claim_work_slab());

            let g = t1.join().unwrap();
            let ws = t2.join().unwrap();
            assert!(
                !(g.is_some() && ws.is_ok()),
                "Query reservation and WorkSlab both succeeded past shared total_budget"
            );
            assert!(mgr.total_used() <= budget);
            drop(g);
            drop(ws);
            assert_eq!(mgr.used(MemoryClass::Query), 0);
            assert_eq!(mgr.slab_non_cache_used(), 0);
            assert_eq!(mgr.total_used(), 0);
        });
    }
}
