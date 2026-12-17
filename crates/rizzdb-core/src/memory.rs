//! Unified lock-free engine memory accounting and cache-pressure coordination.
//!
//! One [`MemoryManager`] per engine tracks all six memory classes ([`MemoryClass`]) against a
//! single configured total byte budget:
//! - [`MemoryClass::Cache`]: evictable read caches (`BlockCache`, `RowCache`).
//! - [`MemoryClass::WriteBuffer`]: LSM active/frozen memtables, `KeyLog`, and backfill sort buffers.
//! - [`MemoryClass::ResidentMeta`]: pinned run metadata (Bloom filters, indexes), `ConflictTable`,
//!   and attached bitmap/FTS/JSON index representations.
//! - [`MemoryClass::TxnSpill`]: transaction write-set buffers, `IdSpillBuffer`, `RowSpillBuffer`,
//!   and row-lock table entries.
//! - [`MemoryClass::Query`]: SQL query operator buffers, `QueryMemoryPool`, portals, and `COPY`.
//! - [`MemoryClass::MaintenanceRecovery`]: flush/compaction cluster & merge buffers,
//!   `BulkKeySorter`, and WAL recovery segment buffers.
//!
//! All accounting uses lock-free atomics so any layer (including inside `CommitSection`, `Drop`,
//! and `loom`/`shuttle` schedules) can update counters in O(1) without introducing lock ranks.
//! Cache reclamation runs exclusively through the optional reclaim hook registered by the engine,
//! which guards against running inside `CommitSection`.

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
    /// Pinned run metadata (Bloom filters, block indexes), `ConflictTable`, and attached
    /// bitmap/FTS/JSON index representations.
    ResidentMeta = 2,
    /// Transaction write-set buffers, `IdSpillBuffer`, `RowSpillBuffer`, spill merge buffers,
    /// and row-lock entries.
    TxnSpill = 3,
    /// SQL query operator buffers, `QueryMemoryPool` statements, portals, and `COPY` buffers.
    Query = 4,
    /// Background maintenance and recovery buffers (`FlushJob`, `Compaction`, `BulkKeySorter`,
    /// WAL replay segments).
    MaintenanceRecovery = 5,
}

impl MemoryClass {
    /// Number of distinct [`MemoryClass`] variants.
    pub const COUNT: usize = 6;

    /// All memory classes in discriminant order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Cache,
        Self::WriteBuffer,
        Self::ResidentMeta,
        Self::TxnSpill,
        Self::Query,
        Self::MaintenanceRecovery,
    ];

    /// Stable lowercase identifier for metrics and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cache => "cache",
            Self::WriteBuffer => "write_buffer",
            Self::ResidentMeta => "resident_meta",
            Self::TxnSpill => "txn_spill",
            Self::Query => "query",
            Self::MaintenanceRecovery => "maintenance_recovery",
        }
    }

    #[inline]
    const fn index(self) -> usize {
        self as usize
    }
}

/// Point-in-time snapshot of [`MemoryManager`] usage and peaks across all classes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// Configured total memory budget in bytes (`u64::MAX` when unlimited).
    pub total_budget: u64,
    /// Live accounted bytes per [`MemoryClass`].
    pub used: [u64; MemoryClass::COUNT],
    /// Peak accounted bytes observed per [`MemoryClass`].
    pub peak: [u64; MemoryClass::COUNT],
    /// Peak total accounted bytes across all classes observed simultaneously.
    pub peak_total: u64,
    /// Number of cache-reclaim passes triggered by memory pressure.
    pub reclaims: u64,
}

impl MemorySnapshot {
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

    /// Sum of non-cache, non-write-buffer classes (`ResidentMeta + TxnSpill + Query +
    /// MaintenanceRecovery`) that compete directly with evictable caches.
    #[must_use]
    pub fn pressure_used(&self) -> u64 {
        self.used(MemoryClass::ResidentMeta)
            .saturating_add(self.used(MemoryClass::TxnSpill))
            .saturating_add(self.used(MemoryClass::Query))
            .saturating_add(self.used(MemoryClass::MaintenanceRecovery))
    }
}

/// Callback invoked outside `CommitSection` to shrink evictable caches when memory pressure rises.
pub type ReclaimHook = Arc<dyn Fn() + Send + Sync>;

/// Engine-wide lock-free memory manager unifying caches, write buffers, resident metadata,
/// transaction spill buffers, query pools, and maintenance/recovery buffers under one budget.
pub struct MemoryManager {
    total_budget: u64,
    used: [AtomicU64; MemoryClass::COUNT],
    peak: [AtomicU64; MemoryClass::COUNT],
    peak_total: AtomicU64,
    reclaims: AtomicU64,
    reclaim_hook: OnceLock<ReclaimHook>,
    reclaiming: AtomicBool,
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
    /// Creates a new manager enforcing `total_budget` bytes across all [`MemoryClass`]es.
    #[must_use]
    pub fn new(total_budget: u64) -> Arc<Self> {
        Arc::new(Self {
            total_budget,
            used: std::array::from_fn(|_| AtomicU64::new(0)),
            peak: std::array::from_fn(|_| AtomicU64::new(0)),
            peak_total: AtomicU64::new(0),
            reclaims: AtomicU64::new(0),
            reclaim_hook: OnceLock::new(),
            reclaiming: AtomicBool::new(false),
        })
    }

    /// Creates an unbounded manager (`total_budget = u64::MAX`), useful for standalone pools or
    /// tests without an engine budget.
    #[must_use]
    pub fn unlimited() -> Arc<Self> {
        Self::new(u64::MAX)
    }

    /// Configured total memory budget in bytes.
    #[inline]
    #[must_use]
    pub fn total_budget(&self) -> u64 {
        self.total_budget
    }

    /// Registers the cache-reclamation hook invoked when non-cache usage puts pressure on
    /// evictable caches. Subsequent calls are ignored.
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

    /// Live accounted bytes of non-cache, non-write-buffer classes (`ResidentMeta + TxnSpill +
    /// Query + MaintenanceRecovery`).
    #[inline]
    #[must_use]
    pub fn pressure_used(&self) -> u64 {
        self.used(MemoryClass::ResidentMeta)
            .saturating_add(self.used(MemoryClass::TxnSpill))
            .saturating_add(self.used(MemoryClass::Query))
            .saturating_add(self.used(MemoryClass::MaintenanceRecovery))
    }

    /// Point-in-time snapshot of all class counters and peaks.
    #[must_use]
    pub fn snapshot(&self) -> MemorySnapshot {
        MemorySnapshot {
            total_budget: self.total_budget,
            used: std::array::from_fn(|i| self.used[i].load(Ordering::Relaxed)),
            peak: std::array::from_fn(|i| self.peak[i].load(Ordering::Relaxed)),
            peak_total: self.peak_total.load(Ordering::Relaxed),
            reclaims: self.reclaims.load(Ordering::Relaxed),
        }
    }

    /// Target combined capacity for evictable caches (`BlockCache + RowCache`) given their
    /// configured ceiling `max_cache_cap` and the write-buffer reservation `write_buffer_share`.
    ///
    /// Non-write-buffer pressure (`ResidentMeta + TxnSpill + Query + MaintenanceRecovery`) has a
    /// base share of `total_budget - max_cache_cap - write_buffer_share`; any excess above that
    /// base share shrinks `cache_target` byte-for-byte, and total `non_cache_used + cache_target`
    /// is additionally capped at `total_budget`.
    #[must_use]
    pub fn cache_target(&self, max_cache_cap: u64, write_buffer_share: u64) -> u64 {
        if max_cache_cap == 0 {
            return 0;
        }
        if self.total_budget == u64::MAX {
            return max_cache_cap;
        }
        let base_non_cache = self
            .total_budget
            .saturating_sub(max_cache_cap)
            .saturating_sub(write_buffer_share);
        let pressure_overage = self.pressure_used().saturating_sub(base_non_cache);
        let from_pressure = max_cache_cap.saturating_sub(pressure_overage);
        let from_total = self.total_budget.saturating_sub(self.non_cache_used());
        from_pressure.min(from_total)
    }

    /// Effective LSM write-buffer threshold after subtracting any non-cache pressure that spilled
    /// past both its base share and `max_cache_cap`, floored at `floor.min(write_buffer_share)` so
    /// a write-buffer stall remains clearable by flushing non-empty memtables.
    #[must_use]
    pub fn effective_write_buffer(
        &self,
        max_cache_cap: u64,
        write_buffer_share: u64,
        floor: u64,
    ) -> u64 {
        if self.total_budget == u64::MAX {
            return write_buffer_share;
        }
        let base_non_cache = self
            .total_budget
            .saturating_sub(max_cache_cap)
            .saturating_sub(write_buffer_share);
        let pressure_overage = self.pressure_used().saturating_sub(base_non_cache);
        let spill = pressure_overage.saturating_sub(max_cache_cap);
        write_buffer_share
            .saturating_sub(spill)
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

    /// Triggers [`Self::reclaim`] if live evictable caches exceed remaining budget headroom or
    /// non-cache pressure exceeds one quarter of `total_budget`.
    #[inline]
    pub fn reclaim_if_pressured(&self) {
        if self.total_budget == u64::MAX {
            return;
        }
        let cache = self.used(MemoryClass::Cache);
        if cache == 0 {
            return;
        }
        let non_cache = self.non_cache_used();
        if non_cache.saturating_add(cache) > self.total_budget
            || self.pressure_used() > self.total_budget / 4
        {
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
    /// segments, flush/compaction buffers, or active write-set accounting), immediately triggering
    /// cache reclamation if the reservation creates pressure.
    pub fn reserve_tracked(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> MemoryGuard {
        self.add_bytes(class, bytes);
        if class != MemoryClass::Cache {
            self.reclaim_if_pressured();
        }
        MemoryGuard {
            manager: Arc::clone(self),
            class,
            bytes,
        }
    }

    /// Attempts to reserve `bytes` in `class` without exceeding `total_budget` across non-cache
    /// classes, shrinking evictable caches first if needed. Returns `None` without charging if
    /// `non_cache_used + bytes > total_budget`.
    #[must_use]
    pub fn try_reserve(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> Option<MemoryGuard> {
        if bytes == 0 || self.total_budget == u64::MAX {
            return Some(self.reserve_tracked(class, bytes));
        }
        if self.try_claim_bounded(class, bytes) {
            return Some(MemoryGuard {
                manager: Arc::clone(self),
                class,
                bytes,
            });
        }
        self.reclaim();
        if self.try_claim_bounded(class, bytes) {
            return Some(MemoryGuard {
                manager: Arc::clone(self),
                class,
                bytes,
            });
        }
        None
    }

    /// Reserves `bytes` in `class` against `total_budget`, reclaiming evictable caches first and
    /// failing with [`Error::MemoryBudgetExceeded`] if non-cache usage would still exceed
    /// `total_budget`.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` when `non_cache_used + bytes > total_budget`.
    pub fn reserve_hard(self: &Arc<Self>, class: MemoryClass, bytes: u64) -> Result<MemoryGuard> {
        if let Some(guard) = self.try_reserve(class, bytes) {
            return Ok(guard);
        }
        let used =
            usize::try_from(self.non_cache_used().saturating_add(bytes)).unwrap_or(usize::MAX);
        let budget = usize::try_from(self.total_budget).unwrap_or(usize::MAX);
        Err(Error::MemoryBudgetExceeded { used, budget })
    }

    /// Claims `bytes` in `class` if `non_cache_used + bytes <= total_budget` (best-effort atomic
    /// check; rolls back on overshoot).
    pub fn try_claim_bounded(&self, class: MemoryClass, bytes: u64) -> bool {
        if bytes == 0 {
            return true;
        }
        if self.total_budget == u64::MAX {
            self.add_bytes(class, bytes);
            return true;
        }
        if self.non_cache_used().saturating_add(bytes) > self.total_budget {
            return false;
        }
        self.add_bytes(class, bytes);
        if class != MemoryClass::Cache && self.non_cache_used() > self.total_budget {
            self.sub_bytes(class, bytes);
            return false;
        }
        if class != MemoryClass::Cache {
            self.reclaim_if_pressured();
        }
        true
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

    /// Grows this reservation unconditionally by `delta` bytes and triggers cache reclamation if
    /// pressured.
    pub fn grow_tracked(&mut self, delta: u64) {
        if delta == 0 {
            return;
        }
        self.manager.add_bytes(self.class, delta);
        self.bytes = self.bytes.saturating_add(delta);
        if self.class != MemoryClass::Cache {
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
/// `BlockCache`, `RowCache`, `ConflictTable`, `metadata_bytes`, or `memtable_bytes`).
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
    fn pressure_shrinks_cache_target_and_triggers_reclaim() {
        let mgr = MemoryManager::new(1024);
        let cache = mgr.slot(MemoryClass::Cache);
        cache.set(512);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        let mgr_hook = Arc::clone(&mgr);
        mgr.set_reclaim_hook(Arc::new(move || {
            calls_hook.fetch_add(1, Ordering::Relaxed);
            // Simulate cache eviction to the new target.
            let _ = mgr_hook.cache_target(512, 256);
        }));

        // Base non-cache share is 256; pushing pressure to 400 yields overage 144 -> cache_target 368.
        let _g = mgr.reserve_tracked(MemoryClass::MaintenanceRecovery, 400);
        assert_eq!(mgr.cache_target(512, 256), 368);
        assert_eq!(mgr.effective_write_buffer(512, 256, 64), 256);
        assert!(calls.load(Ordering::Relaxed) >= 1);

        // Pushing pressure past base + max_cache (256 + 512 = 768) spills into write buffer.
        let _g2 = mgr.reserve_tracked(MemoryClass::ResidentMeta, 420);
        assert_eq!(mgr.cache_target(512, 256), 0);
        assert_eq!(mgr.effective_write_buffer(512, 256, 64), 256 - (820 - 768));
    }

    #[test]
    fn hard_reserve_enforces_total_budget() {
        let mgr = MemoryManager::new(500);
        let g1 = mgr.reserve_hard(MemoryClass::Query, 300).unwrap();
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
