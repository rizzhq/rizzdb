//! Unified lock-free atomic byte ledger shared across [`super::MemoryManager`] and
//! [`super::MemoryArbitrator`] (`ADR-0088`, `ADR-0113`, `ADR-0121`).
//!
//! Partitions every live byte in an engine into four pairwise-disjoint physical domains under one
//! single atomic `total_used <= total_budget` ceiling:
//! 1. Non-arbitrator non-cache classes (`used[c]` for `c != Cache`: `Query`, `WriteBuffer`
//!    `TrackedBuf`s, `IndexDelta`, `ResidentMeta`, `TxnSpill`, `MaintenanceRecovery`).
//! 2. Arbitrator non-cache physical slabs (`arb_non_cache_used`: `WorkSlab` + `WriteBuffer` slabs).
//! 3. Non-arbitrator cache allocations (`non_arb_cache_used`: `BlockCache` `LruIndex` + `RowCache`).
//! 4. Arbitrator cache allocations (`CacheSlab` + `CacheMeta` + `CacheLarge`).
//!
//! `used[MemoryClass::Cache]` tracks `(3) + (4)` while `total_used` tracks `(1) + (2) + (3) + (4)`,
//! ensuring zero double-counting, zero `.max(...)` approximations, and one single admission gate
//! for `total_budget`, `fail_allocations`, `oom_failpoint`, and `soft_process_limit`.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

#[cfg(feature = "std")]
use ::alloc::sync::Arc;
#[cfg(not(loom))]
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
#[cfg(feature = "std")]
use std::sync::OnceLock;

use super::MemoryClass;
#[cfg(feature = "std")]
use super::arbitrator::ExternalUsage;
#[cfg(feature = "std")]
use super::{MemoryDriftTracker, ProcessAllocatedHook, ReclaimHook};

#[cfg(all(feature = "std", not(loom)))]
pub(super) type ReclaimThreadId = std::thread::ThreadId;
#[cfg(all(feature = "std", loom))]
pub(super) type ReclaimThreadId = loom::thread::ThreadId;
#[cfg(all(feature = "std", not(loom)))]
pub(super) type ReclaimOwnerMutex = std::sync::Mutex<Option<ReclaimThreadId>>;
#[cfg(all(feature = "std", loom))]
pub(super) type ReclaimOwnerMutex = loom::sync::Mutex<Option<ReclaimThreadId>>;
#[cfg(all(feature = "std", not(loom)))]
pub(super) type ReclaimCondvar = std::sync::Condvar;
#[cfg(all(feature = "std", loom))]
pub(super) type ReclaimCondvar = loom::sync::Condvar;

#[cfg(feature = "std")]
#[inline]
pub(super) fn current_reclaim_thread_id() -> ReclaimThreadId {
    #[cfg(not(loom))]
    {
        std::thread::current().id()
    }
    #[cfg(loom)]
    {
        loom::thread::current().id()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClaimOutcome {
    Claimed,
    BudgetExhausted,
    InjectedFailure,
}

#[cfg(feature = "std")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreclaimError {
    BudgetExhausted,
    InjectedFailure,
}

#[cfg(feature = "std")]
pub(super) struct ReclaimOwnerGuard<'a> {
    pub(super) owner: &'a ReclaimOwnerMutex,
    pub(super) cv: &'a ReclaimCondvar,
}

#[cfg(feature = "std")]
impl Drop for ReclaimOwnerGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        self.cv.notify_all();
    }
}

#[cfg(feature = "std")]
pub(super) struct CacheShedGuard<'a> {
    pub(super) pending: &'a AtomicU64,
}

#[cfg(feature = "std")]
impl Drop for CacheShedGuard<'_> {
    fn drop(&mut self) {
        self.pending.store(0, Ordering::Release);
    }
}

/// Constructs a `std::sync::Mutex` and eagerly initializes its OS primitive.
///
/// On platforms where `std::sync::Mutex` lazily boxes its underlying `pthread_mutex_t` on the
/// first `.lock()` via `OnceBox` (such as macOS), locking for the first time inside a fallible
/// OOM or reclaim path would allocate on the global heap and abort via `handle_alloc_error`.
/// Touching `.lock()` once during construction guarantees every subsequent lock/unlock on OOM
/// and reclaim paths is allocation-free.
#[cfg(all(feature = "std", not(loom)))]
#[inline]
pub(super) fn eager_mutex<T>(value: T) -> std::sync::Mutex<T> {
    // lock: leaf helper wrapping std::sync::Mutex for eager OnceBox initialization on macOS/BSD
    let mutex = std::sync::Mutex::new(value);
    drop(mutex.lock());
    mutex
}

#[inline]
pub(super) fn clamp_non_neg(v: i64) -> u64 {
    if v <= 0 { 0 } else { v as u64 }
}

/// Shared lock-free accounting core backing both [`super::MemoryManager`] and
/// [`super::MemoryArbitrator`].
pub(crate) struct SharedMemoryLedger {
    pub(super) total_budget: u64,
    pub(super) cache_ceiling: u64,
    pub(super) used: [AtomicI64; MemoryClass::COUNT],
    pub(super) non_arb_cache_used: AtomicI64,
    pub(super) arb_non_cache_used: AtomicI64,
    pub(super) total_used: AtomicI64,
    pub(super) peak: [AtomicU64; MemoryClass::COUNT],
    pub(super) peak_arb_non_cache: AtomicU64,
    pub(super) peak_total: AtomicU64,
    pub(super) reclaims: AtomicU64,
    #[cfg(feature = "std")]
    pub(super) reclaim_hook: OnceLock<ReclaimHook>,
    #[cfg(feature = "std")]
    pub(super) process_allocated_hook: OnceLock<ProcessAllocatedHook>,
    #[cfg(feature = "std")]
    pub(super) drift_tracker: OnceLock<Arc<MemoryDriftTracker>>,
    pub(super) soft_process_limit: AtomicU64,
    pub(super) pending_cache_shed: AtomicU64,
    pub(super) pending_pressure_bytes: AtomicU64,
    /// Physical heap bytes currently retained inside `MemoryArbitrator`'s recycled `FreeSlabPool`.
    /// Counted alongside `total_used` in `try_claim_mgr_bounded` so non-slab allocations trim
    /// excess free-list slabs before growing against `total_budget`, preventing ~2x physical RAM
    /// overshoot even when `soft_process_limit == 0`.
    pub(super) free_list_bytes: AtomicU64,
    #[cfg(feature = "std")]
    // lock: leaf mutex (tracks active reclaimer ThreadId for same-thread non-reentrancy and cross-thread serialization; released before calling reclaim_hook)
    pub(super) reclaim_owner: ReclaimOwnerMutex,
    #[cfg(feature = "std")]
    pub(super) reclaim_cv: ReclaimCondvar,
    pub(super) fail_allocations: AtomicBool,
    #[cfg(feature = "testing")]
    pub(super) oom_failpoint: crate::ctx::OnIndexFailpoint,
}

impl SharedMemoryLedger {
    #[must_use]
    pub(super) fn new(total_budget: u64, cache_ceiling: u64) -> Self {
        #[cfg(all(feature = "std", not(loom)))]
        // lock: leaf mutex (tracks active reclaimer ThreadId; released before calling reclaim_hook)
        let reclaim_owner = eager_mutex(None);
        #[cfg(all(feature = "std", loom))]
        let reclaim_owner = loom::sync::Mutex::new(None);
        #[cfg(all(feature = "std", not(loom)))]
        let reclaim_cv = {
            let cv = std::sync::Condvar::new();
            cv.notify_all();
            cv
        };
        #[cfg(all(feature = "std", loom))]
        let reclaim_cv = loom::sync::Condvar::new();
        Self {
            total_budget,
            cache_ceiling,
            used: core::array::from_fn(|_| AtomicI64::new(0)),
            non_arb_cache_used: AtomicI64::new(0),
            arb_non_cache_used: AtomicI64::new(0),
            total_used: AtomicI64::new(0),
            peak: core::array::from_fn(|_| AtomicU64::new(0)),
            peak_arb_non_cache: AtomicU64::new(0),
            peak_total: AtomicU64::new(0),
            reclaims: AtomicU64::new(0),
            #[cfg(feature = "std")]
            reclaim_hook: OnceLock::new(),
            #[cfg(feature = "std")]
            process_allocated_hook: OnceLock::new(),
            #[cfg(feature = "std")]
            drift_tracker: OnceLock::new(),
            soft_process_limit: AtomicU64::new(0),
            pending_cache_shed: AtomicU64::new(0),
            pending_pressure_bytes: AtomicU64::new(0),
            free_list_bytes: AtomicU64::new(0),
            #[cfg(feature = "std")]
            reclaim_owner,
            #[cfg(feature = "std")]
            reclaim_cv,
            fail_allocations: AtomicBool::new(false),
            #[cfg(feature = "testing")]
            oom_failpoint: crate::ctx::OnIndexFailpoint::new(),
        }
    }

    #[inline]
    pub(super) fn has_reclaim_hook(&self) -> bool {
        #[cfg(feature = "std")]
        {
            self.reclaim_hook.get().is_some()
        }
        #[cfg(not(feature = "std"))]
        {
            false
        }
    }

    #[inline]
    pub(super) fn process_allocated_bytes(&self) -> Option<u64> {
        #[cfg(feature = "std")]
        {
            self.process_allocated_hook.get().map(|hook| hook())
        }
        #[cfg(not(feature = "std"))]
        {
            None
        }
    }

    #[inline]
    pub(super) fn soft_limit_exceeded(&self, delta: u64) -> bool {
        let limit = self.soft_process_limit.load(Ordering::Acquire);
        if limit == 0 || delta == 0 {
            return false;
        }
        let Some(actual) = self.process_allocated_bytes() else {
            return false;
        };
        actual.saturating_add(delta) > limit
    }

    #[inline]
    pub(super) fn used(&self, class: MemoryClass) -> u64 {
        clamp_non_neg(self.used[class.index()].load(Ordering::Relaxed))
    }

    #[inline]
    pub(super) fn slab_non_cache_used(&self) -> u64 {
        clamp_non_neg(self.arb_non_cache_used.load(Ordering::Relaxed))
    }

    #[inline]
    pub(super) fn total_used(&self) -> u64 {
        clamp_non_neg(self.total_used.load(Ordering::Relaxed))
    }

    /// Disjoint non-arbitrator non-cache bytes (`sum_{c != Cache} used[c]`).
    #[inline]
    pub(super) fn mgr_non_cache_used(&self) -> u64 {
        MemoryClass::ALL
            .iter()
            .filter(|&&c| c != MemoryClass::Cache)
            .fold(0u64, |acc, &c| acc.saturating_add(self.used(c)))
    }

    /// Total non-cache bytes across both `MemoryManager` classes and `MemoryArbitrator` non-cache
    /// physical slabs (`WorkSlab` + `WriteBuffer` slabs).
    #[inline]
    pub(super) fn non_cache_used(&self) -> u64 {
        self.mgr_non_cache_used()
            .saturating_add(self.slab_non_cache_used())
    }

    /// Disjoint external usage observed by [`super::ArbitratorAccounting`].
    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn external_usage(&self) -> ExternalUsage {
        ExternalUsage {
            non_cache_bytes: self.mgr_non_cache_used(),
            cache_bytes: clamp_non_neg(self.non_arb_cache_used.load(Ordering::Relaxed)),
        }
    }

    #[inline]
    pub(super) fn observe_drift(&self, total_after: i64) {
        #[cfg(feature = "std")]
        if let Some(tracker) = self.drift_tracker.get() {
            tracker.observe(usize::try_from(clamp_non_neg(total_after)).unwrap_or(usize::MAX));
        }
        #[cfg(not(feature = "std"))]
        let _ = total_after;
    }

    /// Unconditionally adds `bytes` to `class` (from `MemoryManager`, not `MemoryArbitrator`) and
    /// `total_used`.
    #[inline]
    pub(super) fn add_mgr_bytes(&self, class: MemoryClass, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        if class == MemoryClass::Cache {
            self.non_arb_cache_used.fetch_add(delta, Ordering::Relaxed);
        }
        let after = self.used[class.index()]
            .fetch_add(delta, Ordering::Relaxed)
            .saturating_add(delta);
        let total = self
            .total_used
            .fetch_add(delta, Ordering::Relaxed)
            .saturating_add(delta);
        if after > 0 {
            self.peak[class.index()].fetch_max(after as u64, Ordering::Relaxed);
        }
        if total > 0 {
            self.peak_total.fetch_max(total as u64, Ordering::Relaxed);
        }
        self.observe_drift(total);
    }

    /// Unconditionally subtracts `bytes` from `class` (from `MemoryManager`) and `total_used`.
    #[inline]
    pub(super) fn sub_mgr_bytes(&self, class: MemoryClass, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        if class == MemoryClass::Cache {
            self.non_arb_cache_used.fetch_sub(delta, Ordering::Relaxed);
        }
        self.used[class.index()].fetch_sub(delta, Ordering::Relaxed);
        let total = self
            .total_used
            .fetch_sub(delta, Ordering::Relaxed)
            .saturating_sub(delta);
        self.observe_drift(total);
    }

    /// Lock-free bounded claim for `MemoryManager` `class` against `class_cap` and `total_budget`.
    pub(super) fn try_claim_mgr_bounded(
        &self,
        class: MemoryClass,
        class_cap: u64,
        bytes: u64,
    ) -> ClaimOutcome {
        if bytes == 0 {
            return ClaimOutcome::Claimed;
        }
        if self.fail_allocations.load(Ordering::Acquire) {
            return ClaimOutcome::InjectedFailure;
        }
        #[cfg(feature = "testing")]
        if self.oom_failpoint.step() {
            return ClaimOutcome::InjectedFailure;
        }
        if self.soft_limit_exceeded(bytes) {
            return ClaimOutcome::BudgetExhausted;
        }
        let Ok(delta) = i64::try_from(bytes) else {
            return ClaimOutcome::BudgetExhausted;
        };
        let total_cap = self.total_budget;
        if class_cap == u64::MAX && total_cap == u64::MAX {
            self.add_mgr_bytes(class, bytes);
            return ClaimOutcome::Claimed;
        }

        let slot = &self.used[class.index()];
        let after_class = if class_cap == u64::MAX {
            slot.fetch_add(delta, Ordering::Relaxed)
                .saturating_add(delta)
        } else {
            let mut cur = slot.load(Ordering::Relaxed);
            loop {
                if clamp_non_neg(cur).saturating_add(bytes) > class_cap {
                    return ClaimOutcome::BudgetExhausted;
                }
                let Some(next) = cur.checked_add(delta) else {
                    return ClaimOutcome::BudgetExhausted;
                };
                match slot.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break next,
                    Err(actual) => cur = actual,
                }
            }
        };

        let after_total = match self.cas_total_used(delta, bytes, true) {
            Some(after) => after,
            None => {
                slot.fetch_sub(delta, Ordering::Relaxed);
                return ClaimOutcome::BudgetExhausted;
            }
        };

        if class == MemoryClass::Cache {
            self.non_arb_cache_used.fetch_add(delta, Ordering::Relaxed);
        }
        if after_class > 0 {
            self.peak[class.index()].fetch_max(after_class as u64, Ordering::Relaxed);
        }
        if after_total > 0 {
            self.peak_total
                .fetch_max(after_total as u64, Ordering::Relaxed);
        }
        self.observe_drift(after_total);
        ClaimOutcome::Claimed
    }

    #[inline]
    pub(super) fn free_list_bytes(&self) -> u64 {
        self.free_list_bytes.load(Ordering::Acquire)
    }

    #[inline]
    fn cas_total_used(&self, delta: i64, bytes: u64, include_free_list: bool) -> Option<i64> {
        if self.total_budget == u64::MAX {
            return Some(
                self.total_used
                    .fetch_add(delta, Ordering::Relaxed)
                    .saturating_add(delta),
            );
        }
        let mut cur = self.total_used.load(Ordering::Relaxed);
        loop {
            let free_bytes = if include_free_list {
                self.free_list_bytes.load(Ordering::Acquire)
            } else {
                0
            };
            if clamp_non_neg(cur)
                .saturating_add(bytes)
                .saturating_add(free_bytes)
                > self.total_budget
            {
                return None;
            }
            let next = cur.checked_add(delta)?;
            match self.total_used.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(next),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Pre-claims `bytes` for an arbitrator cache bucket (`CacheSlab`, `CacheMeta`, `CacheLarge`)
    /// in `used[MemoryClass::Cache]` and `total_used` without updating peaks/drift until
    /// [`Self::commit_arb_cache_claim`] confirms `ArbitratorAccounting` admission.
    #[cfg(feature = "std")]
    pub(super) fn preclaim_arb_cache(
        &self,
        bytes: u64,
        include_free_list: bool,
    ) -> Result<(i64, i64), PreclaimError> {
        if bytes == 0 {
            return Ok((0, 0));
        }
        if self.fail_allocations.load(Ordering::Acquire) {
            return Err(PreclaimError::InjectedFailure);
        }
        #[cfg(feature = "testing")]
        if self.oom_failpoint.step() {
            return Err(PreclaimError::InjectedFailure);
        }
        if self.soft_limit_exceeded(bytes) {
            return Err(PreclaimError::BudgetExhausted);
        }
        let Ok(delta) = i64::try_from(bytes) else {
            return Err(PreclaimError::BudgetExhausted);
        };
        let cap = if self.cache_ceiling == u64::MAX {
            u64::MAX
        } else {
            self.cache_ceiling
                .saturating_sub(self.pending_pressure_bytes.load(Ordering::Acquire))
        };
        let slot = &self.used[MemoryClass::Cache.index()];
        let after_cache = if cap == u64::MAX {
            slot.fetch_add(delta, Ordering::Relaxed)
                .saturating_add(delta)
        } else {
            let mut cur = slot.load(Ordering::Relaxed);
            loop {
                if clamp_non_neg(cur).saturating_add(bytes) > cap {
                    return Err(PreclaimError::BudgetExhausted);
                }
                let Some(next) = cur.checked_add(delta) else {
                    return Err(PreclaimError::BudgetExhausted);
                };
                match slot.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break next,
                    Err(actual) => cur = actual,
                }
            }
        };
        let Some(after_total) = self.cas_total_used(delta, bytes, include_free_list) else {
            slot.fetch_sub(delta, Ordering::Relaxed);
            return Err(PreclaimError::BudgetExhausted);
        };
        Ok((after_cache, after_total))
    }

    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn commit_arb_cache_claim(&self, after_cache: i64, after_total: i64) {
        if after_cache > 0 {
            self.peak[MemoryClass::Cache.index()].fetch_max(after_cache as u64, Ordering::Relaxed);
        }
        if after_total > 0 {
            self.peak_total
                .fetch_max(after_total as u64, Ordering::Relaxed);
        }
        self.observe_drift(after_total);
    }

    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn rollback_arb_cache_preclaim(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.used[MemoryClass::Cache.index()].fetch_sub(delta, Ordering::Relaxed);
        self.total_used.fetch_sub(delta, Ordering::Relaxed);
    }

    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn release_arb_cache(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.used[MemoryClass::Cache.index()].fetch_sub(delta, Ordering::Relaxed);
        let total = self
            .total_used
            .fetch_sub(delta, Ordering::Relaxed)
            .saturating_sub(delta);
        self.observe_drift(total);
    }

    /// Pre-claims `bytes` for a non-cache physical slab (`WorkSlab` / `WriteBuffer` slab) in
    /// `arb_non_cache_used` and `total_used`.
    #[cfg(feature = "std")]
    pub(super) fn preclaim_arb_non_cache(&self, bytes: u64) -> Result<(i64, i64), PreclaimError> {
        if bytes == 0 {
            return Ok((0, 0));
        }
        if self.fail_allocations.load(Ordering::Acquire) {
            return Err(PreclaimError::InjectedFailure);
        }
        #[cfg(feature = "testing")]
        if self.oom_failpoint.step() {
            return Err(PreclaimError::InjectedFailure);
        }
        if self.soft_limit_exceeded(bytes) {
            return Err(PreclaimError::BudgetExhausted);
        }
        let Ok(delta) = i64::try_from(bytes) else {
            return Err(PreclaimError::BudgetExhausted);
        };
        let Some(after_total) = self.cas_total_used(delta, bytes, false) else {
            return Err(PreclaimError::BudgetExhausted);
        };
        let after_nc = self
            .arb_non_cache_used
            .fetch_add(delta, Ordering::Relaxed)
            .saturating_add(delta);
        Ok((after_nc, after_total))
    }

    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn commit_arb_non_cache_claim(&self, after_nc: i64, after_total: i64) {
        if after_nc > 0 {
            self.peak_arb_non_cache
                .fetch_max(after_nc as u64, Ordering::Relaxed);
        }
        if after_total > 0 {
            self.peak_total
                .fetch_max(after_total as u64, Ordering::Relaxed);
        }
        self.observe_drift(after_total);
    }

    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn rollback_arb_non_cache_preclaim(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.arb_non_cache_used.fetch_sub(delta, Ordering::Relaxed);
        self.total_used.fetch_sub(delta, Ordering::Relaxed);
    }

    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn release_arb_non_cache(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.arb_non_cache_used.fetch_sub(delta, Ordering::Relaxed);
        let total = self
            .total_used
            .fetch_sub(delta, Ordering::Relaxed)
            .saturating_sub(delta);
        self.observe_drift(total);
    }

    /// Gap-free reclassification of `bytes` from `CacheSlab` (`used[Cache]`) to `WorkSlab`
    /// (`arb_non_cache_used`) without modifying `total_used`.
    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn reclassify_arb_cache_to_non_cache(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.used[MemoryClass::Cache.index()].fetch_sub(delta, Ordering::Relaxed);
        let after_nc = self
            .arb_non_cache_used
            .fetch_add(delta, Ordering::Relaxed)
            .saturating_add(delta);
        if after_nc > 0 {
            self.peak_arb_non_cache
                .fetch_max(after_nc as u64, Ordering::Relaxed);
        }
    }

    /// Gap-free atomic reclassification of `bytes` from `WorkSlab` (`arb_non_cache_used`) to
    /// `CacheSlab` (`used[Cache]`) without modifying `total_used`, enforcing `cache_ceiling`.
    #[cfg(feature = "std")]
    pub(super) fn try_reclassify_arb_non_cache_to_cache(&self, bytes: u64) -> bool {
        if bytes == 0 {
            return true;
        }
        let Ok(delta) = i64::try_from(bytes) else {
            return false;
        };
        let cap = if self.cache_ceiling == u64::MAX {
            u64::MAX
        } else {
            self.cache_ceiling
                .saturating_sub(self.pending_pressure_bytes.load(Ordering::Acquire))
        };
        let slot = &self.used[MemoryClass::Cache.index()];
        let after_cache = if cap == u64::MAX {
            slot.fetch_add(delta, Ordering::Relaxed)
                .saturating_add(delta)
        } else {
            let mut cur = slot.load(Ordering::Relaxed);
            loop {
                if clamp_non_neg(cur).saturating_add(bytes) > cap {
                    return false;
                }
                let Some(next) = cur.checked_add(delta) else {
                    return false;
                };
                match slot.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break next,
                    Err(actual) => cur = actual,
                }
            }
        };
        self.arb_non_cache_used.fetch_sub(delta, Ordering::Relaxed);
        if after_cache > 0 {
            self.peak[MemoryClass::Cache.index()].fetch_max(after_cache as u64, Ordering::Relaxed);
        }
        true
    }

    /// Adds `bytes` of transient pending pressure (saturating without wrap) and returns the exact
    /// delta added so drop subtracts the same amount.
    #[cfg(feature = "std")]
    pub(super) fn add_pending_pressure(&self, bytes: u64) -> u64 {
        if bytes == 0 {
            return 0;
        }
        let mut cur = self.pending_pressure_bytes.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(bytes);
            let delta = next - cur;
            match self.pending_pressure_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return delta,
                Err(actual) => cur = actual,
            }
        }
    }

    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn sub_pending_pressure(&self, added: u64) {
        if added > 0 {
            self.pending_pressure_bytes
                .fetch_sub(added, Ordering::AcqRel);
        }
    }
}
