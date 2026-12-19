//! Unified lock-free engine memory accounting with fixed per-component shares (`ADR-0088`).
//!
//! One [`MemoryManager`] per engine partitions `total_budget` into fixed shares ([`MemoryShares`])
//! across all memory classes ([`MemoryClass`]) so no component absorbs another's overage:
//! - [`MemoryClass::Cache`]: evictable read caches (`BlockCache`, `RowCache`) — default 50%.
//! - [`MemoryClass::WriteBuffer`]: LSM active/frozen memtables, `KeyLog`, and backfill sort
//!   buffers — default 25%.
//! - [`MemoryClass::IndexDelta`]: derived index active/frozen deltas (bitmap, JSON bitmap, FTS) —
//!   default 12.5%.
//! - [`MemoryClass::Query`]: SQL query operator buffers, `QueryMemoryPool`, portals, and `COPY` —
//!   default 12.5% (or explicitly overridden via `DatabaseConfig::query_memory_limit`).
//! - [`MemoryClass::ResidentMeta`]: pinned run metadata (until evicted through `Cache`),
//!   `ConflictTable`, and segment directory metadata.
//! - [`MemoryClass::TxnSpill`]: transaction write-set buffers, `IdSpillBuffer`, `RowSpillBuffer`,
//!   and row-lock entries.
//! - [`MemoryClass::MaintenanceRecovery`]: flush/compaction cluster & merge buffers,
//!   `BulkKeySorter`, and WAL recovery segment buffers.
//!
//! All accounting uses lock-free atomics so any layer (including inside `CommitSection`, `Drop`,
//! and `loom`/`shuttle` schedules) can update counters in O(1) without introducing lock ranks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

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
/// The four primary shares (`cache`, `write_buffer`, `index_delta`, `query`) partition
/// `total_budget` cleanly (`50% + 25% + 12.5% + 12.5% = 100%`) so no component shrinks another's
/// share. Auxiliary classes (`resident_meta`, `txn_spill`, `maintenance_recovery`) carry explicit
/// caps for metrics, back-pressure, and bounded reservations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryShares {
    /// Evictable read caches (`BlockCache` + `RowCache`). Default: `total / 2` (50%).
    pub cache: u64,
    /// LSM active/frozen memtables, `KeyLog`, and backfill sort buffers. Default: `total / 4` (25%).
    pub write_buffer: u64,
    /// Active and frozen derived index deltas. Default: `total / 8` (12.5%).
    pub index_delta: u64,
    /// SQL `QueryMemoryPool` share. Default: `total / 8` (12.5%).
    pub query: u64,
    /// Pinned metadata (`ConflictTable`, segment descriptors, non-evictable run metadata).
    /// Default: `total / 8` (12.5%).
    pub resident_meta: u64,
    /// Transaction write-set and spill buffers. Default: `total / 8` (12.5%).
    pub txn_spill: u64,
    /// Transient flush, compaction, and recovery working buffers. Default: `total / 4` (25%).
    pub maintenance_recovery: u64,
}

impl MemoryShares {
    /// Derives default fixed shares from `total_budget` (`u64::MAX` produces unlimited shares).
    #[must_use]
    pub const fn from_budget(total_budget: u64) -> Self {
        if total_budget == u64::MAX {
            return Self::unlimited();
        }
        Self {
            cache: total_budget / 2,
            write_buffer: total_budget / 4,
            index_delta: total_budget / 8,
            query: total_budget / 8,
            resident_meta: total_budget / 8,
            txn_spill: total_budget / 8,
            maintenance_recovery: total_budget / 4,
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

/// Point-in-time snapshot of [`MemoryManager`] shares, usage, and peaks across all classes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// Configured total memory budget in bytes (`u64::MAX` when unlimited).
    pub total_budget: u64,
    /// Fixed byte share cap per [`MemoryClass`].
    pub shares: [u64; MemoryClass::COUNT],
    /// Live accounted bytes per [`MemoryClass`].
    pub used: [u64; MemoryClass::COUNT],
    /// Peak accounted bytes observed per [`MemoryClass`].
    pub peak: [u64; MemoryClass::COUNT],
    /// Peak total accounted bytes across all classes observed simultaneously.
    pub peak_total: u64,
    /// Number of cache-reclaim passes triggered.
    pub reclaims: u64,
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

    /// Sum of live accounted bytes across all classes.
    #[must_use]
    pub fn total_used(&self) -> u64 {
        self.used.iter().copied().fold(0u64, u64::saturating_add)
    }

    /// Sum of live accounted bytes across all non-cache classes.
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
pub type ReclaimHook = Arc<dyn Fn() + Send + Sync>;

/// Engine-wide lock-free memory manager enforcing fixed shares across caches, write buffers,
/// index deltas, query pools, resident metadata, transaction spill buffers, and
/// maintenance/recovery buffers (`ADR-0088`).
pub struct MemoryManager {
    total_budget: u64,
    shares: MemoryShares,
    used: [AtomicU64; MemoryClass::COUNT],
    peak: [AtomicU64; MemoryClass::COUNT],
    peak_total: AtomicU64,
    reclaims: AtomicU64,
    reclaim_hook: OnceLock<ReclaimHook>,
    reclaiming: AtomicBool,
    fail_allocations: AtomicBool,
}

impl std::fmt::Debug for MemoryManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryManager")
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}

struct ReclaimReset<'a>(&'a AtomicBool);

impl Drop for ReclaimReset<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl MemoryManager {
    /// Creates a new manager deriving default fixed [`MemoryShares`] from `total_budget`.
    #[must_use]
    pub fn new(total_budget: u64) -> Arc<Self> {
        Self::with_shares(total_budget, MemoryShares::from_budget(total_budget))
    }

    /// Creates a new manager with explicit fixed per-class [`MemoryShares`].
    #[must_use]
    pub fn with_shares(total_budget: u64, shares: MemoryShares) -> Arc<Self> {
        Arc::new(Self {
            total_budget,
            shares,
            used: std::array::from_fn(|_| AtomicU64::new(0)),
            peak: std::array::from_fn(|_| AtomicU64::new(0)),
            peak_total: AtomicU64::new(0),
            reclaims: AtomicU64::new(0),
            reclaim_hook: OnceLock::new(),
            reclaiming: AtomicBool::new(false),
            fail_allocations: AtomicBool::new(false),
        })
    }

    /// Creates an unbounded manager (`total_budget = u64::MAX`), useful for standalone pools or
    /// tests without an engine budget.
    #[must_use]
    pub fn unlimited() -> Arc<Self> {
        Self::with_shares(u64::MAX, MemoryShares::unlimited())
    }

    /// Configured total memory budget in bytes.
    #[inline]
    #[must_use]
    pub fn total_budget(&self) -> u64 {
        self.total_budget
    }

    /// Fixed per-class byte shares enforced by this manager.
    #[inline]
    #[must_use]
    pub fn shares(&self) -> MemoryShares {
        self.shares
    }

    /// Fixed byte share cap for `class`.
    #[inline]
    #[must_use]
    pub fn share(&self, class: MemoryClass) -> u64 {
        self.shares.for_class(class)
    }

    /// Remaining headroom in `class`'s fixed share (`0` if at or above cap).
    #[inline]
    #[must_use]
    pub fn remaining(&self, class: MemoryClass) -> u64 {
        self.share(class).saturating_sub(self.used(class))
    }

    /// Whether `class` currently exceeds its fixed share cap.
    #[inline]
    #[must_use]
    pub fn is_over_share(&self, class: MemoryClass) -> bool {
        self.used(class) > self.share(class)
    }

    /// Registers the cache-reclamation hook invoked when the cache exceeds its own fixed share.
    /// Subsequent calls are ignored.
    pub fn set_reclaim_hook(&self, hook: ReclaimHook) {
        let _ = self.reclaim_hook.set(hook);
    }

    /// Live accounted bytes in `class`.
    #[inline]
    #[must_use]
    pub fn used(&self, class: MemoryClass) -> u64 {
        self.used[class.index()].load(Ordering::Relaxed)
    }

    /// Live accounted bytes across all classes.
    #[inline]
    #[must_use]
    pub fn total_used(&self) -> u64 {
        self.used
            .iter()
            .fold(0u64, |acc, a| acc.saturating_add(a.load(Ordering::Relaxed)))
    }

    /// Live accounted bytes across all non-cache classes.
    #[inline]
    #[must_use]
    pub fn non_cache_used(&self) -> u64 {
        MemoryClass::ALL
            .iter()
            .filter(|&&c| c != MemoryClass::Cache)
            .fold(0u64, |acc, &c| acc.saturating_add(self.used(c)))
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

    /// Point-in-time snapshot of all class shares, live usage, and peaks.
    #[must_use]
    pub fn snapshot(&self) -> MemorySnapshot {
        MemorySnapshot {
            total_budget: self.total_budget,
            shares: self.shares.as_array(),
            used: std::array::from_fn(|i| self.used[i].load(Ordering::Relaxed)),
            peak: std::array::from_fn(|i| self.peak[i].load(Ordering::Relaxed)),
            peak_total: self.peak_total.load(Ordering::Relaxed),
            reclaims: self.reclaims.load(Ordering::Relaxed),
        }
    }

    /// Target combined capacity for evictable caches (`BlockCache + RowCache`).
    ///
    /// Under fixed shares (`ADR-0088`), evictable caches keep their fixed share
    /// (`max_cache_cap.min(self.shares.cache)`) and are never shrunk by other components' usage.
    #[must_use]
    pub fn cache_target(&self, max_cache_cap: u64, _write_buffer_share: u64) -> u64 {
        if max_cache_cap == 0 {
            return 0;
        }
        max_cache_cap.min(self.shares.cache)
    }

    /// Effective LSM write-buffer threshold.
    ///
    /// Under fixed shares (`ADR-0088`), write buffers keep their fixed share
    /// (`write_buffer_share.min(self.shares.write_buffer)`, floored at `floor.min(write_buffer_share)`
    /// so stalls stay clearable) and are never shrunk by other components' usage.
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

    /// Invokes the registered cache-reclaim hook if present and not already running on another
    /// frame or thread. Safe to call from any thread; re-entrant calls are no-ops.
    pub fn reclaim(&self) {
        let Some(hook) = self.reclaim_hook.get() else {
            return;
        };
        if self
            .reclaiming
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let _reset = ReclaimReset(&self.reclaiming);
        self.reclaims.fetch_add(1, Ordering::Relaxed);
        hook();
    }

    /// Triggers [`Self::reclaim`] only when evictable caches themselves exceed their own fixed
    /// [`MemoryShares::cache`] cap. Usage in other classes never evicts the cache.
    #[inline]
    pub fn reclaim_if_pressured(&self) {
        if self.shares.cache == u64::MAX {
            return;
        }
        if self.used(MemoryClass::Cache) > self.shares.cache {
            self.reclaim();
        }
    }

    /// Atomically adds `bytes` to `class` and updates peak watermarks.
    #[inline]
    pub fn add_bytes(&self, class: MemoryClass, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let after = self.used[class.index()]
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        self.peak[class.index()].fetch_max(after, Ordering::Relaxed);
        let total = self.total_used();
        self.peak_total.fetch_max(total, Ordering::Relaxed);
    }

    /// Atomically subtracts `bytes` from `class` (saturating at 0).
    #[inline]
    pub fn sub_bytes(&self, class: MemoryClass, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let slot = &self.used[class.index()];
        let mut cur = slot.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_sub(bytes);
            match slot.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Reserves `bytes` in `class` unconditionally (for mandatory work buffers such as WAL replay
    /// segments, flush/compaction buffers, or active write-set accounting).
    pub fn reserve_tracked(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> MemoryGuard {
        self.add_bytes(class, bytes);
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
    /// `try_claim_bounded`) to fail as simulated OOM / allocation failure (`ADR-0011`).
    pub fn set_fail_allocations(&self, fail: bool) {
        self.fail_allocations.store(fail, Ordering::Release);
    }

    /// Whether simulated bounded-path allocation failure is currently active.
    #[inline]
    #[must_use]
    pub fn fail_allocations(&self) -> bool {
        self.fail_allocations.load(Ordering::Acquire)
    }

    /// Attempts to reserve `bytes` in `class` within `class`'s fixed share
    /// (`used(class) + bytes <= share(class)`). Returns `None` without charging if `class`'s
    /// share would be exceeded.
    #[must_use]
    pub fn try_reserve(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> Option<MemoryGuard> {
        if bytes > 0 && self.fail_allocations.load(Ordering::Acquire) {
            return None;
        }
        if bytes == 0 || self.share(class) == u64::MAX {
            return Some(self.reserve_tracked(class, bytes));
        }
        if self.try_claim_bounded(class, bytes) {
            return Some(MemoryGuard {
                manager: Arc::clone(self),
                class,
                bytes,
            });
        }
        if class == MemoryClass::Cache {
            self.reclaim();
            if self.try_claim_bounded(class, bytes) {
                return Some(MemoryGuard {
                    manager: Arc::clone(self),
                    class,
                    bytes,
                });
            }
        }
        None
    }

    /// Reserves `bytes` in `class` against `class`'s fixed share, failing with
    /// [`Error::MemoryBudgetExceeded`] if `used(class) + bytes > share(class)`.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` when `used(class) + bytes > share(class)`.
    pub fn reserve_hard(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> Result<MemoryGuard> {
        if let Some(guard) = self.try_reserve(class, bytes) {
            return Ok(guard);
        }
        let used = usize::try_from(self.used(class).saturating_add(bytes)).unwrap_or(usize::MAX);
        let budget = usize::try_from(self.share(class)).unwrap_or(usize::MAX);
        Err(Error::MemoryBudgetExceeded { used, budget })
    }

    /// Atomically claims `bytes` in `class` iff `used(class) + bytes <= share(class)`.
    /// Enforces `class`'s own fixed share via CAS without touching or shrinking any other class.
    pub fn try_claim_bounded(&self, class: MemoryClass, bytes: u64) -> bool {
        if bytes == 0 {
            return true;
        }
        if self.fail_allocations.load(Ordering::Acquire) {
            return false;
        }
        let cap = self.share(class);
        if cap == u64::MAX {
            self.add_bytes(class, bytes);
            return true;
        }
        let slot = &self.used[class.index()];
        let mut cur = slot.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(bytes) else {
                return false;
            };
            if next > cap {
                return false;
            }
            match slot.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => {
                    self.peak[class.index()].fetch_max(next, Ordering::Relaxed);
                    let total = self.total_used();
                    self.peak_total.fetch_max(total, Ordering::Relaxed);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Creates a live gauge slot within `class` (initially 0 bytes) that updates the manager by
    /// atomic delta on every [`MemorySlot::set`] and subtracts its remaining balance on drop.
    #[must_use]
    pub fn slot(self: &Arc<Self>, class: MemoryClass) -> MemorySlot {
        MemorySlot {
            manager: Arc::clone(self),
            class,
            current: AtomicU64::new(0),
        }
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

    /// Grows this reservation unconditionally by `delta` bytes.
    pub fn grow_tracked(&mut self, delta: u64) {
        if delta == 0 {
            return;
        }
        self.manager.add_bytes(self.class, delta);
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
    pub fn resize_tracked(&mut self, new_bytes: u64) {
        if new_bytes > self.bytes {
            self.grow_tracked(new_bytes - self.bytes);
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
    current: AtomicU64,
}

impl MemorySlot {
    /// Atomically replaces the slot's recorded byte count with `new_bytes`, updating the owning
    /// [`MemoryManager`] by the exact delta.
    #[inline]
    pub fn set(&self, new_bytes: u64) {
        let prev = self.current.swap(new_bytes, Ordering::Relaxed);
        if new_bytes > prev {
            self.manager.add_bytes(self.class, new_bytes - prev);
        } else if prev > new_bytes {
            self.manager.sub_bytes(self.class, prev - new_bytes);
        }
    }

    /// Current value recorded in this slot.
    #[inline]
    #[must_use]
    pub fn get(&self) -> u64 {
        self.current.load(Ordering::Relaxed)
    }
}

impl Drop for MemorySlot {
    fn drop(&mut self) {
        let prev = self.current.swap(0, Ordering::Relaxed);
        if prev > 0 {
            self.manager.sub_bytes(self.class, prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn guard_tracks_class_and_releases_on_drop() {
        let mgr = MemoryManager::new(1024);
        {
            let mut g = mgr.reserve_tracked(MemoryClass::TxnSpill, 200);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 200);
            g.grow_tracked(150);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 350);
            g.shrink(100);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 250);
            g.resize_tracked(400);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 400);
            g.resize_tracked(100);
            assert_eq!(mgr.used(MemoryClass::TxnSpill), 100);
        }
        assert_eq!(mgr.used(MemoryClass::TxnSpill), 0);
        assert_eq!(mgr.snapshot().peak(MemoryClass::TxnSpill), 400);
    }

    #[test]
    fn slots_aggregate_multiple_sub_consumers_without_drift() {
        let mgr = MemoryManager::new(4096);
        let meta = mgr.slot(MemoryClass::ResidentMeta);
        let conflict = mgr.slot(MemoryClass::ResidentMeta);
        meta.set(300);
        conflict.set(500);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 800);
        meta.set(100);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 600);
        drop(conflict);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 100);
        drop(meta);
        assert_eq!(mgr.used(MemoryClass::ResidentMeta), 0);
    }

    #[test]
    fn fixed_shares_never_shrink_cache_or_write_buffer() {
        let mgr = MemoryManager::new(1024);
        assert_eq!(mgr.share(MemoryClass::Cache), 512);
        assert_eq!(mgr.share(MemoryClass::WriteBuffer), 256);
        assert_eq!(mgr.share(MemoryClass::IndexDelta), 128);
        assert_eq!(mgr.share(MemoryClass::Query), 128);
        assert_eq!(mgr.share(MemoryClass::ResidentMeta), 128);

        let cache = mgr.slot(MemoryClass::Cache);
        cache.set(512);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        mgr.set_reclaim_hook(Arc::new(move || {
            calls_hook.fetch_add(1, Ordering::Relaxed);
        }));

        // Heavy pressure in MaintenanceRecovery, ResidentMeta, and IndexDelta must NOT shrink
        // Cache or WriteBuffer and must NOT trigger cache reclamation.
        let _g1 = mgr.reserve_tracked(MemoryClass::MaintenanceRecovery, 400);
        let _g2 = mgr.reserve_tracked(MemoryClass::ResidentMeta, 800);
        let _g3 = mgr.reserve_tracked(MemoryClass::IndexDelta, 200);
        assert_eq!(mgr.cache_target(512, 256), 512);
        assert_eq!(mgr.effective_write_buffer(512, 256, 64), 256);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(mgr.is_over_share(MemoryClass::ResidentMeta));
        assert!(mgr.is_over_share(MemoryClass::IndexDelta));
        assert!(!mgr.is_over_share(MemoryClass::Cache));

        // Cache exceeding its own share still triggers reclamation.
        let _g4 = mgr.reserve_tracked(MemoryClass::Cache, 64);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn hard_reserve_enforces_each_class_share_independently() {
        let shares = MemoryShares::from_budget(4000).with_query(500);
        let mgr = MemoryManager::with_shares(4000, shares);

        // Filling WriteBuffer and ResidentMeta does not steal Query's fixed 500-byte share.
        let _wb = mgr.reserve_tracked(MemoryClass::WriteBuffer, 1000);
        let _meta = mgr.reserve_tracked(MemoryClass::ResidentMeta, 2000);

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
        assert_eq!(mgr.snapshot().share(MemoryClass::Query), 500);
    }

    #[test]
    fn reclaim_is_non_reentrant() {
        let mgr = MemoryManager::new(1024);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let mgr2 = Arc::clone(&mgr);
        mgr.set_reclaim_hook(Arc::new(move || {
            calls2.fetch_add(1, Ordering::Relaxed);
            mgr2.reclaim();
        }));
        mgr.reclaim();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
