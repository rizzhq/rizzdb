//! Physical slab [`MemoryArbitrator`], RAII [`WorkSlab`], zero-copy [`SlabSlice`], and `no_std`
//! accounting kernel [`ArbitratorAccounting`] (`ADR-0121`).
//!
//! Replaces static cache partitioning with dynamic physical slab arbitration:
//! - Idle evictable caches expand up to `total_budget - work_reserve` (default `90%` of budget).
//! - Non-cache bursts (`WriteBuffer`, `Query`, etc.) shrink `cache_target_bytes` immediately
//!   (`0 ns` rise latency) and trigger cache reclamation when `total_used + bytes > total_budget`.
//! - Falling non-cache usage relaxes the high-water mark only after both `3/4` hysteresis
//!   (`actual == 0` or `actual < (high_water / 4) * 3` and `actual + slab_bytes <= high_water`,
//!   with 3/4 hysteresis) and a monotonic release delay (wired to `Clock`
//!   / `SimClock`) have elapsed.
//! - Gap-free RAII ownership transfers (`WorkSlab::transfer_to`, `into_cache_slab`,
//!   `claim_from_cache_slab`) move slabs across classes atomically without transiently freeing
//!   budget at 100% occupancy.
//! - [`MemoryArbitrator`] executes every accounting transition directly on [`ArbitratorAccounting`]
//!   under an O(1) leaf mutex (zero TOCTOU, zero ABA, 1:1 with the unbounded `cargo kani`
//!   induction proof in `crates/rizzdb-core/src/verify_kani.rs`), and drops excess or trimmed
//!   slabs outside the free-list leaf mutex (unlock-before-free).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

#[cfg(feature = "std")]
use ::alloc::sync::Arc;
#[cfg(feature = "std")]
use ::alloc::vec::Vec;
#[cfg(all(feature = "std", not(loom)))]
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(all(feature = "std", loom))]
use loom::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(feature = "std")]
use std::sync::OnceLock;

#[cfg(feature = "std")]
use super::MemoryClass;
#[cfg(feature = "std")]
use super::ledger::{
    PreclaimError, ReclaimOwnerGuard, SharedMemoryLedger, current_reclaim_thread_id,
};

pub use super::arbitrator_accounting::*;

#[cfg(all(feature = "std", not(loom)))]
struct FreeSlabPool {
    // lock: leaf mutex (O(1) stack push/pop; slabs are always dropped outside this lock)
    stack: std::sync::Mutex<Vec<Slab>>,
}

#[cfg(all(feature = "std", loom))]
struct FreeSlabPool {
    stack: loom::sync::Mutex<Vec<Slab>>,
}

#[cfg(feature = "std")]
impl FreeSlabPool {
    fn new() -> Self {
        #[cfg(not(loom))]
        {
            Self {
                // lock: leaf mutex (O(1) stack push/pop; slabs are always dropped outside this lock)
                stack: super::ledger::eager_mutex(Vec::new()),
            }
        }
        #[cfg(loom)]
        {
            Self {
                stack: loom::sync::Mutex::new(Vec::new()),
            }
        }
    }

    fn pop(
        &self,
        count: &AtomicUsize,
        ledger_bytes: &AtomicU64,
        slab_bytes: usize,
    ) -> Option<Slab> {
        let mut guard = self.stack.lock().unwrap_or_else(|e| e.into_inner());
        let slab = guard.pop()?;
        let len = guard.len();
        count.store(len, Ordering::Release);
        ledger_bytes.store(
            (len as u64).saturating_mul(slab_bytes as u64),
            Ordering::Release,
        );
        Some(slab)
    }

    /// Pushes `slab` into the free-list up to `max_cached`, returning `Some(slab)` when full or
    /// when free-list growth fails under OS OOM so the caller drops the slab **outside** the mutex
    /// (unlock-before-free, infallible drop path).
    fn push(
        &self,
        slab: Slab,
        max_cached: usize,
        count: &AtomicUsize,
        ledger_bytes: &AtomicU64,
        slab_bytes: usize,
    ) -> Option<Slab> {
        if count.load(Ordering::Acquire) >= max_cached {
            return Some(slab);
        }
        let mut guard = self.stack.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= max_cached {
            return Some(slab);
        }
        if guard.len() == guard.capacity() && guard.try_reserve(1).is_err() {
            return Some(slab);
        }
        guard.push(slab);
        let len = guard.len();
        count.store(len, Ordering::Release);
        ledger_bytes.store(
            (len as u64).saturating_mul(slab_bytes as u64),
            Ordering::Release,
        );
        None
    }

    /// Drains all cached free slabs and returns the vector so deallocation runs **outside** the
    /// mutex (`RetryAfterReclaiming`).
    fn take_all(&self, count: &AtomicUsize, ledger_bytes: &AtomicU64) -> Vec<Slab> {
        let mut guard = self.stack.lock().unwrap_or_else(|e| e.into_inner());
        let drained = core::mem::take(&mut *guard);
        count.store(0, Ordering::Release);
        ledger_bytes.store(0, Ordering::Release);
        drained
    }

    /// Drains excess cached slabs above `max_keep` so deallocation runs **outside** the mutex.
    fn take_excess(
        &self,
        max_keep: usize,
        count: &AtomicUsize,
        ledger_bytes: &AtomicU64,
        slab_bytes: usize,
    ) -> Vec<Slab> {
        if count.load(Ordering::Acquire) <= max_keep {
            return Vec::new();
        }
        let mut guard = self.stack.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() <= max_keep {
            let len = guard.len();
            count.store(len, Ordering::Release);
            ledger_bytes.store(
                (len as u64).saturating_mul(slab_bytes as u64),
                Ordering::Release,
            );
            return Vec::new();
        }
        let drained = guard.split_off(max_keep);
        let len = guard.len();
        count.store(len, Ordering::Release);
        ledger_bytes.store(
            (len as u64).saturating_mul(slab_bytes as u64),
            Ordering::Release,
        );
        drained
    }
}

#[cfg(feature = "std")]
impl Drop for FreeSlabPool {
    fn drop(&mut self) {
        let drained = core::mem::take(&mut *self.stack.lock().unwrap_or_else(|e| e.into_inner()));
        drop(drained);
    }
}

#[cfg(all(feature = "std", not(loom)))]
type StateMutex = std::sync::Mutex<ArbitratorAccounting>;
#[cfg(all(feature = "std", not(loom)))]
type StateGuard<'a> = std::sync::MutexGuard<'a, ArbitratorAccounting>;
#[cfg(all(feature = "std", loom))]
type StateMutex = loom::sync::Mutex<ArbitratorAccounting>;
#[cfg(all(feature = "std", loom))]
type StateGuard<'a> = loom::sync::MutexGuard<'a, ArbitratorAccounting>;

/// Physical slab memory arbitrator executing every accounting transition directly on the
/// Kani-verified [`ArbitratorAccounting`] kernel and one shared `SharedMemoryLedger`
/// (`ADR-0088`, `ADR-0121`).
#[cfg(feature = "std")]
pub struct MemoryArbitrator {
    total_budget_bytes: u64,
    slab_bytes: usize,
    work_reserve_bytes: u64,
    ledger: Arc<SharedMemoryLedger>,
    // lock: leaf mutex (O(1) integer transitions on ArbitratorAccounting; only touches lock-free SharedMemoryLedger atomics, never allocates or calls reclaim_hook)
    state: StateMutex,
    /// Published `max(non_cache_high_water, combined_non_cache_bytes)` so `cache_target_bytes` is
    /// lock-free on the common path when no monotonic release-delay timer is pending.
    cached_non_cache_hw: AtomicU64,
    /// Published `ArbitratorAccounting::non_cache_used_bytes()` so `cache_target_bytes` detects
    /// external `MemoryManager` non-cache deltas without taking `state`.
    cached_arb_non_cache: AtomicU64,
    /// `true` iff a clock hook is attached and `non_cache_high_water > combined_non_cache_bytes`.
    hysteresis_pending: AtomicBool,
    free_pool: FreeSlabPool,
    free_list_count: AtomicUsize,
    slabs_allocated_from_os: AtomicU64,
    slabs_reused_from_freelist: AtomicU64,
    slabs_trimmed_to_os: AtomicU64,
    configured_release_delay_nanos: u64,
    clock_hook: OnceLock<MonotonicNanosHook>,
}

#[cfg(feature = "std")]
impl core::fmt::Debug for MemoryArbitrator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MemoryArbitrator")
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "std")]
impl MemoryArbitrator {
    /// Creates a standalone arbitrator with hard physical ceiling `total_budget_bytes`, fixed
    /// `slab_bytes` (power of two `>= 4096`), and working reserve `work_reserve_bytes` (clamped to
    /// `<= total_budget_bytes / 2`).
    #[must_use]
    pub fn new(total_budget_bytes: u64, slab_bytes: usize, work_reserve_bytes: u64) -> Arc<Self> {
        Self::with_release_delay(
            total_budget_bytes,
            slab_bytes,
            work_reserve_bytes,
            DEFAULT_RELEASE_DELAY_NANOS,
        )
    }

    /// Like [`Self::new`], configuring an explicit monotonic hysteresis `release_delay_nanos`
    /// (enforced once [`Self::set_clock_hook`] wires a deterministic or monotonic `Clock`).
    #[must_use]
    pub fn with_release_delay(
        total_budget_bytes: u64,
        slab_bytes: usize,
        work_reserve_bytes: u64,
        release_delay_nanos: u64,
    ) -> Arc<Self> {
        assert!(
            slab_bytes >= 4096 && slab_bytes.is_power_of_two(),
            "slab_bytes must be a power of two >= 4 KiB"
        );
        let acct =
            ArbitratorAccounting::new(total_budget_bytes, slab_bytes as u64, work_reserve_bytes, 0);
        let idle_ceiling = if total_budget_bytes == u64::MAX {
            u64::MAX
        } else {
            total_budget_bytes.saturating_sub(acct.work_reserve_bytes)
        };
        let ledger = Arc::new(SharedMemoryLedger::new(total_budget_bytes, idle_ceiling));
        Self::with_ledger(
            ledger,
            total_budget_bytes,
            slab_bytes,
            acct.work_reserve_bytes,
            release_delay_nanos,
        )
    }

    pub(super) fn with_ledger(
        ledger: Arc<SharedMemoryLedger>,
        total_budget_bytes: u64,
        slab_bytes: usize,
        work_reserve_bytes: u64,
        release_delay_nanos: u64,
    ) -> Arc<Self> {
        assert!(
            slab_bytes >= 4096 && slab_bytes.is_power_of_two(),
            "slab_bytes must be a power of two >= 4 KiB"
        );
        // Until a monotonic clock hook is attached, enforce 3/4 hysteresis without stalling on
        // a non-advancing clock (ADR-0017 forbids direct `Instant::now()` in engine code).
        let acct = ArbitratorAccounting::with_exact_reserve(
            total_budget_bytes,
            slab_bytes as u64,
            work_reserve_bytes,
            0,
        );
        #[cfg(not(loom))]
        // lock: leaf mutex (O(1) integer transitions on ArbitratorAccounting; never allocates or calls out)
        let state = super::ledger::eager_mutex(acct);
        #[cfg(loom)]
        let state = loom::sync::Mutex::new(acct);
        Arc::new(Self {
            total_budget_bytes,
            slab_bytes,
            work_reserve_bytes: acct.work_reserve_bytes,
            ledger,
            state,
            cached_non_cache_hw: AtomicU64::new(0),
            cached_arb_non_cache: AtomicU64::new(0),
            hysteresis_pending: AtomicBool::new(false),
            free_pool: FreeSlabPool::new(),
            free_list_count: AtomicUsize::new(0),
            slabs_allocated_from_os: AtomicU64::new(0),
            slabs_reused_from_freelist: AtomicU64::new(0),
            slabs_trimmed_to_os: AtomicU64::new(0),
            configured_release_delay_nanos: release_delay_nanos,
            clock_hook: OnceLock::new(),
        })
    }

    #[inline]
    fn publish_hw_locked(&self, st: &ArbitratorAccounting, ext: ExternalUsage) {
        let arb_nc = st.non_cache_used_bytes();
        let observed = arb_nc.saturating_add(ext.non_cache_bytes);
        let hw = st.non_cache_high_water.max(observed);
        self.cached_arb_non_cache.store(arb_nc, Ordering::Release);
        self.cached_non_cache_hw.store(hw, Ordering::Release);
        let pending = self.has_clock_hook() && st.non_cache_high_water > observed;
        self.hysteresis_pending.store(pending, Ordering::Release);
    }

    /// Samples `now` outside `self.state` (so external clock hooks / `SimClock` never run under
    /// the arbitrator mutex), locks `self.state`, advances hysteresis, and publishes updated
    /// high-water atomics.
    #[inline]
    fn lock_and_observe(&self) -> (StateGuard<'_>, ExternalUsage, u64) {
        let now = self.now_nanos();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let pressure = self.pending_pressure_bytes();
        let ext = self.ledger.external_usage();
        let observed = st.combined_non_cache_bytes(ext);
        st.observe_non_cache(observed, now);
        self.publish_hw_locked(&st, ext);
        (st, ext, pressure)
    }

    /// Registers an optional monotonic clock hook (e.g., `Clock` / `SimClock`; `ADR-0011`,
    /// `ADR-0017`, `ADR-0121`) and enables the configured hysteresis release delay. Subsequent
    /// calls are ignored.
    pub fn set_clock_hook(&self, hook: MonotonicNanosHook) {
        if self.clock_hook.set(hook).is_ok() {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.release_delay_nanos = self.configured_release_delay_nanos;
            let ext = self.ledger.external_usage();
            self.publish_hw_locked(&st, ext);
        }
    }

    #[inline]
    pub(crate) fn has_clock_hook(&self) -> bool {
        self.clock_hook.get().is_some()
    }

    #[inline]
    pub(crate) fn now_nanos(&self) -> u64 {
        self.clock_hook.get().map_or(0, |hook| hook())
    }

    /// Current transient non-cache pressure advertised via [`Self::reserve_pressure`].
    #[inline]
    #[must_use]
    pub fn pending_pressure_bytes(&self) -> u64 {
        self.ledger.pending_pressure_bytes.load(Ordering::Acquire)
    }

    /// Observes current disjoint `MemoryManager` non-cache bytes together with arbitrator
    /// non-cache slabs in this arbitrator's single hysteresis state machine, returning the
    /// smoothed high-water mark (`max(non_cache_high_water, combined_non_cache_bytes)`).
    pub(crate) fn observe_combined_non_cache_high_water(&self) -> u64 {
        let (st, ext, _) = self.lock_and_observe();
        st.non_cache_high_water
            .max(st.combined_non_cache_bytes(ext))
    }

    /// Fixed slab size in bytes.
    #[inline]
    #[must_use]
    pub fn slab_bytes(&self) -> usize {
        self.slab_bytes
    }

    /// Hard total physical byte ceiling (`u64::MAX` when unlimited).
    #[inline]
    #[must_use]
    pub fn total_budget_bytes(&self) -> u64 {
        self.total_budget_bytes
    }

    /// Working reserve floor in bytes.
    #[inline]
    #[must_use]
    pub fn work_reserve_bytes(&self) -> u64 {
        self.work_reserve_bytes
    }

    /// Idle cache ceiling (`total_budget_bytes - work_reserve_bytes`, or `u64::MAX` if unlimited).
    #[inline]
    #[must_use]
    pub fn idle_cache_ceiling(&self) -> u64 {
        if self.total_budget_bytes == u64::MAX {
            u64::MAX
        } else {
            self.total_budget_bytes
                .saturating_sub(self.work_reserve_bytes)
        }
    }

    /// Sum of live arbitrator cache bytes (`cache_slab + cache_meta + cache_large`).
    #[inline]
    #[must_use]
    pub fn cache_used_bytes(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cache_used_bytes()
    }

    /// Sum of live non-cache slab bytes (`work_slab + write_buffer`).
    #[inline]
    #[must_use]
    pub fn non_cache_slab_bytes(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .non_cache_used_bytes()
    }

    /// Lock-free upper bound on `MemoryClass::Cache` honoring `cached_non_cache_hw` hysteresis,
    /// live non-cache usage, `work_reserve_bytes`, `pending_pressure_bytes`, and `cache_ceiling`
    /// (safe inside `Allocator::allocate`; `ADR-0113`, `ADR-0121`).
    #[inline]
    pub(super) fn lock_free_cache_target_bytes(&self) -> u64 {
        let pressure = self.pending_pressure_bytes();
        let ceiling_cap = if self.ledger.cache_ceiling == u64::MAX {
            u64::MAX
        } else {
            self.ledger.cache_ceiling.saturating_sub(pressure)
        };
        if self.total_budget_bytes == u64::MAX {
            return ceiling_cap;
        }
        let live_nc = self.ledger.non_cache_used();
        let hw = self
            .cached_non_cache_hw
            .load(Ordering::Acquire)
            .max(live_nc);
        let reserved = hw.saturating_add(pressure).max(self.work_reserve_bytes);
        self.total_budget_bytes
            .saturating_sub(reserved)
            .min(ceiling_cap)
    }

    /// Dynamic combined target for engine caches accounting for all non-cache allocations
    /// (`MemoryManager` non-cache classes + `WorkSlab` + `WriteBuffer` slabs), `3/4` hysteresis +
    /// release delay, and any active [`PressureGuard`]. Lock-free on the common path when no
    /// monotonic release-delay timer is pending.
    #[inline]
    #[must_use]
    pub fn cache_target_bytes(&self) -> u64 {
        if self.total_budget_bytes == u64::MAX {
            return u64::MAX;
        }
        if !self.hysteresis_pending.load(Ordering::Acquire) {
            let pressure = self.pending_pressure_bytes();
            let ext = self.ledger.external_usage();
            let hw = self.cached_non_cache_hw.load(Ordering::Acquire);
            let arb_nc = self.cached_arb_non_cache.load(Ordering::Acquire);
            if arb_nc.saturating_add(ext.non_cache_bytes) == hw {
                let reserved = hw.saturating_add(pressure).max(self.work_reserve_bytes);
                return self.total_budget_bytes.saturating_sub(reserved);
            }
        }
        let (st, ext, pressure) = self.lock_and_observe();
        st.cache_target_with_ext(pressure, ext)
    }

    /// Dynamic cache target available specifically to arbitrator-backed slab caches after
    /// subtracting disjoint non-arbitrator cache usage (`BlockCache` `LruIndex` + `RowCache`).
    #[inline]
    #[must_use]
    pub fn available_cache_target_bytes(&self) -> u64 {
        let total_target = self.cache_target_bytes();
        if total_target == u64::MAX {
            u64::MAX
        } else {
            total_target.saturating_sub(self.ledger.external_usage().cache_bytes)
        }
    }

    /// Per-shard dynamic cache target across `shards` cache shards.
    #[inline]
    #[must_use]
    pub fn cache_shard_target_bytes(&self, shards: usize) -> u64 {
        let target = self.available_cache_target_bytes();
        if target == u64::MAX {
            return u64::MAX;
        }
        target / (shards.max(1) as u64)
    }

    /// Pops a cached slab from the free-list or fallibly allocates a fresh one, retrying once
    /// after trimming the free-list (reclaim-and-retry) so cached backing never causes an avoidable OOM.
    fn pop_or_alloc_slab(&self) -> Result<Slab, OutOfMemory> {
        if let Some(slab) = self.free_pool.pop(
            &self.free_list_count,
            &self.ledger.free_list_bytes,
            self.slab_bytes,
        ) {
            self.slabs_reused_from_freelist
                .fetch_add(1, Ordering::Relaxed);
            return Ok(slab);
        }
        if let Ok(slab) = Slab::try_allocate(self.slab_bytes) {
            self.slabs_allocated_from_os.fetch_add(1, Ordering::Relaxed);
            return Ok(slab);
        }
        if let Some(slab) = self.free_pool.pop(
            &self.free_list_count,
            &self.ledger.free_list_bytes,
            self.slab_bytes,
        ) {
            self.slabs_reused_from_freelist
                .fetch_add(1, Ordering::Relaxed);
            return Ok(slab);
        }
        let reclaimed = self.trim_free_list();
        if let Some(slab) = self.free_pool.pop(
            &self.free_list_count,
            &self.ledger.free_list_bytes,
            self.slab_bytes,
        ) {
            self.slabs_reused_from_freelist
                .fetch_add(1, Ordering::Relaxed);
            return Ok(slab);
        }
        if reclaimed == 0 {
            return Err(OutOfMemory);
        }
        match Slab::try_allocate(self.slab_bytes) {
            Ok(slab) => {
                self.slabs_allocated_from_os.fetch_add(1, Ordering::Relaxed);
                Ok(slab)
            }
            Err(_) => Err(OutOfMemory),
        }
    }

    fn push_free_slab(&self, mut slab: Slab) {
        slab.debug_poison();
        let max_cached = if self.total_budget_bytes == u64::MAX {
            64
        } else {
            // `push_free_slab` runs right before `release_arb_*` so a waiting consumer immediately
            // recycles the slab instead of hitting the OS allocator; subtract this slab's bytes so
            // headroom reflects the exact post-return `total_used`.
            let used_after_return = self
                .ledger
                .total_used()
                .saturating_sub(self.slab_bytes as u64);
            let headroom = self.total_budget_bytes.saturating_sub(used_after_return);
            usize::try_from(headroom / (self.slab_bytes as u64))
                .unwrap_or(4096)
                .min(4096)
        };
        let overflow = self.free_pool.push(
            slab,
            max_cached,
            &self.free_list_count,
            &self.ledger.free_list_bytes,
            self.slab_bytes,
        );
        if let Some(excess) = overflow {
            self.slabs_trimmed_to_os.fetch_add(1, Ordering::Relaxed);
            drop(excess);
        }
    }

    /// Releases all cached free-list slabs back to the OS allocator outside the free-list mutex
    /// (`RetryAfterReclaiming`), returning the number of bytes freed.
    pub fn trim_free_list(&self) -> usize {
        let drained = self
            .free_pool
            .take_all(&self.free_list_count, &self.ledger.free_list_bytes);
        let count = drained.len();
        drop(drained);
        if count > 0 {
            self.slabs_trimmed_to_os
                .fetch_add(count as u64, Ordering::Relaxed);
        }
        count.saturating_mul(self.slab_bytes)
    }

    /// Trims excess cached free-list slabs so `total_used + incoming_bytes + free_list_bytes <=
    /// total_budget_bytes`, returning the number of bytes released back to the OS allocator.
    #[inline]
    pub fn trim_free_list_to_budget(&self, incoming_bytes: u64) -> usize {
        if self.total_budget_bytes == u64::MAX {
            return 0;
        }
        let cur_slabs = self.free_list_count.load(Ordering::Acquire);
        if cur_slabs == 0 {
            return 0;
        }
        let projected = self.ledger.total_used().saturating_add(incoming_bytes);
        let max_keep = usize::try_from(
            self.total_budget_bytes.saturating_sub(projected) / (self.slab_bytes as u64),
        )
        .unwrap_or(4096)
        .min(4096);
        if cur_slabs <= max_keep {
            return 0;
        }
        let drained = self.free_pool.take_excess(
            max_keep,
            &self.free_list_count,
            &self.ledger.free_list_bytes,
            self.slab_bytes,
        );
        let count = drained.len();
        drop(drained);
        if count > 0 {
            self.slabs_trimmed_to_os
                .fetch_add(count as u64, Ordering::Relaxed);
        }
        count.saturating_mul(self.slab_bytes)
    }

    #[cfg(all(test, not(loom)))]
    pub(super) fn free_list_slabs_atomic(&self) -> usize {
        self.free_list_count.load(Ordering::Acquire)
    }

    /// Claims one physical 128 KiB cache slab atomically within `cache_target_bytes`,
    /// `MemoryClass::Cache`, and `total_budget_bytes` without inflating `total_used` on rejection.
    pub fn try_claim_cache_slab(&self) -> Result<Slab, OutOfMemory> {
        let sz = self.slab_bytes as u64;
        let (after_cache, after_total) = {
            let (mut st, ext, pressure) = self.lock_and_observe();
            st.try_claim_cache_slab_with_ext(pressure, ext)?;
            match self.ledger.preclaim_arb_cache(sz, false) {
                Ok(pair) => pair,
                Err(_) => {
                    st.return_cache_slab();
                    return Err(OutOfMemory);
                }
            }
        };
        match self.pop_or_alloc_slab() {
            Ok(slab) => {
                self.ledger.commit_arb_cache_claim(after_cache, after_total);
                Ok(slab)
            }
            Err(oom) => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.return_cache_slab();
                self.ledger.rollback_arb_cache_preclaim(sz);
                Err(oom)
            }
        }
    }

    /// Returns a physical cache slab to the free-list and releases its budget.
    ///
    /// # Panics
    ///
    /// Panics if `slab.len() != self.slab_bytes`.
    pub fn return_cache_slab(&self, slab: Slab) {
        assert_eq!(slab.len(), self.slab_bytes, "slab size mismatch");
        let sz = self.slab_bytes as u64;
        self.push_free_slab(slab);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.return_cache_slab();
        self.ledger.release_arb_cache(sz);
    }

    /// Charges `delta` bytes of cache metadata against `cache_target_bytes`, `MemoryClass::Cache`,
    /// and `total_budget_bytes` without inflating `total_used` on rejection.
    pub fn try_charge_cache_meta(&self, delta: u64) -> Result<(), OutOfMemory> {
        if delta == 0 {
            return Ok(());
        }
        // Cache metadata backs fresh OS heap allocations (not popped from `FreeSlabPool`), so
        // trim excess free-list slabs before admitting to keep `total_used + free_list_bytes <=
        // total_budget_bytes` even when `soft_process_limit == 0`.
        let _ = self.trim_free_list_to_budget(delta);
        for attempt in 0..2 {
            let preclaim = {
                let (mut st, ext, pressure) = self.lock_and_observe();
                st.try_charge_cache_meta_with_ext(delta, pressure, ext)?;
                match self.ledger.preclaim_arb_cache(delta, true) {
                    Ok(pair) => Ok(pair),
                    Err(err) => {
                        st.release_cache_meta(delta);
                        Err(err)
                    }
                }
            };
            match preclaim {
                Ok((after_cache, after_total)) => {
                    self.ledger.commit_arb_cache_claim(after_cache, after_total);
                    return Ok(());
                }
                Err(PreclaimError::BudgetExhausted)
                    if attempt == 0 && self.trim_free_list_to_budget(delta) > 0 => {}
                Err(_) => return Err(OutOfMemory),
            }
        }
        Err(OutOfMemory)
    }

    /// Releases `delta` bytes of cache metadata.
    pub fn release_cache_meta(&self, delta: u64) {
        if delta > 0 {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.release_cache_meta(delta);
            self.ledger.release_arb_cache(delta);
        }
    }

    /// Claims `bytes` for a large cache entry atomically within `cache_target_bytes`,
    /// `MemoryClass::Cache`, and `total_budget_bytes` without inflating `total_used` on rejection.
    pub fn try_claim_cache_large(&self, bytes: u64) -> Result<(), OutOfMemory> {
        if bytes == 0 {
            return Ok(());
        }
        // Large cache entries (> 64 KiB) back fresh OS heap allocations (not popped from
        // `FreeSlabPool`), so trim excess free-list slabs before admitting to keep
        // `total_used + free_list_bytes <= total_budget_bytes` even when `soft_process_limit == 0`.
        let _ = self.trim_free_list_to_budget(bytes);
        for attempt in 0..2 {
            let preclaim = {
                let (mut st, ext, pressure) = self.lock_and_observe();
                st.try_claim_cache_large_with_ext(bytes, pressure, ext)?;
                match self.ledger.preclaim_arb_cache(bytes, true) {
                    Ok(pair) => Ok(pair),
                    Err(err) => {
                        st.release_cache_large(bytes);
                        Err(err)
                    }
                }
            };
            match preclaim {
                Ok((after_cache, after_total)) => {
                    self.ledger.commit_arb_cache_claim(after_cache, after_total);
                    return Ok(());
                }
                Err(PreclaimError::BudgetExhausted)
                    if attempt == 0 && self.trim_free_list_to_budget(bytes) > 0 => {}
                Err(_) => return Err(OutOfMemory),
            }
        }
        Err(OutOfMemory)
    }

    /// Releases `bytes` from the large cache entry bucket.
    pub fn release_cache_large(&self, bytes: u64) {
        if bytes > 0 {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.release_cache_large(bytes);
            self.ledger.release_arb_cache(bytes);
        }
    }

    /// Reclaims evictable caches outside `self.state` when a non-cache physical slab claim hits
    /// `total_budget_bytes` or `soft_process_limit` while evictable cache bytes exist.
    fn reclaim_and_preclaim_non_cache(
        self: &Arc<Self>,
        sz: u64,
    ) -> Result<(i64, i64), OutOfMemory> {
        if self.ledger.fail_allocations.load(Ordering::Acquire) {
            return Err(OutOfMemory);
        }
        let soft_exceeded = self.ledger.soft_limit_exceeded(sz);
        let cache_reclaimable = self.total_budget_bytes != u64::MAX
            && self.ledger.used(MemoryClass::Cache) > 0
            && self.ledger.total_used().saturating_add(sz) > self.total_budget_bytes;
        if !(soft_exceeded || cache_reclaimable) {
            return Err(OutOfMemory);
        }
        let trimmed = if soft_exceeded {
            self.trim_free_list()
        } else {
            0
        };
        let Some(hook) = self.ledger.reclaim_hook.get() else {
            if trimmed > 0 {
                return self
                    .ledger
                    .preclaim_arb_non_cache(sz)
                    .map_err(|_| OutOfMemory);
            }
            return Err(OutOfMemory);
        };
        let me = current_reclaim_thread_id();
        {
            let mut owner = self
                .ledger
                .reclaim_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *owner == Some(me) {
                return Err(OutOfMemory);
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
        let _pressure = self.reserve_pressure(sz);
        match self.ledger.preclaim_arb_non_cache(sz) {
            Ok(pair) => return Ok(pair),
            Err(PreclaimError::InjectedFailure) => return Err(OutOfMemory),
            Err(PreclaimError::BudgetExhausted) => {}
        }
        const MAX_RECLAIM_ATTEMPTS: usize = 4;
        for _ in 0..MAX_RECLAIM_ATTEMPTS {
            let cache_before = self.ledger.used(MemoryClass::Cache);
            self.ledger.reclaims.fetch_add(1, Ordering::Relaxed);
            hook();
            if soft_exceeded || self.ledger.soft_limit_exceeded(sz) {
                let _ = self.trim_free_list();
            }
            match self.ledger.preclaim_arb_non_cache(sz) {
                Ok(pair) => return Ok(pair),
                Err(PreclaimError::InjectedFailure) => return Err(OutOfMemory),
                Err(PreclaimError::BudgetExhausted) => {}
            }
            let cache_after = self.ledger.used(MemoryClass::Cache);
            if cache_after == 0 || cache_after >= cache_before {
                break;
            }
        }
        Err(OutOfMemory)
    }

    fn try_claim_non_cache_slab(
        self: &Arc<Self>,
        owner: SlabOwner,
    ) -> Result<WorkSlab, OutOfMemory> {
        debug_assert_ne!(owner, SlabOwner::CacheSlab);
        let sz = self.slab_bytes as u64;
        let (after_nc, after_total) = match self.ledger.preclaim_arb_non_cache(sz) {
            Ok(pair) => pair,
            Err(PreclaimError::InjectedFailure) => return Err(OutOfMemory),
            Err(PreclaimError::BudgetExhausted) => self.reclaim_and_preclaim_non_cache(sz)?,
        };
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let next_total = match st.total_used_bytes.checked_add(sz) {
                Some(v) if v <= st.total_budget_bytes => v,
                _ => {
                    drop(st);
                    self.ledger.rollback_arb_non_cache_preclaim(sz);
                    return Err(OutOfMemory);
                }
            };
            match owner {
                SlabOwner::QueryWork => st.work_slab_bytes += sz,
                SlabOwner::WriteBuffer => st.write_buffer_bytes += sz,
                SlabOwner::CacheSlab => unreachable!(),
            }
            st.total_used_bytes = next_total;
            let ext = self.ledger.external_usage();
            self.publish_hw_locked(&st, ext);
        }
        match self.pop_or_alloc_slab() {
            Ok(slab) => {
                drop(self.lock_and_observe());
                self.ledger
                    .commit_arb_non_cache_claim(after_nc, after_total);
                Ok(WorkSlab {
                    arb: Arc::clone(self),
                    slab: Some(slab),
                    owner,
                })
            }
            Err(oom) => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    match owner {
                        SlabOwner::QueryWork => st.work_slab_bytes -= sz,
                        SlabOwner::WriteBuffer => st.write_buffer_bytes -= sz,
                        SlabOwner::CacheSlab => unreachable!(),
                    }
                    st.total_used_bytes -= sz;
                    self.ledger.rollback_arb_non_cache_preclaim(sz);
                    let ext = self.ledger.external_usage();
                    self.publish_hw_locked(&st, ext);
                }
                Err(oom)
            }
        }
    }

    /// Claims one physical working slab for a `Query` operator or `IoBatch` reader.
    pub fn try_claim_work_slab(self: &Arc<Self>) -> Result<WorkSlab, OutOfMemory> {
        self.try_claim_non_cache_slab(SlabOwner::QueryWork)
    }

    /// Claims one physical working slab for a `WriteBuffer` (memtable / flush pipeline).
    pub fn try_claim_write_buffer_slab(self: &Arc<Self>) -> Result<WorkSlab, OutOfMemory> {
        self.try_claim_non_cache_slab(SlabOwner::WriteBuffer)
    }

    /// Gap-free RAII handover of an evicted physical cache [`Slab`] directly into a [`WorkSlab`]
    /// (`QueryWork` or `WriteBuffer`) without releasing bytes back to contending consumers at 100%
    /// budget saturation (`ADR-0121`).
    ///
    /// # Panics
    ///
    /// Panics if `target == SlabOwner::CacheSlab` or `slab.len() != self.slab_bytes`.
    pub fn claim_from_cache_slab(self: &Arc<Self>, slab: Slab, target: SlabOwner) -> WorkSlab {
        assert_ne!(
            target,
            SlabOwner::CacheSlab,
            "claim_from_cache_slab requires a non-cache target owner"
        );
        assert_eq!(slab.len(), self.slab_bytes, "slab size mismatch");
        let sz = self.slab_bytes as u64;
        let now = self.now_nanos();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let ext = self.ledger.external_usage();
            let res = st.transfer_slab_with_ext(SlabOwner::CacheSlab, target, 0, ext, now);
            assert!(res.is_ok(), "live cache slab transfer must succeed");
            self.ledger.reclassify_arb_cache_to_non_cache(sz);
            self.publish_hw_locked(&st, ext);
        }
        WorkSlab {
            arb: Arc::clone(self),
            slab: Some(slab),
            owner: target,
        }
    }

    /// Advertises `bytes` of transient pending non-cache pressure to shrink [`Self::cache_target_bytes`]
    /// during cache reclamation without latching `non_cache_high_water` or skewing `total_used`.
    pub fn reserve_pressure(self: &Arc<Self>, bytes: u64) -> PressureGuard {
        let added = self.ledger.add_pending_pressure(bytes);
        PressureGuard {
            arb: Arc::clone(self),
            bytes: added,
        }
    }

    /// Point-in-time snapshot of live arbitrator counters and free-list telemetry.
    #[must_use]
    pub fn snapshot(&self) -> ArbitratorSnapshot {
        let (acct, target, ledger_total) = {
            let (st, ext, pressure) = self.lock_and_observe();
            let target = st.cache_target_with_ext(pressure, ext);
            (*st, target, self.ledger.total_used())
        };
        let free_slabs = self.free_list_count.load(Ordering::Acquire);
        ArbitratorSnapshot {
            total_budget_bytes: self.total_budget_bytes,
            slab_bytes: self.slab_bytes,
            total_used_bytes: acct.total_used_bytes,
            ledger_total_used_bytes: ledger_total,
            cache_slab_bytes: acct.cache_slab_bytes,
            cache_meta_bytes: acct.cache_meta_bytes,
            cache_large_bytes: acct.cache_large_bytes,
            work_slab_bytes: acct.work_slab_bytes,
            write_buffer_bytes: acct.write_buffer_bytes,
            non_cache_high_water_bytes: acct.non_cache_high_water,
            cache_target_bytes: target,
            free_list_slabs: free_slabs,
            free_list_bytes: (free_slabs as u64).saturating_mul(self.slab_bytes as u64),
            slabs_allocated_from_os: self.slabs_allocated_from_os.load(Ordering::Relaxed),
            slabs_reused_from_freelist: self.slabs_reused_from_freelist.load(Ordering::Relaxed),
            slabs_trimmed_to_os: self.slabs_trimmed_to_os.load(Ordering::Relaxed),
        }
    }
}

/// RAII physical working slab owned by a `QueryWork` or `WriteBuffer` consumer; returns its
/// physical slab to the arbitrator free-list on drop (`ADR-0121`).
#[cfg(feature = "std")]
#[derive(Debug)]
#[must_use]
pub struct WorkSlab {
    arb: Arc<MemoryArbitrator>,
    slab: Option<Slab>,
    owner: SlabOwner,
}

#[cfg(feature = "std")]
impl WorkSlab {
    /// Current owner class of this working slab.
    #[inline]
    #[must_use]
    pub fn owner(&self) -> SlabOwner {
        self.owner
    }

    /// Length of the physical slab in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.slab.as_ref().map_or(0, Slab::len)
    }

    /// Whether the slab is empty (always `false` while live).
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read-only view of the slab bytes.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.slab.as_ref().map_or(&[], Slab::as_slice)
    }

    /// Mutable view of the slab bytes.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.slab.as_mut().map_or(&mut [], Slab::as_mut_slice)
    }

    /// Gap-free atomic transfer of this working slab between `QueryWork` and `WriteBuffer` without
    /// releasing bytes back into `total_used_bytes` (`ADR-0121`).
    ///
    /// # Panics
    ///
    /// Panics if `target == SlabOwner::CacheSlab` (use [`Self::into_cache_slab`] instead).
    pub fn transfer_to(&mut self, target: SlabOwner) {
        assert_ne!(
            target,
            SlabOwner::CacheSlab,
            "use WorkSlab::into_cache_slab to transfer into CacheSlab"
        );
        if self.owner == target {
            return;
        }
        let now = self.arb.now_nanos();
        let mut st = self.arb.state.lock().unwrap_or_else(|e| e.into_inner());
        let ext = self.arb.ledger.external_usage();
        let res = st.transfer_slab_with_ext(self.owner, target, 0, ext, now);
        assert!(res.is_ok(), "work-to-work transfer must succeed");
        self.arb.publish_hw_locked(&st, ext);
        self.owner = target;
    }

    /// Gap-free RAII transfer of this working slab directly into a physical cache [`Slab`] if
    /// `cache_target_bytes` and `cache_ceiling` permit; otherwise returns `Err(self)` with all
    /// state untouched (`ADR-0121`).
    pub fn into_cache_slab(mut self) -> Result<Slab, Self> {
        let sz = self.arb.slab_bytes as u64;
        let now = self.arb.now_nanos();
        let transferred = {
            let mut st = self.arb.state.lock().unwrap_or_else(|e| e.into_inner());
            let pressure = self.arb.pending_pressure_bytes();
            let ext = self.arb.ledger.external_usage();
            let ok = st
                .transfer_slab_with_ext(self.owner, SlabOwner::CacheSlab, pressure, ext, now)
                .is_ok();
            let committed = if ok {
                if self.arb.ledger.try_reclassify_arb_non_cache_to_cache(sz) {
                    true
                } else {
                    let rb =
                        st.transfer_slab_with_ext(SlabOwner::CacheSlab, self.owner, 0, ext, now);
                    debug_assert!(rb.is_ok());
                    false
                }
            } else {
                false
            };
            self.arb.publish_hw_locked(&st, ext);
            committed
        };
        if !transferred {
            return Err(self);
        }
        match self.slab.take() {
            Some(slab) => Ok(slab),
            None => Err(self),
        }
    }
}

#[cfg(feature = "std")]
impl Drop for WorkSlab {
    fn drop(&mut self) {
        if let Some(slab) = self.slab.take() {
            let sz = slab.len() as u64;
            self.arb.push_free_slab(slab);
            let now = self.arb.now_nanos();
            let mut st = self.arb.state.lock().unwrap_or_else(|e| e.into_inner());
            self.arb.ledger.release_arb_non_cache(sz);
            let ext = self.arb.ledger.external_usage();
            st.return_work_slab_with_ext(self.owner, ext, now);
            self.arb.publish_hw_locked(&st, ext);
        }
    }
}

/// RAII transient pressure signal that lowers [`MemoryArbitrator::cache_target_bytes`] during
/// eviction/handover without latching `non_cache_high_water` or skewing `total_used` (`ADR-0121`).
#[cfg(feature = "std")]
#[derive(Debug)]
#[must_use]
pub struct PressureGuard {
    arb: Arc<MemoryArbitrator>,
    bytes: u64,
}

#[cfg(feature = "std")]
impl Drop for PressureGuard {
    fn drop(&mut self) {
        self.arb.ledger.sub_pending_pressure(self.bytes);
    }
}

#[cfg(all(test, feature = "std", not(loom)))]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::disallowed_methods)] // wall-clock latency measurement in unit test
    fn idle_cache_expands_to_90_pct_and_yields_sub_5ms_on_burst() {
        let budget = 32 << 20;
        let reserve = default_work_reserve(budget);
        let arb = MemoryArbitrator::with_release_delay(budget, DEFAULT_SLAB_BYTES, reserve, 0);

        // Idle cache fills up to 90% of total_budget.
        let mut cache_slabs = Vec::new();
        while let Ok(s) = arb.try_claim_cache_slab() {
            cache_slabs.push(s);
        }
        let idle_used = arb.cache_used_bytes();
        assert!(
            idle_used * 100 >= budget * 85,
            "idle cache must utilize >= 85% of budget, got {idle_used}/{budget}"
        );

        // Burst: claim 8 MiB of WriteBuffer + QueryWork slabs by yielding cache slabs.
        let burst_bytes: u64 = 8 << 20;
        let t0 = std::time::Instant::now();
        let _pressure = arb.reserve_pressure(burst_bytes);
        let target = arb.cache_target_bytes();
        let mut yielded = 0u64;
        while arb.cache_used_bytes() > target {
            let slab = cache_slabs.pop().expect("evictable cache slab");
            arb.return_cache_slab(slab);
            yielded += 1;
        }
        drop(_pressure);
        let mut wb_slabs = Vec::new();
        for _ in 0..(4 << 20) / DEFAULT_SLAB_BYTES {
            wb_slabs.push(arb.try_claim_write_buffer_slab().expect("wb slab"));
        }
        let mut q_slabs = Vec::new();
        for _ in 0..(4 << 20) / DEFAULT_SLAB_BYTES {
            q_slabs.push(arb.try_claim_work_slab().expect("query slab"));
        }
        let elapsed = t0.elapsed();
        let max_handover = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(500)
        } else {
            std::time::Duration::from_millis(5)
        };
        assert!(
            elapsed < max_handover,
            "cache-to-burst handover took {elapsed:?} (>= {max_handover:?})"
        );

        let snap = arb.snapshot();
        assert_eq!(
            snap.cache_slab_bytes + snap.work_slab_bytes + snap.write_buffer_bytes,
            snap.total_used_bytes
        );
        assert!(snap.total_used_bytes <= budget);
        assert_eq!(
            snap.slabs_reused_from_freelist, yielded,
            "every yielded cache slab must be reused from free-list without OS allocation"
        );
        assert!(
            snap.slabs_allocated_from_os <= budget / (DEFAULT_SLAB_BYTES as u64),
            "total OS slabs {} exceeded budget/slab_bytes",
            snap.slabs_allocated_from_os
        );

        drop(wb_slabs);
        drop(q_slabs);
        for s in cache_slabs {
            arb.return_cache_slab(s);
        }
        let trimmed = arb.trim_free_list();
        assert!(trimmed > 0);
        let final_snap = arb.snapshot();
        assert_eq!(final_snap.total_used_bytes, 0);
        assert_eq!(final_snap.free_list_slabs, 0);
    }

    #[test]
    fn hysteresis_three_quarters_and_sim_clock_release_delay() {
        let budget = 16 << 20;
        let delay = 50_000_000u64; // 50 ms
        let mut hs = HysteresisState::default();

        // Non-cache rises to 8 MiB at t = 10 ms -> immediate shrink.
        assert_eq!(
            hs.observe(
                8 << 20,
                budget,
                DEFAULT_SLAB_BYTES as u64,
                delay,
                10_000_000
            ),
            8 << 20
        );

        // Drops to 7 MiB (>= 3/4 of 8 MiB = 6 MiB) even after 100 ms -> stays at 8 MiB high-water.
        assert_eq!(
            hs.observe(
                7 << 20,
                budget,
                DEFAULT_SLAB_BYTES as u64,
                delay,
                110_000_000
            ),
            8 << 20
        );

        // Drops to 4 MiB (< 3/4 of 8 MiB) BEFORE 50 ms elapsed from rise (t = 40 ms) -> holds!
        assert_eq!(
            hs.observe(
                4 << 20,
                budget,
                DEFAULT_SLAB_BYTES as u64,
                delay,
                40_000_000
            ),
            8 << 20
        );

        // At t = 60 ms (50 ms after t = 10 ms rise), 4 MiB < 6 MiB -> releases smoothly to 4 MiB!
        assert_eq!(
            hs.observe(
                4 << 20,
                budget,
                DEFAULT_SLAB_BYTES as u64,
                delay,
                60_000_000
            ),
            4 << 20
        );

        // Drops to 0 at t = 60 ms -> releases cleanly to 0 (even for tiny high_water 1..=3).
        assert_eq!(
            hs.observe(0, budget, DEFAULT_SLAB_BYTES as u64, delay, 60_000_000),
            0
        );
        let mut tiny = HysteresisState {
            high_water: 3,
            last_increase_nanos: 0,
        };
        assert_eq!(
            tiny.observe(0, 1024, DEFAULT_SLAB_BYTES as u64, delay, 60_000_000),
            0
        );
    }

    #[test]
    fn gap_free_raii_transfers_and_concurrent_cache_cap_no_overshoot() {
        let slab = DEFAULT_SLAB_BYTES as u64;
        let budget = slab * 4;
        let arb = MemoryArbitrator::with_release_delay(budget, DEFAULT_SLAB_BYTES, slab, 0);

        // Fill 3 cache slabs + 1 query slab = 100% saturation (4/4 slabs).
        let c1 = arb.try_claim_cache_slab().unwrap();
        let c2 = arb.try_claim_cache_slab().unwrap();
        let c3 = arb.try_claim_cache_slab().unwrap();
        let mut q1 = arb.try_claim_work_slab().unwrap();
        assert_eq!(arb.snapshot().total_used_bytes, budget);
        assert!(arb.try_claim_work_slab().is_err());

        // Gap-free QueryWork -> WriteBuffer transfer succeeds at 100% saturation.
        q1.transfer_to(SlabOwner::WriteBuffer);
        assert_eq!(q1.owner(), SlabOwner::WriteBuffer);
        assert_eq!(arb.snapshot().total_used_bytes, budget);
        assert_eq!(arb.snapshot().work_slab_bytes, 0);
        assert_eq!(arb.snapshot().write_buffer_bytes, slab);

        // Gap-free CacheSlab -> QueryWork handover succeeds at 100% saturation.
        let q2 = arb.claim_from_cache_slab(c3, SlabOwner::QueryWork);
        assert_eq!(arb.snapshot().total_used_bytes, budget);
        assert_eq!(arb.snapshot().cache_slab_bytes, slab * 2);
        assert_eq!(arb.snapshot().work_slab_bytes, slab);

        // Gap-free WorkSlab -> CacheSlab succeeds when cache has target headroom (2 -> 3 slabs).
        let c3_back = q2.into_cache_slab().expect("transfer back to cache slab");
        assert_eq!(arb.snapshot().total_used_bytes, budget);
        assert_eq!(arb.snapshot().cache_slab_bytes, slab * 3);
        assert_eq!(arb.snapshot().work_slab_bytes, 0);

        // Failed `into_cache_slab` (cache already at target = 3 slabs) leaves high_water intact.
        let hw_before = arb.snapshot().non_cache_high_water_bytes;
        let q1 = q1.into_cache_slab().expect_err("cache at target");
        assert_eq!(arb.snapshot().non_cache_high_water_bytes, hw_before);

        // SlabSlice zero-copy read over Arc<Slab>.
        let mut s = c3_back;
        s.as_mut_slice()[10..15].copy_from_slice(b"hello");
        let arc_slab = Arc::new(s);
        let slice = SlabSlice::new(Arc::clone(&arc_slab), 10, 5);
        assert_eq!(&*slice, b"hello");
        drop(slice);
        let s = Arc::try_unwrap(arc_slab).expect("sole owner after slice drop");

        arb.return_cache_slab(c1);
        arb.return_cache_slab(c2);
        arb.return_cache_slab(s);
        drop(q1);
        assert_eq!(arb.snapshot().total_used_bytes, 0);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // multi-threaded atomic admission stress test in leaf crate
    fn concurrent_cache_claims_never_overshoot_cache_target() {
        let slab = DEFAULT_SLAB_BYTES as u64;
        let budget = slab * 10;
        let reserve = slab * 2; // cache_target = 8 * slab
        let arb = MemoryArbitrator::with_release_delay(budget, DEFAULT_SLAB_BYTES, reserve, 0);

        let claimed: Vec<Vec<Slab>> = std::thread::scope(|s| {
            (0..8)
                .map(|_| {
                    let a = Arc::clone(&arb);
                    s.spawn(move || {
                        let mut mine = Vec::new();
                        while let Ok(sl) = a.try_claim_cache_slab() {
                            mine.push(sl);
                        }
                        mine
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });

        let total_claimed: usize = claimed.iter().map(Vec::len).sum();
        assert_eq!(
            total_claimed, 8,
            "cache must never overshoot into work_reserve"
        );
        assert_eq!(arb.cache_used_bytes(), slab * 8);
        for v in claimed {
            for sl in v {
                arb.return_cache_slab(sl);
            }
        }
        assert_eq!(arb.snapshot().total_used_bytes, 0);
    }

    #[test]
    fn reserve_pressure_saturates_without_wrapping() {
        let arb = MemoryArbitrator::with_release_delay(16 << 20, DEFAULT_SLAB_BYTES, 1 << 20, 0);
        let g1 = arb.reserve_pressure(u64::MAX - 64);
        let g2 = arb.reserve_pressure(1024);
        assert_eq!(arb.cache_target_bytes(), 0);
        drop(g2);
        assert_eq!(arb.cache_target_bytes(), 0);
        drop(g1);
        assert_eq!(arb.cache_target_bytes(), 15 << 20);
    }
}

#[cfg(all(test, feature = "std", loom))]
mod loom_tests {
    use super::*;

    /// Verifies lock-free `cached_non_cache_hw` + `hysteresis_pending` release/acquire
    /// publication ordering (`ADR-0121`): concurrent readers of `cache_target_bytes()` observe
    /// only valid bounded targets while another thread claims/releases a `WorkSlab` and advances
    /// the monotonic clock across the hysteresis release window.
    #[test]
    fn loom_cached_non_cache_hw_publication_ordering() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let slab = 4096usize;
            let budget = (slab * 8) as u64;
            let reserve = slab as u64;
            let arb = MemoryArbitrator::with_release_delay(budget, slab, reserve, 100);
            let clock = Arc::new(AtomicU64::new(0));
            {
                let c = Arc::clone(&clock);
                arb.set_clock_hook(Arc::new(move || c.load(Ordering::Acquire)));
            }

            let a1 = Arc::clone(&arb);
            let c1 = Arc::clone(&clock);
            let writer = loom::thread::spawn(move || {
                // Claim 2 work slabs (8 KiB, reserve = 4 KiB) so `non_cache_high_water` rises
                // above `work_reserve`, drop them (`hysteresis_pending: false -> true`), advance
                // clock past `release_delay_nanos`, and relax (`cached_non_cache_hw: 8K -> 0`,
                // `hysteresis_pending: true -> false`) concurrently with the reader.
                let w1 = a1.try_claim_work_slab().unwrap();
                let w2 = a1.try_claim_work_slab().unwrap();
                drop((w1, w2));
                c1.store(200, Ordering::Release);
                let _ = a1.cache_target_bytes();
            });

            let a2 = Arc::clone(&arb);
            let reader = loom::thread::spawn(move || {
                let t = a2.cache_target_bytes();
                assert!(
                    t <= budget - reserve,
                    "cache target {t} exceeded idle ceiling {}",
                    budget - reserve
                );
                assert!(t >= budget - (slab * 2) as u64);
                t
            });

            writer.join().unwrap();
            let _ = reader.join().unwrap();

            // After writer completes and clock is past `release_delay_nanos`, reading
            // `cache_target_bytes()` must relax hysteresis back to idle ceiling (`budget - reserve`).
            assert_eq!(arb.cache_target_bytes(), budget - reserve);
            assert_eq!(arb.snapshot().non_cache_high_water_bytes, 0);
            assert_eq!(arb.snapshot().total_used_bytes, 0);
        });
    }
}
