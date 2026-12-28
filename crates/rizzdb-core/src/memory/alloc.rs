//! Audited per-collection `std::alloc::Allocator` and generic `GlobalAlloc` wrappers
//! (`ADR-0028`, `ADR-0113`).
//!
//! This module is the **sole** `#![allow(unsafe_code)]` file in the repository (enforced by
//! `cargo xtask check-disallowed`). Every `unsafe` block and `unsafe impl` carries an explicit
//! `SAFETY:` justification, delegates raw heap operations unchanged to `std::alloc::Global` or the
//! wrapped `GlobalAlloc`, never panics or unwinds across allocator boundaries, and accounts exact
//! `Layout::size()` deltas so live capacity tracking cannot drift on growth, shrink, or drop.
#![allow(unsafe_code)]

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::alloc::{AllocError, Allocator, Global, Layout};
use alloc::sync::Arc;
use core::fmt;
use core::ops::{Deref, DerefMut, Index, IndexMut};
use core::ptr::NonNull;
use core::slice::SliceIndex;
#[cfg(feature = "std")]
use std::io;

use crate::ctx::SharedResources;
use crate::error::{Error, Result};

use super::{MemoryClass, MemoryManager};

#[cfg(feature = "std")]
mod std_alloc {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering as StdOrdering};
    use std::alloc::{GlobalAlloc, Layout, System};

    // ---------------------------------------------------------------------------
    // Generic CountingAlloc<A> (ADR-0028, ADR-0113)
    // ---------------------------------------------------------------------------

    /// A `GlobalAlloc` wrapper that delegates unchanged to `A` (default [`System`]), counting exact
    /// live allocated bytes, a resettable peak watermark, and an optional one-shot hard cap
    /// (`ADR-0028`, `ADR-0113`).
    ///
    /// Generic over `A: GlobalAlloc` so binaries can swap the backing allocator without changing
    /// accounting or telemetry. Uses `std::sync::atomic::AtomicUsize` directly (never `loom` atomics)
    /// because a `GlobalAlloc` executes outside user scheduling models.
    #[derive(Debug)]
    pub struct CountingAlloc<A = System> {
        inner: A,
        live: AtomicUsize,
        peak: AtomicUsize,
        /// Encoded live byte ceiling: `0` means uncapped; `n > 0` means cap is `n - 1` bytes so
        /// `set_cap(Some(0))` enforces a real 0-byte ceiling.
        cap_plus_one: AtomicUsize,
    }

    impl Default for CountingAlloc<System> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CountingAlloc<System> {
        /// Creates a counting allocator backed by [`System`] with zero counts (for a `static`).
        #[must_use]
        pub const fn new() -> Self {
            Self::wrapping(System)
        }
    }

    impl<A> CountingAlloc<A> {
        /// Creates a counting allocator wrapping any `GlobalAlloc` `inner` with zero counts.
        #[must_use]
        pub const fn wrapping(inner: A) -> Self {
            Self {
                inner,
                live: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                cap_plus_one: AtomicUsize::new(0),
            }
        }

        /// Makes the first allocation that would take [`CountingAlloc::live`] past `cap` bytes fail
        /// (return null); that failure atomically disarms the cap so panic/abort reporting can still
        /// allocate. `None` removes the cap.
        pub fn set_cap(&self, cap: Option<usize>) {
            let encoded = match cap {
                None => 0,
                Some(c) => c.saturating_add(1),
            };
            self.cap_plus_one.store(encoded, StdOrdering::Release);
        }

        /// Returns whether adding `bytes > 0` would take live bytes past the cap; if so, atomically
        /// disarms the cap with CAS so only the tripping allocation fails and concurrent `set_cap`
        /// updates are never clobbered.
        #[inline]
        fn over_cap(&self, bytes: usize) -> bool {
            if bytes == 0 {
                return false;
            }
            let encoded = self.cap_plus_one.load(StdOrdering::Acquire);
            if encoded == 0 {
                return false;
            }
            let cap = encoded - 1;
            if self.live().saturating_add(bytes) <= cap {
                return false;
            }
            self.cap_plus_one
                .compare_exchange(encoded, 0, StdOrdering::AcqRel, StdOrdering::Relaxed)
                .is_ok()
        }

        /// Bytes currently allocated and not yet freed.
        #[inline]
        #[must_use]
        pub fn live(&self) -> usize {
            self.live.load(StdOrdering::Relaxed)
        }

        /// Highest [`CountingAlloc::live`] observed since the last [`CountingAlloc::reset_peak`].
        #[inline]
        #[must_use]
        pub fn peak(&self) -> usize {
            self.peak.load(StdOrdering::Relaxed)
        }

        /// Resets the peak watermark to the current live byte count.
        #[inline]
        pub fn reset_peak(&self) {
            self.peak.store(self.live(), StdOrdering::Relaxed);
        }

        #[inline]
        fn grew(&self, bytes: usize) {
            let now = self
                .live
                .fetch_add(bytes, StdOrdering::Relaxed)
                .wrapping_add(bytes);
            self.peak.fetch_max(now, StdOrdering::Relaxed);
            if ACTIVE_QUERY_SCOPES.load(StdOrdering::Relaxed) != 0 {
                record_query_alloc(bytes as u64);
            }
        }

        #[inline]
        fn shrank(&self, bytes: usize) {
            self.live.fetch_sub(bytes, StdOrdering::Relaxed);
            if ACTIVE_QUERY_SCOPES.load(StdOrdering::Relaxed) != 0 {
                record_query_dealloc(bytes as u64);
            }
        }
    }

    // ---------------------------------------------------------------------------
    // Per-query real allocation telemetry (QueryAllocScope / PauseScope; ADR-0113)
    // ---------------------------------------------------------------------------

    /// Global count of live [`QueryAllocScope`] guards across all threads. When `0`, [`CountingAlloc`]
    /// skips TLS access completely on a single relaxed atomic load.
    static ACTIVE_QUERY_SCOPES: AtomicUsize = AtomicUsize::new(0);

    /// Thread-local batch flush thresholds (16 KiB or 64 ops) so hot inner loops avoid per-allocation
    /// atomic RMW contention on the shared [`QueryAllocStats`] (`ADR-0113`).
    const QUERY_ALLOC_FLUSH_OPS: u64 = 64;
    const QUERY_ALLOC_FLUSH_BYTES: u64 = 16 * 1024;

    /// Point-in-time snapshot of real heap allocations observed for one query under [`CountingAlloc`]
    /// (`ADR-0113`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct QueryAllocSnapshot {
        /// Cumulative bytes allocated while the query's [`QueryAllocScope`] was active (unpaused).
        pub alloc_bytes: u64,
        /// Cumulative bytes deallocated while the query's [`QueryAllocScope`] was active (unpaused).
        pub dealloc_bytes: u64,
        /// Cumulative allocation calls (`alloc` / `alloc_zeroed` / growing `realloc`).
        pub alloc_count: u64,
        /// Signed net live byte delta (`alloc_bytes - dealloc_bytes`, may be negative if this query
        /// freed objects allocated before entering the scope).
        pub live_bytes: i64,
        /// Peak positive live byte watermark observed during the query (including intra-batch spikes).
        pub peak_live_bytes: u64,
    }

    /// Shared lock-free accumulator for real per-query allocation telemetry (`ADR-0113`).
    ///
    /// Wrapped in `Arc<QueryAllocStats>` so a connection thread and a background streaming worker
    /// thread (such as `rizzdb-server`'s `portal_stream`) attribute allocations to the same query.
    /// Uses `std::sync::atomic::*` directly because [`CountingAlloc`] executes outside `loom`.
    #[derive(Debug, Default)]
    pub struct QueryAllocStats {
        alloc_bytes: core::sync::atomic::AtomicU64,
        dealloc_bytes: core::sync::atomic::AtomicU64,
        alloc_count: core::sync::atomic::AtomicU64,
        live_bytes: core::sync::atomic::AtomicI64,
        peak_live_bytes: core::sync::atomic::AtomicU64,
    }

    impl QueryAllocStats {
        /// Creates a zeroed accumulator shared across one query's thread(s).
        #[must_use]
        pub fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        /// Flushes any pending thread-local batch on the calling thread and returns a snapshot of the
        /// accumulated real allocation telemetry.
        #[must_use]
        pub fn snapshot(&self) -> QueryAllocSnapshot {
            QueryAllocScope::flush_current();
            QueryAllocSnapshot {
                alloc_bytes: self.alloc_bytes.load(StdOrdering::Relaxed),
                dealloc_bytes: self.dealloc_bytes.load(StdOrdering::Relaxed),
                alloc_count: self.alloc_count.load(StdOrdering::Relaxed),
                live_bytes: self.live_bytes.load(StdOrdering::Relaxed),
                peak_live_bytes: self.peak_live_bytes.load(StdOrdering::Relaxed),
            }
        }

        fn flush_batch(
            &self,
            alloc_bytes: u64,
            dealloc_bytes: u64,
            alloc_count: u64,
            live_delta: i64,
            peak_delta: i64,
        ) {
            if alloc_bytes > 0 {
                self.alloc_bytes
                    .fetch_add(alloc_bytes, StdOrdering::Relaxed);
            }
            if dealloc_bytes > 0 {
                self.dealloc_bytes
                    .fetch_add(dealloc_bytes, StdOrdering::Relaxed);
            }
            if alloc_count > 0 {
                self.alloc_count
                    .fetch_add(alloc_count, StdOrdering::Relaxed);
            }
            let prev_live = if live_delta != 0 {
                self.live_bytes.fetch_add(live_delta, StdOrdering::Relaxed)
            } else {
                self.live_bytes.load(StdOrdering::Relaxed)
            };
            let batch_peak = prev_live.saturating_add(peak_delta.max(live_delta));
            if batch_peak > 0 {
                self.peak_live_bytes
                    .fetch_max(batch_peak as u64, StdOrdering::Relaxed);
            }
        }
    }

    struct QueryAllocTls {
        active: Option<Arc<QueryAllocStats>>,
        paused: u32,
        pending_alloc_bytes: u64,
        pending_dealloc_bytes: u64,
        pending_alloc_count: u64,
        pending_live_delta: i64,
        pending_peak_delta: i64,
    }

    impl QueryAllocTls {
        const fn new() -> Self {
            Self {
                active: None,
                paused: 0,
                pending_alloc_bytes: 0,
                pending_dealloc_bytes: 0,
                pending_alloc_count: 0,
                pending_live_delta: 0,
                pending_peak_delta: 0,
            }
        }

        fn flush(&mut self) {
            if let Some(stats) = &self.active
                && (self.pending_alloc_bytes != 0
                    || self.pending_dealloc_bytes != 0
                    || self.pending_alloc_count != 0
                    || self.pending_live_delta != 0)
            {
                stats.flush_batch(
                    self.pending_alloc_bytes,
                    self.pending_dealloc_bytes,
                    self.pending_alloc_count,
                    self.pending_live_delta,
                    self.pending_peak_delta,
                );
            }
            self.pending_alloc_bytes = 0;
            self.pending_dealloc_bytes = 0;
            self.pending_alloc_count = 0;
            self.pending_live_delta = 0;
            self.pending_peak_delta = 0;
        }

        #[inline]
        fn maybe_flush(&mut self) {
            if self.pending_alloc_count >= QUERY_ALLOC_FLUSH_OPS
                || self
                    .pending_alloc_bytes
                    .saturating_add(self.pending_dealloc_bytes)
                    >= QUERY_ALLOC_FLUSH_BYTES
            {
                self.flush();
            }
        }
    }

    // thread-local: per-thread CountingAlloc query telemetry observer; holds no SQL or transaction state and is RAII-cleared on drop (ADR-0080, ADR-0113)
    thread_local! {
        static QUERY_ALLOC_REENTRANT: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
        static QUERY_ALLOC_SLOT: core::cell::UnsafeCell<QueryAllocTls> = const { core::cell::UnsafeCell::new(QueryAllocTls::new()) };
    }

    struct QueryAllocReentrantReset;

    impl Drop for QueryAllocReentrantReset {
        #[inline]
        fn drop(&mut self) {
            let _ = QUERY_ALLOC_REENTRANT.try_with(|flag| flag.set(false));
        }
    }

    /// Runs `f` on the current thread's [`QueryAllocTls`] while preventing allocator re-entrancy
    /// (e.g., during TLS init or `Arc` drop) and handling thread teardown without panicking.
    #[inline]
    fn with_tls_slot<R>(f: impl FnOnce(&mut QueryAllocTls) -> R) -> Option<R> {
        let entered = QUERY_ALLOC_REENTRANT
            .try_with(|flag| {
                if flag.get() {
                    false
                } else {
                    flag.set(true);
                    true
                }
            })
            .unwrap_or(false);
        if !entered {
            return None;
        }
        let _reset = QueryAllocReentrantReset;
        QUERY_ALLOC_SLOT
            .try_with(|cell| {
                // SAFETY: `QUERY_ALLOC_REENTRANT` is `true` for the entire execution of `f` on this
                // thread, preventing any nested call from reaching `cell.get()` while `&mut QueryAllocTls`
                // is live; `thread_local!` guarantees single-thread access.
                let slot = unsafe { &mut *cell.get() };
                f(slot)
            })
            .ok()
    }

    #[inline]
    fn record_query_alloc(bytes: u64) {
        let _ = with_tls_slot(|slot| {
            if slot.paused != 0 || slot.active.is_none() {
                return;
            }
            slot.pending_alloc_bytes = slot.pending_alloc_bytes.saturating_add(bytes);
            slot.pending_alloc_count = slot.pending_alloc_count.saturating_add(1);
            let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
            slot.pending_live_delta = slot.pending_live_delta.saturating_add(delta);
            if slot.pending_live_delta > slot.pending_peak_delta {
                slot.pending_peak_delta = slot.pending_live_delta;
            }
            slot.maybe_flush();
        });
    }

    #[inline]
    fn record_query_dealloc(bytes: u64) {
        let _ = with_tls_slot(|slot| {
            if slot.paused != 0 || slot.active.is_none() {
                return;
            }
            slot.pending_dealloc_bytes = slot.pending_dealloc_bytes.saturating_add(bytes);
            let delta = i64::try_from(bytes).unwrap_or(i64::MAX);
            slot.pending_live_delta = slot.pending_live_delta.saturating_sub(delta);
            slot.maybe_flush();
        });
    }

    /// RAII guard attaching a [`QueryAllocStats`] accumulator to the current thread so
    /// [`CountingAlloc`] attributes real heap allocations/deallocations to this query (`ADR-0113`).
    ///
    /// Nesting is supported: dropping an inner scope flushes its batch and restores the outer scope.
    /// Intentionally `!Send + !Sync` so a guard always restores the thread that entered it.
    pub struct QueryAllocScope {
        prev: Option<Arc<QueryAllocStats>>,
        _not_send: core::marker::PhantomData<*mut ()>,
    }

    impl QueryAllocScope {
        /// Enters a per-query allocation telemetry scope on the current thread.
        #[must_use]
        pub fn enter(stats: Arc<QueryAllocStats>) -> Self {
            ACTIVE_QUERY_SCOPES.fetch_add(1, StdOrdering::Relaxed);
            let prev = with_tls_slot(|slot| {
                slot.flush();
                slot.active.replace(stats)
            })
            .flatten();
            Self {
                prev,
                _not_send: core::marker::PhantomData,
            }
        }

        /// Returns a clone of the currently active thread-local [`QueryAllocStats`], if any (used to
        /// propagate attribution into worker threads such as streaming portals).
        #[must_use]
        pub fn current() -> Option<Arc<QueryAllocStats>> {
            if ACTIVE_QUERY_SCOPES.load(StdOrdering::Relaxed) == 0 {
                return None;
            }
            with_tls_slot(|slot| slot.active.clone()).flatten()
        }

        /// Temporarily pauses per-query allocation attribution on the current thread until the
        /// returned guard drops (used around shared `BlockCache` / `RowCache` allocations/evictions).
        #[inline]
        #[must_use]
        pub fn pause() -> QueryAllocPauseGuard {
            if ACTIVE_QUERY_SCOPES.load(StdOrdering::Relaxed) == 0 {
                return QueryAllocPauseGuard {
                    active: false,
                    _not_send: core::marker::PhantomData,
                };
            }
            let active = with_tls_slot(|slot| {
                slot.paused = slot.paused.saturating_add(1);
                true
            })
            .unwrap_or(false);
            QueryAllocPauseGuard {
                active,
                _not_send: core::marker::PhantomData,
            }
        }

        /// Flushes any batched thread-local counts into the active [`QueryAllocStats`].
        pub fn flush_current() {
            if ACTIVE_QUERY_SCOPES.load(StdOrdering::Relaxed) == 0 {
                return;
            }
            let _ = with_tls_slot(QueryAllocTls::flush);
        }
    }

    impl Drop for QueryAllocScope {
        fn drop(&mut self) {
            let prev = self.prev.take();
            // Drop the replaced `Arc` outside the re-entrancy guard after restoring `prev`.
            let dropped = with_tls_slot(|slot| {
                slot.flush();
                core::mem::replace(&mut slot.active, prev)
            })
            .flatten();
            ACTIVE_QUERY_SCOPES.fetch_sub(1, StdOrdering::Relaxed);
            drop(dropped);
        }
    }

    /// RAII guard returned by [`QueryAllocScope::pause`] that suspends per-query attribution around
    /// shared cache mutations (`ADR-0113`). Intentionally `!Send + !Sync`.
    pub struct QueryAllocPauseGuard {
        active: bool,
        _not_send: core::marker::PhantomData<*mut ()>,
    }

    impl Drop for QueryAllocPauseGuard {
        #[inline]
        fn drop(&mut self) {
            if self.active {
                let _ = with_tls_slot(|slot| {
                    slot.paused = slot.paused.saturating_sub(1);
                });
            }
        }
    }

    // SAFETY: Every method forwards its arguments unchanged to `self.inner`, which upholds the
    // `GlobalAlloc` contract, and returns `self.inner`'s result; counting touches only lock-free
    // atomics and re-entrancy-guarded thread-local batching, and never unwinds.
    unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAlloc<A> {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if self.over_cap(layout.size()) {
                return core::ptr::null_mut();
            }
            // SAFETY: Caller upholds `GlobalAlloc::alloc`'s non-zero layout precondition.
            let ptr = unsafe { self.inner.alloc(layout) };
            if !ptr.is_null() {
                self.grew(layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // Subtract before returning the block to `self.inner` so another thread reusing the freed
            // block cannot transiently double-count it in `live`/`peak`.
            self.shrank(layout.size());
            // SAFETY: `ptr` was allocated by `self.inner` with `layout` per caller contract.
            unsafe { self.inner.dealloc(ptr, layout) };
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if self.over_cap(layout.size()) {
                return core::ptr::null_mut();
            }
            // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed`'s non-zero layout precondition.
            let ptr = unsafe { self.inner.alloc_zeroed(layout) };
            if !ptr.is_null() {
                self.grew(layout.size());
            }
            ptr
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if new_size > layout.size() && self.over_cap(new_size - layout.size()) {
                return core::ptr::null_mut();
            }
            // SAFETY: `ptr` was allocated by `self.inner` with `layout` and `new_size` meets the
            // `GlobalAlloc::realloc` contract.
            let new_ptr = unsafe { self.inner.realloc(ptr, layout, new_size) };
            if !new_ptr.is_null() {
                let old = layout.size();
                if new_size > old {
                    self.grew(new_size - old);
                } else if new_size < old {
                    self.shrank(old - new_size);
                }
            }
            new_ptr
        }
    }
} // mod std_alloc

#[cfg(feature = "std")]
pub use std_alloc::{
    CountingAlloc, QueryAllocPauseGuard, QueryAllocScope, QueryAllocSnapshot, QueryAllocStats,
};

// ---------------------------------------------------------------------------
// AccountingAlloc (eviction / backpressure classes; infallible Global forward)
// ---------------------------------------------------------------------------

/// Per-collection [`Allocator`] that delegates unconditionally to [`Global`] while atomically
/// accounting exact `Layout::size()` deltas into a [`MemoryManager`] class (`ADR-0113`).
///
/// Intended for eviction/backpressure classes (`Cache`, `WriteBuffer`, `IndexDelta`) where
/// infallible `Vec::push` must never abort on share pressure; eviction or writer slowdown brakes
/// memory externally based on the tracked totals.
#[derive(Clone, Debug)]
pub struct AccountingAlloc {
    manager: Arc<MemoryManager>,
    class: MemoryClass,
}

impl AccountingAlloc {
    /// Creates an accounting allocator charging `class` in `manager`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self { manager, class }
    }

    /// Returns the owning [`MemoryManager`].
    #[inline]
    #[must_use]
    pub fn manager(&self) -> &Arc<MemoryManager> {
        &self.manager
    }

    /// Returns the charged [`MemoryClass`].
    #[inline]
    #[must_use]
    pub const fn class(&self) -> MemoryClass {
        self.class
    }

    #[inline]
    fn record_add(&self, bytes: usize) {
        if bytes > 0 {
            self.manager.add_bytes(self.class, bytes as u64);
        }
    }

    #[inline]
    fn record_sub(&self, bytes: usize) {
        if bytes > 0 {
            self.manager.sub_bytes(self.class, bytes as u64);
        }
    }
}

// SAFETY: Every allocation, reallocation, and deallocation delegates unchanged to `Global`.
// Cloning `AccountingAlloc` preserves both `Global` and the same `Arc<MemoryManager>` +
// `MemoryClass`, so memory allocated through one handle may be deallocated through any clone.
// Accounting uses only lock-free atomics and never unwinds.
unsafe impl Allocator for AccountingAlloc {
    fn allocate(&self, layout: Layout) -> core::result::Result<NonNull<[u8]>, AllocError> {
        let ptr = Global.allocate(layout)?;
        self.record_add(layout.size());
        Ok(ptr)
    }

    fn allocate_zeroed(&self, layout: Layout) -> core::result::Result<NonNull<[u8]>, AllocError> {
        let ptr = Global.allocate_zeroed(layout)?;
        self.record_add(layout.size());
        Ok(ptr)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: `ptr` was allocated by `Global` with `layout` per caller contract.
        unsafe { Global.deallocate(ptr, layout) };
        self.record_sub(layout.size());
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> core::result::Result<NonNull<[u8]>, AllocError> {
        // SAFETY: Caller upholds `Allocator::grow` preconditions (`new_layout.size() >= old_layout.size()`).
        let new_ptr = unsafe { Global.grow(ptr, old_layout, new_layout) }?;
        self.record_add(new_layout.size().saturating_sub(old_layout.size()));
        Ok(new_ptr)
    }

    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> core::result::Result<NonNull<[u8]>, AllocError> {
        // SAFETY: Caller upholds `Allocator::grow_zeroed` preconditions.
        let new_ptr = unsafe { Global.grow_zeroed(ptr, old_layout, new_layout) }?;
        self.record_add(new_layout.size().saturating_sub(old_layout.size()));
        Ok(new_ptr)
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> core::result::Result<NonNull<[u8]>, AllocError> {
        // SAFETY: Caller upholds `Allocator::shrink` preconditions (`new_layout.size() <= old_layout.size()`).
        let new_ptr = unsafe { Global.shrink(ptr, old_layout, new_layout) }?;
        self.record_sub(old_layout.size().saturating_sub(new_layout.size()));
        Ok(new_ptr)
    }
}

// ---------------------------------------------------------------------------
// Private BoundedAlloc (enforces caps; never exposed on raw Vec<T, BoundedAlloc>)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum BoundedBacking {
    Manager {
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    },
    Query(SharedResources),
}

/// Private bounded [`Allocator`] enforcing [`MemoryManager::try_claim_bounded`] or
/// [`SharedResources`] before delegating to [`Global`].
///
/// Kept strictly private to `memory::alloc` (`ADR-0113`) so callers can only allocate through
/// [`TrackedVec`] / [`TrackedBuf`]'s fallible APIs and can never accidentally abort the process
/// via infallible `Vec::push`.
#[derive(Clone, Debug)]
struct BoundedAlloc {
    backing: BoundedBacking,
}

impl BoundedAlloc {
    fn from_manager(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            backing: BoundedBacking::Manager { manager, class },
        }
    }

    fn from_resources(res: SharedResources) -> Self {
        Self {
            backing: BoundedBacking::Query(res),
        }
    }

    #[inline]
    fn no_unwind<R>(f: impl FnOnce() -> R) -> Option<R> {
        #[cfg(feature = "std")]
        {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok()
        }
        #[cfg(not(feature = "std"))]
        {
            Some(f())
        }
    }

    #[inline]
    fn try_claim(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        match &self.backing {
            BoundedBacking::Manager { manager, class } => {
                // Guard against a panicking `ProcessAllocatedHook` unwinding across `Allocator`.
                Self::no_unwind(|| manager.try_claim_bounded(*class, bytes as u64)) == Some(true)
            }
            BoundedBacking::Query(res) => {
                if !res.is_some() {
                    return true;
                }
                // Guard against a panicking `Resources` impl unwinding across `Allocator`.
                matches!(
                    Self::no_unwind(|| res.get().try_reserve(bytes)),
                    Some(Ok(true))
                )
            }
        }
    }

    /// Triggers cache/soft-limit reclamation outside `Allocator::allocate` when a Manager-backed
    /// reservation fails under a soft process limit or `MemoryClass::Cache`, matching
    /// `MemoryManager::try_reserve`.
    fn try_reclaim_for(&self, requested: usize) -> bool {
        match &self.backing {
            BoundedBacking::Manager { manager, class } => {
                let bytes = requested as u64;
                let soft_exceeded = manager.soft_limit_exceeded(bytes);
                if soft_exceeded || *class == MemoryClass::Cache {
                    if soft_exceeded {
                        manager.reclaim_for_soft_limit(bytes);
                    } else {
                        manager.reclaim();
                    }
                    return true;
                }
                false
            }
            BoundedBacking::Query(_) => false,
        }
    }

    #[inline]
    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        match &self.backing {
            BoundedBacking::Manager { manager, class } => {
                manager.sub_bytes(*class, bytes as u64);
            }
            BoundedBacking::Query(res) => {
                if res.is_some() {
                    // Never unwind after `Global.shrink` / `Global.deallocate` has freed the old
                    // block — unwinding across `Allocator::shrink` would cause UAF/double-free.
                    let _ = Self::no_unwind(|| res.get().release(bytes));
                }
            }
        }
    }

    #[inline]
    fn check_cancel(&self) -> Result<()> {
        match &self.backing {
            BoundedBacking::Manager { .. } => Ok(()),
            BoundedBacking::Query(res) => res.check_cancel(),
        }
    }

    #[cold]
    fn budget_error(&self, requested_bytes: usize) -> Error {
        // Surface cooperative cancellation ahead of `MemoryBudgetExceeded` when a query was
        // cancelled concurrently with a growth attempt.
        if let Err(cancel_err) = self.check_cancel() {
            return cancel_err;
        }
        match &self.backing {
            BoundedBacking::Manager { manager, class } => {
                manager.budget_exceeded_error(*class, requested_bytes as u64)
            }
            BoundedBacking::Query(res) => {
                let budget = if res.is_some() {
                    res.get().remaining_bytes().unwrap_or(0)
                } else {
                    0
                };
                Error::MemoryBudgetExceeded {
                    used: requested_bytes,
                    budget,
                }
            }
        }
    }
}

// SAFETY: Every allocation, reallocation, and deallocation delegates unchanged to `Global`.
// Cloning `BoundedAlloc` preserves both `Global` and the identical backing ledger (`Arc<MemoryManager>`
// + `MemoryClass` or `SharedResources`), so blocks allocated through one clone may be freed
// through any clone. On `Global` failure after a claim, the exact claimed delta is immediately
// rolled back; no path unwinds.
unsafe impl Allocator for BoundedAlloc {
    fn allocate(&self, layout: Layout) -> core::result::Result<NonNull<[u8]>, AllocError> {
        let size = layout.size();
        if size > 0 && !self.try_claim(size) {
            return Err(AllocError);
        }
        match Global.allocate(layout) {
            Ok(ptr) => Ok(ptr),
            Err(e) => {
                self.release(size);
                Err(e)
            }
        }
    }

    fn allocate_zeroed(&self, layout: Layout) -> core::result::Result<NonNull<[u8]>, AllocError> {
        let size = layout.size();
        if size > 0 && !self.try_claim(size) {
            return Err(AllocError);
        }
        match Global.allocate_zeroed(layout) {
            Ok(ptr) => Ok(ptr),
            Err(e) => {
                self.release(size);
                Err(e)
            }
        }
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: `ptr` was allocated by `Global` with `layout` per caller contract.
        unsafe { Global.deallocate(ptr, layout) };
        self.release(layout.size());
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> core::result::Result<NonNull<[u8]>, AllocError> {
        let delta = new_layout.size().saturating_sub(old_layout.size());
        if delta > 0 && !self.try_claim(delta) {
            return Err(AllocError);
        }
        // SAFETY: Caller upholds `Allocator::grow` preconditions.
        match unsafe { Global.grow(ptr, old_layout, new_layout) } {
            Ok(new_ptr) => Ok(new_ptr),
            Err(e) => {
                self.release(delta);
                Err(e)
            }
        }
    }

    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> core::result::Result<NonNull<[u8]>, AllocError> {
        let delta = new_layout.size().saturating_sub(old_layout.size());
        if delta > 0 && !self.try_claim(delta) {
            return Err(AllocError);
        }
        // SAFETY: Caller upholds `Allocator::grow_zeroed` preconditions.
        match unsafe { Global.grow_zeroed(ptr, old_layout, new_layout) } {
            Ok(new_ptr) => Ok(new_ptr),
            Err(e) => {
                self.release(delta);
                Err(e)
            }
        }
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> core::result::Result<NonNull<[u8]>, AllocError> {
        // SAFETY: Caller upholds `Allocator::shrink` preconditions (`new_layout.size() <= old_layout.size()`).
        let new_ptr = unsafe { Global.shrink(ptr, old_layout, new_layout) }?;
        self.release(old_layout.size().saturating_sub(new_layout.size()));
        Ok(new_ptr)
    }
}

// ---------------------------------------------------------------------------
// Safe fallible-only TrackedVec<T> & TrackedBuf (ADR-0113)
// ---------------------------------------------------------------------------

/// A heap vector backed by a bounded per-collection [`Allocator`] (`ADR-0113`).
///
/// Only fallible growth operations are exposed (`try_with_capacity`, `try_reserve`,
/// `try_reserve_exact`, `try_push`, `try_extend_from_slice`, `try_resize`, plus `*_or_full`
/// spillable variants), so hitting a memory budget cleanly returns
/// [`Error::MemoryBudgetExceeded`] (or `Ok(false)` to trigger spill) instead of aborting.
pub struct TrackedVec<T> {
    inner: Vec<T, BoundedAlloc>,
}

impl<T> TrackedVec<T> {
    /// Creates an empty vector bounded by `class`'s fixed share and `total_budget` in `manager`.
    /// Does not allocate until elements are reserved or pushed.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: Vec::new_in(BoundedAlloc::from_manager(manager, class)),
        }
    }

    /// Creates an empty vector bounded by a statement's [`SharedResources`] (`QueryMemoryPool`).
    /// Does not allocate until elements are reserved or pushed.
    #[must_use]
    pub fn new_query(res: SharedResources) -> Self {
        Self {
            inner: Vec::new_in(BoundedAlloc::from_resources(res)),
        }
    }

    /// Creates an empty unbounded tracked vector (backed by an empty [`SharedResources`]), useful
    /// when deterministic layout/API is desired outside a budgeted query or engine manager.
    #[must_use]
    pub fn new_unbounded() -> Self {
        Self::new_query(SharedResources::default())
    }

    /// Creates a vector with at least `capacity` elements reserved against `manager` / `class`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryBudgetExceeded`] when reserving `capacity` exceeds the budget.
    pub fn try_with_capacity(
        capacity: usize,
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self> {
        let mut v = Self::new(manager, class);
        v.try_reserve_exact(capacity)?;
        Ok(v)
    }

    /// Creates a query-bounded vector with at least `capacity` elements reserved against `res`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_with_capacity_query(capacity: usize, res: SharedResources) -> Result<Self> {
        let mut v = Self::new_query(res);
        v.try_reserve_exact(capacity)?;
        Ok(v)
    }

    /// Creates an empty vector sharing the same budget ledger as `self`.
    #[must_use]
    pub fn new_empty_like(&self) -> Self {
        Self {
            inner: Vec::new_in(self.inner.allocator().clone()),
        }
    }

    #[inline]
    fn reserve_growth_bytes(&self, additional: usize, exact: bool) -> usize {
        let elem = core::mem::size_of::<T>();
        if elem == 0 {
            return 0;
        }
        let old_cap = self.inner.capacity();
        let required_cap = self.inner.len().saturating_add(additional);
        if required_cap <= old_cap {
            return 0;
        }
        let target_cap = if exact {
            required_cap
        } else {
            // Match `alloc::raw_vec` amortized doubling so soft-limit reclamation and error
            // diagnostics request the full allocation delta `BoundedAlloc::grow` needs.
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
        target_cap.saturating_sub(old_cap).saturating_mul(elem)
    }

    /// Reserves capacity for at least `additional` more elements, failing cleanly on cap breach.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_reserve(&mut self, additional: usize) -> Result<()> {
        self.inner.allocator().check_cancel()?;
        if self.inner.try_reserve(additional).is_ok() {
            return Ok(());
        }
        let delta = self.reserve_growth_bytes(additional, false);
        if self.inner.allocator().try_reclaim_for(delta)
            && self.inner.try_reserve(additional).is_ok()
        {
            return Ok(());
        }
        Err(self.inner.allocator().budget_error(delta))
    }

    /// Reserves the minimum capacity for `additional` more elements, failing cleanly on cap breach.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<()> {
        self.inner.allocator().check_cancel()?;
        if self.inner.try_reserve_exact(additional).is_ok() {
            return Ok(());
        }
        let delta = self.reserve_growth_bytes(additional, true);
        if self.inner.allocator().try_reclaim_for(delta)
            && self.inner.try_reserve_exact(additional).is_ok()
        {
            return Ok(());
        }
        Err(self.inner.allocator().budget_error(delta))
    }

    /// Attempts to reserve capacity for `additional` more elements: returns `Ok(true)` on success,
    /// `Ok(false)` when the memory budget would be exceeded (signaling a spillable operator to
    /// flush/spill), or `Err(QueryCancelled)` if cancelled.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] when the query was cancelled.
    pub fn try_reserve_or_full(&mut self, additional: usize) -> Result<bool> {
        self.inner.allocator().check_cancel()?;
        if self.inner.try_reserve(additional).is_ok() {
            return Ok(true);
        }
        let delta = self.reserve_growth_bytes(additional, false);
        if self.inner.allocator().try_reclaim_for(delta)
            && self.inner.try_reserve(additional).is_ok()
        {
            return Ok(true);
        }
        self.inner.allocator().check_cancel()?;
        Ok(false)
    }

    /// Appends `value`, growing fallibly if needed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_push(&mut self, value: T) -> Result<()> {
        if self.inner.len() == self.inner.capacity() {
            self.try_reserve(1)?;
        }
        self.inner.push(value);
        Ok(())
    }

    /// Appends `value` if capacity is available or can grow within budget; returns `Ok(true)` if
    /// pushed or `Ok(false)` (leaving `self` unchanged) if budget is full.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] when the query was cancelled.
    #[inline]
    pub fn try_push_or_full(&mut self, value: T) -> Result<bool> {
        if self.inner.len() == self.inner.capacity() && !self.try_reserve_or_full(1)? {
            return Ok(false);
        }
        self.inner.push(value);
        Ok(true)
    }

    /// Appends all elements from `slice`, growing fallibly if needed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_extend_from_slice(&mut self, slice: &[T]) -> Result<()>
    where
        T: Clone,
    {
        if slice.is_empty() {
            return Ok(());
        }
        self.try_reserve(slice.len())?;
        self.inner.extend_from_slice(slice);
        Ok(())
    }

    /// Appends all elements from `slice` if budget permits; returns `Ok(false)` (unchanged) if full.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] when the query was cancelled.
    pub fn try_extend_from_slice_or_full(&mut self, slice: &[T]) -> Result<bool>
    where
        T: Clone,
    {
        if slice.is_empty() {
            return Ok(true);
        }
        if !self.try_reserve_or_full(slice.len())? {
            return Ok(false);
        }
        self.inner.extend_from_slice(slice);
        Ok(true)
    }

    /// Resizes the vector to `new_len`, filling new slots with clones of `value`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_resize(&mut self, new_len: usize, value: T) -> Result<()>
    where
        T: Clone,
    {
        if let Some(additional) = new_len.checked_sub(self.inner.len())
            && additional > 0
        {
            self.try_reserve(additional)?;
        }
        self.inner.resize(new_len, value);
        Ok(())
    }

    /// Resizes the vector to `new_len`, filling new slots by calling `f`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_resize_with<F: FnMut() -> T>(&mut self, new_len: usize, f: F) -> Result<()> {
        if let Some(additional) = new_len.checked_sub(self.inner.len())
            && additional > 0
        {
            self.try_reserve(additional)?;
        }
        self.inner.resize_with(new_len, f);
        Ok(())
    }

    /// Fallibly clones `self` under the same budget ledger.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_clone(&self) -> Result<Self>
    where
        T: Clone,
    {
        let mut out = self.new_empty_like();
        out.try_reserve_exact(self.len())?;
        out.inner.extend_from_slice(&self.inner);
        Ok(out)
    }

    /// Number of elements.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the vector contains zero elements.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Current allocated capacity in elements.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Exact heap bytes currently accounted by this vector's backing allocation.
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.inner
            .capacity()
            .saturating_mul(core::mem::size_of::<T>())
    }

    /// Immutable slice view.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        self.inner.as_slice()
    }

    /// Mutable slice view.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        self.inner.as_mut_slice()
    }

    /// Clears all elements without releasing backing capacity (retained capacity stays accounted).
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Shortens the vector to at most `len` elements without releasing backing capacity.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.inner.truncate(len);
    }

    /// Removes and returns the last element, or `None` if empty.
    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        self.inner.pop()
    }

    /// Removes an element by swapping in the last element.
    #[inline]
    pub fn swap_remove(&mut self, index: usize) -> T {
        self.inner.swap_remove(index)
    }

    /// Retains only elements matching `f`.
    #[inline]
    pub fn retain<F: FnMut(&T) -> bool>(&mut self, f: F) {
        self.inner.retain(f);
    }

    /// Shrinks backing capacity to fit `self.len()`, releasing freed bytes back to the manager
    /// without ever calling `handle_alloc_error` on allocation failure.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.shrink_to(0);
    }

    /// Shrinks backing capacity to at least `min_capacity`, releasing excess bytes back to the
    /// manager without ever aborting via `handle_alloc_error`.
    ///
    /// When the target capacity is `0` (`self.is_empty()` and `min_capacity == 0`), `Vec`'s
    /// deallocation-only path releases the allocation immediately with zero temporary overlap.
    /// Otherwise, shrinking allocates a fresh exact-capacity buffer fallibly and moves elements
    /// into it, leaving `self` intact if the budget cannot hold temporary overlap.
    pub fn shrink_to(&mut self, min_capacity: usize) {
        let target = self.inner.len().max(min_capacity);
        if target >= self.inner.capacity() {
            return;
        }
        if target == 0 {
            // `len == 0` and `target == 0` takes `RawVec`'s deallocate-only branch (infallible).
            self.inner.shrink_to_fit();
            return;
        }
        let mut fresh = Vec::new_in(self.inner.allocator().clone());
        if fresh.try_reserve_exact(target).is_ok() {
            let old = core::mem::replace(&mut self.inner, fresh);
            // `fresh` already has `capacity >= target >= old.len()`, so `extend` cannot allocate.
            self.inner.extend(old);
        }
    }

    /// Clears elements and releases the entire backing allocation immediately back to the manager.
    #[inline]
    pub fn clear_and_release(&mut self) {
        self.inner.clear();
        self.inner.shrink_to_fit();
    }
}

impl<T: fmt::Debug> fmt::Debug for TrackedVec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.as_slice().fmt(f)
    }
}

impl<T> Deref for TrackedVec<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        self.inner.as_slice()
    }
}

impl<T> DerefMut for TrackedVec<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        self.inner.as_mut_slice()
    }
}

impl<T, I: SliceIndex<[T]>> Index<I> for TrackedVec<T> {
    type Output = I::Output;

    #[inline]
    fn index(&self, index: I) -> &Self::Output {
        Index::index(self.as_slice(), index)
    }
}

impl<T, I: SliceIndex<[T]>> IndexMut<I> for TrackedVec<T> {
    #[inline]
    fn index_mut(&mut self, index: I) -> &mut Self::Output {
        IndexMut::index_mut(self.as_mut_slice(), index)
    }
}

impl<T: PartialEq> PartialEq for TrackedVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: PartialEq> PartialEq<[T]> for TrackedVec<T> {
    fn eq(&self, other: &[T]) -> bool {
        self.as_slice() == other
    }
}

impl<T: Eq> Eq for TrackedVec<T> {}

impl<'a, T> IntoIterator for &'a TrackedVec<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.inner.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut TrackedVec<T> {
    type Item = &'a mut T;
    type IntoIter = core::slice::IterMut<'a, T>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.inner.iter_mut()
    }
}

/// Private UTF-8 invariant core for [`super::TrackedString`] keeping the sole `from_utf8_unchecked`
/// call inside `memory/alloc.rs` (`ADR-0113`).
pub(super) struct TrackedUtf8 {
    bytes: TrackedVec<u8>,
}

impl TrackedUtf8 {
    #[inline]
    pub(super) fn from_empty(bytes: TrackedVec<u8>) -> Self {
        assert!(
            bytes.is_empty(),
            "TrackedUtf8::from_empty requires an empty buffer"
        );
        Self { bytes }
    }

    pub(super) fn from_utf8(
        bytes: TrackedVec<u8>,
    ) -> core::result::Result<Self, (TrackedVec<u8>, core::str::Utf8Error)> {
        match core::str::from_utf8(bytes.as_slice()) {
            Ok(_) => Ok(Self { bytes }),
            Err(err) => Err((bytes, err)),
        }
    }

    #[inline]
    pub(super) fn as_str(&self) -> &str {
        // SAFETY: `TrackedUtf8` only accepts empty buffers, UTF-8 validated buffers, `&str`
        // appends, and char-boundary truncations/pops, so `self.bytes` is always valid UTF-8.
        unsafe { core::str::from_utf8_unchecked(self.bytes.as_slice()) }
    }

    #[inline]
    pub(super) fn as_bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.bytes.len()
    }

    #[inline]
    pub(super) fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.bytes.allocated_bytes()
    }

    #[inline]
    pub(super) fn try_reserve(&mut self, additional: usize) -> Result<()> {
        self.bytes.try_reserve(additional)
    }

    #[inline]
    pub(super) fn try_reserve_exact(&mut self, additional: usize) -> Result<()> {
        self.bytes.try_reserve_exact(additional)
    }

    #[inline]
    pub(super) fn try_reserve_or_full(&mut self, additional: usize) -> Result<bool> {
        self.bytes.try_reserve_or_full(additional)
    }

    #[inline]
    pub(super) fn try_push_str(&mut self, s: &str) -> Result<()> {
        self.bytes.try_extend_from_slice(s.as_bytes())
    }

    #[inline]
    pub(super) fn try_push_str_or_full(&mut self, s: &str) -> Result<bool> {
        self.bytes.try_extend_from_slice_or_full(s.as_bytes())
    }

    #[inline]
    pub(super) fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            bytes: self.bytes.try_clone()?,
        })
    }

    #[inline]
    pub(super) fn clear(&mut self) {
        self.bytes.clear();
    }

    #[inline]
    pub(super) fn truncate(&mut self, new_len: usize) {
        if new_len < self.bytes.len() {
            assert!(self.as_str().is_char_boundary(new_len));
            self.bytes.truncate(new_len);
        }
    }

    #[inline]
    pub(super) fn pop(&mut self) -> Option<char> {
        let ch = self.as_str().chars().next_back()?;
        let new_len = self.bytes.len() - ch.len_utf8();
        self.bytes.truncate(new_len);
        Some(ch)
    }

    #[inline]
    pub(super) fn shrink_to_fit(&mut self) {
        self.bytes.shrink_to_fit();
    }

    #[inline]
    pub(super) fn clear_and_release(&mut self) {
        self.bytes.clear_and_release();
    }

    #[inline]
    pub(super) fn into_bytes(self) -> TrackedVec<u8> {
        self.bytes
    }
}

/// Safe fallible-only byte buffer backed by a bounded per-collection [`Allocator`] (`ADR-0113`).
pub struct TrackedBuf {
    inner: TrackedVec<u8>,
}

impl TrackedBuf {
    /// Creates an empty byte buffer bounded by `manager` / `class`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: TrackedVec::new(manager, class),
        }
    }

    /// Creates an empty byte buffer bounded by a statement's [`SharedResources`].
    #[must_use]
    pub fn new_query(res: SharedResources) -> Self {
        Self {
            inner: TrackedVec::new_query(res),
        }
    }

    /// Creates a byte buffer with `capacity` bytes reserved against `manager` / `class`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryBudgetExceeded`] when reserving `capacity` exceeds the budget.
    pub fn try_with_capacity(
        capacity: usize,
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self> {
        Ok(Self {
            inner: TrackedVec::try_with_capacity(capacity, manager, class)?,
        })
    }

    /// Creates a query-bounded byte buffer with `capacity` bytes reserved against `res`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_with_capacity_query(capacity: usize, res: SharedResources) -> Result<Self> {
        Ok(Self {
            inner: TrackedVec::try_with_capacity_query(capacity, res)?,
        })
    }

    /// Reserves capacity for at least `additional` more bytes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_reserve(&mut self, additional: usize) -> Result<()> {
        self.inner.try_reserve(additional)
    }

    /// Reserves exact capacity for `additional` more bytes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<()> {
        self.inner.try_reserve_exact(additional)
    }

    /// Reserves `additional` bytes if budget permits; returns `Ok(false)` if budget is full.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] when cancelled.
    #[inline]
    pub fn try_reserve_or_full(&mut self, additional: usize) -> Result<bool> {
        self.inner.try_reserve_or_full(additional)
    }

    /// Appends one byte fallibly.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_push(&mut self, byte: u8) -> Result<()> {
        self.inner.try_push(byte)
    }

    /// Appends `bytes` fallibly.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_extend_from_slice(&mut self, bytes: &[u8]) -> Result<()> {
        self.inner.try_extend_from_slice(bytes)
    }

    /// Appends `bytes` if budget permits; returns `Ok(false)` (unchanged) if budget is full.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] when cancelled.
    #[inline]
    pub fn try_extend_from_slice_or_full(&mut self, bytes: &[u8]) -> Result<bool> {
        self.inner.try_extend_from_slice_or_full(bytes)
    }

    /// Resizes the buffer to `new_len`, filling new bytes with `value`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_resize(&mut self, new_len: usize, value: u8) -> Result<()> {
        self.inner.try_resize(new_len, value)
    }

    /// Fallibly clones `self` under the same budget ledger.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            inner: self.inner.try_clone()?,
        })
    }

    /// Number of initialized bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the buffer is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Allocated byte capacity.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Immutable byte slice view.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.inner.as_slice()
    }

    /// Mutable byte slice view.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.inner.as_mut_slice()
    }

    /// Clears initialized bytes while retaining (and keeping accounted) allocated capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Shortens the buffer to `len` bytes.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.inner.truncate(len);
    }

    /// Shrinks capacity to fit `self.len()`, releasing freed bytes back to the ledger.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.inner.shrink_to_fit();
    }

    /// Shrinks capacity to at least `min_capacity`, releasing excess bytes back to the ledger.
    #[inline]
    pub fn shrink_to(&mut self, min_capacity: usize) {
        self.inner.shrink_to(min_capacity);
    }

    /// Clears bytes and releases the entire allocation immediately.
    #[inline]
    pub fn clear_and_release(&mut self) {
        self.inner.clear_and_release();
    }
}

impl fmt::Debug for TrackedBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrackedBuf")
            .field("len", &self.len())
            .field("capacity", &self.capacity())
            .finish()
    }
}

impl Deref for TrackedBuf {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl DerefMut for TrackedBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl AsRef<[u8]> for TrackedBuf {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for TrackedBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<[u8]> for TrackedBuf {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl Eq for TrackedBuf {}

#[cfg(feature = "std")]
impl io::Write for TrackedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.try_extend_from_slice(buf)
            .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AccountingVec<T> & AccountingBuf (eviction / backpressure classes)
// ---------------------------------------------------------------------------

/// A heap vector whose exact backing capacity is automatically accounted into a [`MemoryManager`]
/// class via [`AccountingAlloc`] (`ADR-0113`), for eviction/backpressure classes (`Cache`,
/// `WriteBuffer`, `IndexDelta`) where growth is braked externally rather than failing allocations.
#[derive(Clone)]
pub struct AccountingVec<T> {
    inner: Vec<T, AccountingAlloc>,
}

impl<T> AccountingVec<T> {
    /// Creates an empty vector accounting into `manager` / `class`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: Vec::new_in(AccountingAlloc::new(manager, class)),
        }
    }

    /// Creates a vector pre-allocated for `capacity` elements in `manager` / `class`.
    #[must_use]
    pub fn with_capacity(capacity: usize, manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: Vec::with_capacity_in(capacity, AccountingAlloc::new(manager, class)),
        }
    }

    /// Appends `value`.
    #[inline]
    pub fn push(&mut self, value: T) {
        self.inner.push(value);
    }

    /// Appends all elements from `slice`.
    #[inline]
    pub fn extend_from_slice(&mut self, slice: &[T])
    where
        T: Clone,
    {
        self.inner.extend_from_slice(slice);
    }

    /// Reserves capacity for at least `additional` more elements.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.inner.reserve(additional);
    }

    /// Resizes the vector to `new_len`.
    #[inline]
    pub fn resize(&mut self, new_len: usize, value: T)
    where
        T: Clone,
    {
        self.inner.resize(new_len, value);
    }

    /// Number of elements.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the vector is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Allocated capacity in elements.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Exact heap bytes currently accounted by this vector's backing allocation.
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.inner
            .capacity()
            .saturating_mul(core::mem::size_of::<T>())
    }

    /// Clears elements without releasing capacity (retained capacity stays accounted).
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Shortens the vector to `len`.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.inner.truncate(len);
    }

    /// Shrinks capacity to fit `self.len()`, releasing excess bytes back to the manager.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.inner.shrink_to_fit();
    }

    /// Immutable slice view.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        self.inner.as_slice()
    }

    /// Mutable slice view.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        self.inner.as_mut_slice()
    }
}

impl<T: fmt::Debug> fmt::Debug for AccountingVec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.as_slice().fmt(f)
    }
}

impl<T> Deref for AccountingVec<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T> DerefMut for AccountingVec<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        self.as_mut_slice()
    }
}

impl<T: PartialEq> PartialEq for AccountingVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Eq> Eq for AccountingVec<T> {}

/// Byte buffer backed by [`AccountingAlloc`] for eviction/backpressure classes (`ADR-0113`).
#[derive(Clone)]
pub struct AccountingBuf {
    inner: AccountingVec<u8>,
}

impl AccountingBuf {
    /// Creates an empty byte buffer accounting into `manager` / `class`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: AccountingVec::new(manager, class),
        }
    }

    /// Creates a byte buffer with `capacity` bytes pre-allocated in `manager` / `class`.
    #[must_use]
    pub fn with_capacity(capacity: usize, manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: AccountingVec::with_capacity(capacity, manager, class),
        }
    }

    /// Copies `bytes` into an exact-capacity accounted buffer.
    #[must_use]
    pub fn from_slice(bytes: &[u8], manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        let mut buf = Self::with_capacity(bytes.len(), manager, class);
        buf.extend_from_slice(bytes);
        buf
    }

    /// Appends one byte.
    #[inline]
    pub fn push(&mut self, byte: u8) {
        self.inner.push(byte);
    }

    /// Appends `bytes`.
    #[inline]
    pub fn extend_from_slice(&mut self, bytes: &[u8]) {
        self.inner.extend_from_slice(bytes);
    }

    /// Reserves capacity for at least `additional` more bytes.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.inner.reserve(additional);
    }

    /// Resizes the buffer to `new_len`.
    #[inline]
    pub fn resize(&mut self, new_len: usize, value: u8) {
        self.inner.resize(new_len, value);
    }

    /// Number of bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the buffer is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Allocated capacity in bytes.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Clears bytes while keeping retained capacity accounted.
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Shortens the buffer to `len`.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.inner.truncate(len);
    }

    /// Shrinks capacity to fit `self.len()`, releasing excess bytes.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.inner.shrink_to_fit();
    }

    /// Immutable byte slice view.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.inner.as_slice()
    }

    /// Mutable byte slice view.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.inner.as_mut_slice()
    }
}

impl fmt::Debug for AccountingBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountingBuf")
            .field("len", &self.len())
            .field("capacity", &self.capacity())
            .finish()
    }
}

impl Deref for AccountingBuf {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl DerefMut for AccountingBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl AsRef<[u8]> for AccountingBuf {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for AccountingBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<[u8]> for AccountingBuf {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl Eq for AccountingBuf {}

#[cfg(feature = "std")]
impl io::Write for AccountingBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::ctx::Resources;
    use crate::memory::MemoryShares;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering as StdOrdering};
    use std::alloc::GlobalAlloc;

    #[derive(Debug)]
    struct TestQueryRes {
        used: AtomicUsize,
        limit: usize,
        cancelled: AtomicBool,
    }

    impl TestQueryRes {
        fn new(limit: usize) -> Arc<Self> {
            Arc::new(Self {
                used: AtomicUsize::new(0),
                limit,
                cancelled: AtomicBool::new(false),
            })
        }
    }

    impl Resources for TestQueryRes {
        fn check_cancel(&self) -> Result<()> {
            if self.cancelled.load(StdOrdering::Acquire) {
                Err(Error::QueryCancelled {
                    reason: "test cancel".to_owned(),
                })
            } else {
                Ok(())
            }
        }

        fn reserve(&self, bytes: usize) -> Result<()> {
            self.check_cancel()?;
            if self.try_reserve(bytes)? {
                Ok(())
            } else {
                Err(Error::MemoryBudgetExceeded {
                    used: self.used.load(StdOrdering::Relaxed).saturating_add(bytes),
                    budget: self.limit,
                })
            }
        }

        fn try_reserve(&self, bytes: usize) -> Result<bool> {
            self.check_cancel()?;
            let mut cur = self.used.load(StdOrdering::Relaxed);
            loop {
                let next = cur.saturating_add(bytes);
                if next > self.limit {
                    return Ok(false);
                }
                match self.used.compare_exchange_weak(
                    cur,
                    next,
                    StdOrdering::Relaxed,
                    StdOrdering::Relaxed,
                ) {
                    Ok(_) => return Ok(true),
                    Err(actual) => cur = actual,
                }
            }
        }

        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, StdOrdering::Relaxed);
        }

        fn remaining_bytes(&self) -> Option<usize> {
            Some(
                self.limit
                    .saturating_sub(self.used.load(StdOrdering::Relaxed)),
            )
        }

        fn statement_micros(&self) -> i64 {
            0
        }
    }

    #[test]
    fn tracked_vec_and_buf_track_exact_capacity_across_lifecycle() {
        let mgr = MemoryManager::with_shares(
            64 * 1024,
            MemoryShares::from_budget(64 * 1024).with_query(4096),
        );
        {
            let mut v: TrackedVec<u64> =
                TrackedVec::try_with_capacity(16, Arc::clone(&mgr), MemoryClass::Query).unwrap();
            assert_eq!(v.capacity(), 16);
            assert_eq!(mgr.used(MemoryClass::Query), 16 * 8);

            for i in 0..64u64 {
                v.try_push(i).unwrap();
            }
            assert_eq!(mgr.used(MemoryClass::Query), v.allocated_bytes() as u64);
            assert_eq!(v.len(), 64);

            // `clear` retains capacity, and retained capacity stays accounted.
            let cap_before_clear = v.allocated_bytes() as u64;
            v.clear();
            assert_eq!(v.len(), 0);
            assert_eq!(mgr.used(MemoryClass::Query), cap_before_clear);

            // `shrink_to_fit` releases capacity back to 0.
            v.shrink_to_fit();
            assert_eq!(v.capacity(), 0);
            assert_eq!(mgr.used(MemoryClass::Query), 0);

            v.try_extend_from_slice(&[1, 2, 3, 4]).unwrap();
            assert_eq!(mgr.used(MemoryClass::Query), v.allocated_bytes() as u64);
            v.shrink_to(2);
            assert_eq!(mgr.used(MemoryClass::Query), v.allocated_bytes() as u64);
        }
        assert_eq!(mgr.used(MemoryClass::Query), 0);
        assert_eq!(mgr.total_used(), 0);

        {
            let mut buf =
                TrackedBuf::try_with_capacity(256, Arc::clone(&mgr), MemoryClass::Query).unwrap();
            assert_eq!(mgr.used(MemoryClass::Query), 256);
            buf.try_extend_from_slice(b"hello world").unwrap();
            assert_eq!(buf.as_slice(), b"hello world");
            buf.try_resize(1024, 0xAB).unwrap();
            assert_eq!(mgr.used(MemoryClass::Query), buf.capacity() as u64);
            buf.clear_and_release();
            assert_eq!(mgr.used(MemoryClass::Query), 0);
        }
        assert_eq!(mgr.total_used(), 0);
    }

    #[test]
    fn tracked_vec_fails_cleanly_on_cap_breach_and_simulated_oom() {
        let mgr = MemoryManager::with_shares(
            16 * 1024,
            MemoryShares::from_budget(16 * 1024).with_query(1024),
        );
        let mut buf = TrackedBuf::try_with_capacity(512, Arc::clone(&mgr), MemoryClass::Query)
            .expect("within 1024 B cap");
        buf.try_extend_from_slice(&[7u8; 512]).unwrap();
        assert_eq!(mgr.used(MemoryClass::Query), 512);

        // Requesting 1024 more bytes breaches the 1024 B Query share cleanly without aborting.
        let err = buf.try_extend_from_slice(&[9u8; 1024]).unwrap_err();
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(buf.len(), 512);
        assert_eq!(buf.as_slice(), &[7u8; 512]);
        assert_eq!(mgr.used(MemoryClass::Query), buf.capacity() as u64);

        // Spillable variant returns Ok(false) on cap breach.
        assert!(!buf.try_extend_from_slice_or_full(&[9u8; 1024]).unwrap());
        assert_eq!(buf.len(), 512);

        // Simulated OOM (`set_fail_allocations`) rejects new allocation cleanly.
        mgr.set_fail_allocations(true);
        let oom = TrackedBuf::try_with_capacity(64, Arc::clone(&mgr), MemoryClass::Query);
        assert!(matches!(oom, Err(Error::MemoryBudgetExceeded { .. })));
        mgr.set_fail_allocations(false);

        drop(buf);
        assert_eq!(mgr.used(MemoryClass::Query), 0);
        assert_eq!(mgr.total_used(), 0);
    }

    #[test]
    fn tracked_vec_query_backing_preserves_cancellation_and_releases_on_drop() {
        let q = TestQueryRes::new(512);
        let res = SharedResources::new(Arc::clone(&q) as Arc<dyn Resources + Send + Sync>);
        let mut buf = TrackedBuf::try_with_capacity_query(256, res.clone()).unwrap();
        assert_eq!(q.used.load(StdOrdering::Relaxed), 256);

        assert!(!buf.try_reserve_or_full(513).unwrap());
        assert!(matches!(
            buf.try_reserve(513),
            Err(Error::MemoryBudgetExceeded { .. })
        ));

        q.cancelled.store(true, StdOrdering::Release);
        assert!(matches!(
            buf.try_reserve(1),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            buf.try_reserve_or_full(1),
            Err(Error::QueryCancelled { .. })
        ));

        drop(buf);
        assert_eq!(q.used.load(StdOrdering::Relaxed), 0);
    }

    #[test]
    fn accounting_buf_tracks_exact_capacity_for_cache_class() {
        let mgr = MemoryManager::new(64 * 1024);
        {
            let mut b =
                AccountingBuf::from_slice(&[1u8; 1000], Arc::clone(&mgr), MemoryClass::Cache);
            assert_eq!(mgr.used(MemoryClass::Cache), b.capacity() as u64);
            b.extend_from_slice(&[2u8; 2000]);
            assert_eq!(mgr.used(MemoryClass::Cache), b.capacity() as u64);
            b.truncate(500);
            b.shrink_to_fit();
            assert_eq!(mgr.used(MemoryClass::Cache), b.capacity() as u64);
        }
        assert_eq!(mgr.used(MemoryClass::Cache), 0);
        assert_eq!(mgr.total_used(), 0);
    }

    #[test]
    fn counting_alloc_counts_live_peak_realloc_and_cap() {
        let a = CountingAlloc::new();
        let l = Layout::from_size_align(100, 8).expect("layout");
        // SAFETY: Each pointer is freed once with the layout it was allocated with.
        unsafe {
            let p = a.alloc(l);
            assert!(!p.is_null());
            assert_eq!((a.live(), a.peak()), (100, 100));
            let z = a.alloc_zeroed(l);
            assert_eq!(core::slice::from_raw_parts(z, 100), [0; 100].as_slice());
            assert_eq!((a.live(), a.peak()), (200, 200));
            let p = a.realloc(p, l, 300);
            assert_eq!((a.live(), a.peak()), (400, 400));
            let p = a.realloc(p, Layout::from_size_align(300, 8).expect("layout"), 50);
            assert_eq!((a.live(), a.peak()), (150, 400));
            a.reset_peak();
            assert_eq!(a.peak(), 150);
            a.dealloc(z, l);
            assert_eq!((a.live(), a.peak()), (50, 150));
            a.dealloc(p, Layout::from_size_align(50, 8).expect("layout"));
            assert_eq!((a.live(), a.peak()), (0, 150));
        }

        // Cap check: fails first allocation past cap, disarms cap, and preserves live count.
        a.set_cap(Some(200));
        // SAFETY: Freed immediately after checking non-null.
        unsafe {
            let p = a.alloc(l);
            assert!(!p.is_null());
            // Shrinking realloc while live > cap must succeed and MUST NOT disarm the cap.
            a.set_cap(Some(50));
            let shrunk = a.realloc(p, l, 64);
            assert!(!shrunk.is_null());
            assert_eq!(a.live(), 64);
            let big = Layout::from_size_align(150, 8).expect("layout");
            assert!(a.alloc(big).is_null(), "cap must remain armed after shrink");
            assert_eq!(a.live(), 64);
            // Cap is now disarmed after tripping once.
            let after = a.alloc(big);
            assert!(!after.is_null());
            a.dealloc(after, big);
            a.dealloc(shrunk, Layout::from_size_align(64, 8).expect("layout"));
        }
        assert_eq!(a.live(), 0);

        // `set_cap(Some(0))` enforces a real 0-byte ceiling (distinct from `None`).
        a.set_cap(Some(0));
        // SAFETY: Checked null; second alloc after disarm is freed immediately.
        unsafe {
            assert!(a.alloc(l).is_null());
            let after = a.alloc(l);
            assert!(!after.is_null());
            a.dealloc(after, l);
        }
        assert_eq!(a.live(), 0);
    }

    #[test]
    fn tracked_vec_shrink_to_never_aborts_when_tight_budget_forbids_overlap() {
        let mgr = MemoryManager::with_shares(
            16 * 1024,
            MemoryShares::from_budget(16 * 1024).with_query(1024),
        );
        let mut buf = TrackedBuf::try_with_capacity(900, Arc::clone(&mgr), MemoryClass::Query)
            .expect("within 1024 B cap");
        buf.try_extend_from_slice(&[5u8; 300]).unwrap();
        // Remaining budget is 124 B (< 300 B overlap); shrink_to_fit must leave buffer intact
        // instead of aborting.
        buf.shrink_to_fit();
        assert_eq!(buf.as_slice(), &[5u8; 300]);
        assert_eq!(mgr.used(MemoryClass::Query), buf.capacity() as u64);
        // Clearing and releasing drops to 0 cleanly even under 0 remaining headroom.
        buf.clear_and_release();
        assert_eq!(buf.capacity(), 0);
        assert_eq!(mgr.used(MemoryClass::Query), 0);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // multi-threaded telemetry verification in leaf crate
    fn query_alloc_scope_tracks_nested_paused_and_worker_allocations() {
        let a = CountingAlloc::new();
        let outer_stats = QueryAllocStats::new();
        let inner_stats = QueryAllocStats::new();
        let layout_small = Layout::from_size_align(128, 8).expect("layout");
        let layout_big = Layout::from_size_align(24 * 1024, 8).expect("layout");

        assert!(QueryAllocScope::current().is_none());

        {
            let _outer = QueryAllocScope::enter(Arc::clone(&outer_stats));
            assert!(QueryAllocScope::current().is_some());

            // SAFETY: Valid non-zero layouts paired with matching deallocs.
            unsafe {
                let p1 = a.alloc(layout_small);
                assert!(!p1.is_null());

                // Paused allocations (shared cache insert/eviction) are excluded from query stats.
                let p_paused = {
                    let _pause = QueryAllocScope::pause();
                    let p = a.alloc(layout_big);
                    assert!(!p.is_null());
                    p
                };

                // Nested scope attributes exclusively to inner_stats and restores outer_stats.
                {
                    let _inner = QueryAllocScope::enter(Arc::clone(&inner_stats));
                    let p_inner = a.alloc(layout_big);
                    assert!(!p_inner.is_null());
                    a.dealloc(p_inner, layout_big);
                }

                // Propagate outer scope into a worker thread (e.g. portal_stream).
                let propagated = QueryAllocScope::current().expect("outer active");
                std::thread::scope(|s| {
                    s.spawn(|| {
                        let _worker_scope = QueryAllocScope::enter(propagated);
                        let p_worker = a.alloc(layout_small);
                        assert!(!p_worker.is_null());
                        a.dealloc(p_worker, layout_small);
                    });
                });

                {
                    let _pause = QueryAllocScope::pause();
                    a.dealloc(p_paused, layout_big);
                }
                a.dealloc(p1, layout_small);
            }
        }

        assert!(QueryAllocScope::current().is_none());
        assert_eq!(a.live(), 0);

        let outer_snap = outer_stats.snapshot();
        assert_eq!(outer_snap.alloc_bytes, 256);
        assert_eq!(outer_snap.dealloc_bytes, 256);
        assert_eq!(outer_snap.alloc_count, 2);
        assert_eq!(outer_snap.live_bytes, 0);
        assert!(outer_snap.peak_live_bytes >= 128);

        let inner_snap = inner_stats.snapshot();
        assert_eq!(inner_snap.alloc_bytes, 24 * 1024);
        assert_eq!(inner_snap.dealloc_bytes, 24 * 1024);
        assert_eq!(inner_snap.alloc_count, 1);
        assert_eq!(inner_snap.live_bytes, 0);
        assert_eq!(inner_snap.peak_live_bytes, 24 * 1024);
    }

    #[test]
    fn tracked_buf_reclaims_cache_under_soft_process_limit() {
        use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        let mgr = MemoryManager::new(1024 * 1024);
        let simulated_live = Arc::new(AtomicU64::new(3 * 1024));
        {
            let live = Arc::clone(&simulated_live);
            mgr.set_process_allocated_hook(Arc::new(move || live.load(Ordering::Acquire)));
        }
        mgr.set_soft_process_limit(4 * 1024);
        let reclaim_calls = Arc::new(AtomicUsize::new(0));
        {
            let live = Arc::clone(&simulated_live);
            let reclaim_calls = Arc::clone(&reclaim_calls);
            mgr.set_reclaim_hook(Arc::new(move || {
                reclaim_calls.fetch_add(1, Ordering::Relaxed);
                live.store(1024, Ordering::Release);
            }));
        }

        // Requesting 2 KiB in `MemoryClass::Query` exceeds the 4 KiB soft limit while 3 KiB of
        // simulated live heap is held; `TrackedBuf` must trigger reclaim and succeed on retry.
        let buf = TrackedBuf::try_with_capacity(2 * 1024, Arc::clone(&mgr), MemoryClass::Query)
            .expect("TrackedBuf should reclaim evictable cache under soft process limit");
        assert_eq!(reclaim_calls.load(Ordering::Relaxed), 1);
        assert!(buf.capacity() >= 2 * 1024);
        drop(buf);
        assert_eq!(mgr.used(MemoryClass::Query), 0);
    }

    #[test]
    fn tracked_buf_amortized_try_push_reclaims_cache_under_soft_process_limit() {
        use core::sync::atomic::{AtomicU64, Ordering};
        let mgr = MemoryManager::new(1024 * 1024);
        let simulated_live = Arc::new(AtomicU64::new(0));
        {
            let live = Arc::clone(&simulated_live);
            mgr.set_process_allocated_hook(Arc::new(move || live.load(Ordering::Acquire)));
        }
        mgr.set_soft_process_limit(64 * 1024);
        let reclaim_calls = Arc::new(AtomicUsize::new(0));
        {
            let live = Arc::clone(&simulated_live);
            let reclaim_calls = Arc::clone(&reclaim_calls);
            mgr.set_reclaim_hook(Arc::new(move || {
                reclaim_calls.fetch_add(1, Ordering::Relaxed);
                live.store(16 * 1024, Ordering::Release);
            }));
        }

        // Fill a 32 KiB buffer to exact capacity, then raise simulated live heap to 48 KiB
        // (16 KiB below the 64 KiB soft limit). A 1-byte `try_push` doubles capacity by 32 KiB
        // (`delta = 32 KiB > 16 KiB` remaining soft headroom), so `TrackedVec::try_reserve` must
        // pass the amortized `delta` (not `1 B`) to `try_reclaim_for` and succeed on retry.
        let mut buf =
            TrackedBuf::try_with_capacity(32 * 1024, Arc::clone(&mgr), MemoryClass::Query)
                .expect("initial 32 KiB alloc");
        buf.try_resize(32 * 1024, 0xAB).expect("fill to exact cap");
        assert_eq!(buf.len(), 32 * 1024);
        assert_eq!(buf.capacity(), 32 * 1024);
        simulated_live.store(48 * 1024, Ordering::Release);
        buf.try_push(0xCD)
            .expect("amortized doubling try_push must reclaim cache under soft process limit");
        assert_eq!(reclaim_calls.load(Ordering::Relaxed), 1);
        assert_eq!(buf.len(), 32 * 1024 + 1);
        drop(buf);
        assert_eq!(mgr.used(MemoryClass::Query), 0);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::memory::MemoryShares;

    #[test]
    fn loom_tracked_buf_concurrent_cap_and_drop() {
        loom::model(|| {
            let shares = MemoryShares::from_budget(160)
                .with_query(100)
                .with_cache(100);
            let mgr = MemoryManager::with_shares(160, shares);
            let m1 = Arc::clone(&mgr);
            let m2 = Arc::clone(&mgr);
            let t1 = loom::thread::spawn(move || {
                TrackedBuf::try_with_capacity(100, m1, MemoryClass::Query).is_ok()
            });
            let t2 = loom::thread::spawn(move || {
                TrackedBuf::try_with_capacity(100, m2, MemoryClass::Cache).is_ok()
            });
            let _ok1 = t1.join().unwrap();
            let _ok2 = t2.join().unwrap();
            assert_eq!(mgr.used(MemoryClass::Query), 0);
            assert_eq!(mgr.used(MemoryClass::Cache), 0);
            assert_eq!(mgr.total_used(), 0);
            assert!(mgr.snapshot().peak_total <= 160);
        });
    }
}
