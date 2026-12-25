//! Audited per-collection `std::alloc::Allocator` and generic `GlobalAlloc` wrappers
//! (`ADR-0028`, `ADR-0113`).
//!
//! This module is the **sole** `#![allow(unsafe_code)]` file in the repository (enforced by
//! `cargo xtask check-disallowed`). Every `unsafe` block and `unsafe impl` carries an explicit
//! `SAFETY:` justification, delegates raw heap operations unchanged to `std::alloc::Global` or the
//! wrapped `GlobalAlloc`, never panics or unwinds across allocator boundaries, and accounts exact
//! `Layout::size()` deltas so live capacity tracking cannot drift on growth, shrink, or drop.
#![allow(unsafe_code)]

use std::alloc::{AllocError, Allocator, Global, GlobalAlloc, Layout, System};
use std::fmt;
use std::io;
use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::ptr::NonNull;
use std::slice::SliceIndex;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};

use crate::ctx::SharedResources;
use crate::error::{Error, Result};

use super::{MemoryClass, MemoryManager};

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
    }

    #[inline]
    fn shrank(&self, bytes: usize) {
        self.live.fetch_sub(bytes, StdOrdering::Relaxed);
    }
}

// SAFETY: Every method forwards its arguments unchanged to `self.inner`, which upholds the
// `GlobalAlloc` contract, and returns `self.inner`'s result; counting touches only lock-free
// atomics and never allocates or unwinds.
unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAlloc<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if self.over_cap(layout.size()) {
            return std::ptr::null_mut();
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
            return std::ptr::null_mut();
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
            return std::ptr::null_mut();
        }
        // SAFETY: `ptr` was allocated by `self.inner` with `layout` and `new_size` meets the
        // `GlobalAlloc::realloc` contract.
        let new_ptr = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let old = layout.size();
            if new_size >= old {
                self.grew(new_size - old);
            } else {
                self.shrank(old - new_size);
            }
        }
        new_ptr
    }
}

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
    fn allocate(&self, layout: Layout) -> std::result::Result<NonNull<[u8]>, AllocError> {
        let ptr = Global.allocate(layout)?;
        self.record_add(layout.size());
        Ok(ptr)
    }

    fn allocate_zeroed(&self, layout: Layout) -> std::result::Result<NonNull<[u8]>, AllocError> {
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
    ) -> std::result::Result<NonNull<[u8]>, AllocError> {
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
    ) -> std::result::Result<NonNull<[u8]>, AllocError> {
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
    ) -> std::result::Result<NonNull<[u8]>, AllocError> {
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
    fn try_claim(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        match &self.backing {
            BoundedBacking::Manager { manager, class } => {
                manager.try_claim_bounded(*class, bytes as u64)
            }
            BoundedBacking::Query(res) => {
                if !res.is_some() {
                    return true;
                }
                // Guard against a panicking `Resources` impl unwinding across `Allocator`.
                matches!(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        res.get().try_reserve(bytes)
                    })),
                    Ok(Ok(true))
                )
            }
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
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        res.get().release(bytes);
                    }));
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
                let req = requested_bytes as u64;
                let class_used = manager.used(*class).saturating_add(req);
                let class_cap = manager.share(*class);
                if class_cap != u64::MAX && class_used > class_cap {
                    return Error::MemoryBudgetExceeded {
                        used: usize::try_from(class_used).unwrap_or(usize::MAX),
                        budget: usize::try_from(class_cap).unwrap_or(usize::MAX),
                    };
                }
                let total_used = manager.total_used().saturating_add(req);
                let total_cap = if manager.total_budget() == u64::MAX {
                    class_cap
                } else {
                    manager.total_budget()
                };
                Error::MemoryBudgetExceeded {
                    used: usize::try_from(total_used).unwrap_or(usize::MAX),
                    budget: usize::try_from(total_cap).unwrap_or(usize::MAX),
                }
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
    fn allocate(&self, layout: Layout) -> std::result::Result<NonNull<[u8]>, AllocError> {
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

    fn allocate_zeroed(&self, layout: Layout) -> std::result::Result<NonNull<[u8]>, AllocError> {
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
    ) -> std::result::Result<NonNull<[u8]>, AllocError> {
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
    ) -> std::result::Result<NonNull<[u8]>, AllocError> {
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
    ) -> std::result::Result<NonNull<[u8]>, AllocError> {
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

    /// Reserves capacity for at least `additional` more elements, failing cleanly on cap breach.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_reserve(&mut self, additional: usize) -> Result<()> {
        self.inner.allocator().check_cancel()?;
        let requested = additional.saturating_mul(std::mem::size_of::<T>());
        self.inner
            .try_reserve(additional)
            .map_err(|_| self.inner.allocator().budget_error(requested))
    }

    /// Reserves the minimum capacity for `additional` more elements, failing cleanly on cap breach.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueryCancelled`] or [`Error::MemoryBudgetExceeded`].
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<()> {
        self.inner.allocator().check_cancel()?;
        let requested = additional.saturating_mul(std::mem::size_of::<T>());
        self.inner
            .try_reserve_exact(additional)
            .map_err(|_| self.inner.allocator().budget_error(requested))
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
            .saturating_mul(std::mem::size_of::<T>())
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
            let old = std::mem::replace(&mut self.inner, fresh);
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
    type IntoIter = std::slice::Iter<'a, T>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.inner.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut TrackedVec<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.inner.iter_mut()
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
            .saturating_mul(std::mem::size_of::<T>())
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
    use std::sync::atomic::AtomicBool;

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
            assert_eq!(std::slice::from_raw_parts(z, 100), [0; 100].as_slice());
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
