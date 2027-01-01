//! The statement's resources as code below the query engine sees them (ADR-0080): memory
//! accounting, cancellation and the statement time, passed explicitly instead of read from a
//! thread-local.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::{Error, Result};

/// Catalog lookup closure for resolving [`crate::EnumTypeId`] to its [`crate::EnumDef`] (`docs/internals/sql-and-types.md`).
pub type EnumLookup<'a> = &'a dyn Fn(crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>>;

/// Catalog lookup closure for resolving [`crate::SequenceId`] to its [`crate::SequenceDef`] (`docs/internals/mvcc-and-transactions.md`).
pub type SequenceLookup<'a> =
    &'a dyn Fn(crate::SequenceId) -> Option<alloc::sync::Arc<crate::SequenceDef>>;

/// Deterministic SplitMix64 fallback stream used by [`Resources::random_u64`] when no engine VFS
/// or explicit RNG source is attached (`ADR-0011`).
#[must_use]
pub fn default_random_u64() -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let mut z = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// What a statement lends the code it runs: a memory account, a cancel state and a clock
/// fixed for the statement. The query engine's context implements it; a crate below the
/// engine takes `&dyn Resources` and never names the engine.
pub trait Resources {
    /// `QueryCancelled` (or the statement timeout's error) once the statement is cancelled.
    ///
    /// # Errors
    ///
    /// The cancel reason.
    fn check_cancel(&self) -> Result<()>;

    /// Counts `bytes` against the statement's memory account.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` when the account is past its limit, or the cancel reason.
    fn reserve(&self, bytes: usize) -> Result<()>;

    /// Counts `bytes` only if the account has room for them, without failing the statement
    /// when it has not (`Ok(false)`, nothing counted): for a caller that can fall back to a
    /// plan that holds less.
    ///
    /// # Errors
    ///
    /// The cancel reason.
    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        match self.reserve(bytes) {
            Ok(()) => Ok(true),
            Err(Error::MemoryBudgetExceeded { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Returns `bytes` counted by [`Resources::reserve`].
    fn release(&self, bytes: usize);

    /// Lock-free, non-reentrant atomic admission used inside `BoundedAlloc` (`ADR-0113`).
    ///
    /// Production implementations must never acquire a mutex, invoke callbacks, or trigger cache
    /// reclamation inside this method.
    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        self.try_reserve(bytes).unwrap_or(false)
    }

    /// Lock-free, non-reentrant atomic release used inside `BoundedAlloc` (`ADR-0113`).
    ///
    /// Production implementations must never acquire a mutex or unwind.
    fn release_lock_free(&self, bytes: usize) {
        self.release(bytes);
    }

    /// Best-effort soft-limit reclamation invoked *outside* `std::alloc::Allocator` when a
    /// lock-free `BoundedAlloc` claim is refused (`ADR-0113`). Returns `true` when reclamation
    /// ran and the caller should retry once.
    fn try_reclaim_for(&self, _bytes: usize) -> bool {
        false
    }

    /// Serializes cache/soft-limit reclamation and invokes `retry` while still holding
    /// reclamation ownership and transient pressure (`ADR-0113`, `ADR-0121`), preventing
    /// concurrent cache inserts from reclaiming headroom before `retry` runs.
    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.try_reclaim_for(bytes) && retry()
    }

    /// Number of injected OOM failpoint trips observed by the backing `MemoryManager`, used by
    /// fallible collections to avoid retrying past a non-sticky `OnIndexFailpoint`.
    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        0
    }

    /// Whether [`Resources::reserve`] counts against a limit, so a caller may skip measuring
    /// what it would reserve.
    fn metered(&self) -> bool {
        true
    }

    /// The bytes [`Resources::reserve`] can still count, or `None` without a limit.
    fn remaining_bytes(&self) -> Option<usize> {
        None
    }

    /// Records the estimated full-batch byte size of an upstream scan batch so spilling
    /// operators can leave enough headroom before pulling the next batch (ADR-0080).
    fn observe_scan_batch(&self, _bytes: usize) {}

    /// Largest estimated upstream scan batch size observed for this statement.
    fn scan_batch_headroom(&self) -> usize {
        0
    }

    /// The statement these resources belong to, as storage holds it beyond one call (a scan's
    /// `LIKE` filters poll its cancellation); none by default.
    fn statement(&self) -> SharedResources {
        SharedResources::default()
    }

    /// A [`SharedResources`] handle for allocator-backed query collections (`TrackedVec`,
    /// `TrackedBuf`) that enforces both any local execution budget and the underlying statement
    /// pool (`ADR-0113`).
    ///
    /// Metered implementations must override either [`Resources::statement`] or this method;
    /// falling back to `SharedResources::default()` would silently bypass tracking.
    fn tracked_resources(&self) -> SharedResources {
        let sr = self.statement();
        debug_assert!(
            sr.is_some() || !self.metered(),
            "metered Resources implementation must override statement() or tracked_resources()"
        );
        sr
    }

    /// These resources as [`std::any::Any`], so the layer that made them can reach its own
    /// statement state (the plans it reports); none by default.
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        None
    }

    /// The statement time, microseconds since the Unix epoch in UTC, fixed for the statement
    /// (`now()`, `CURRENT_TIMESTAMP`).
    fn statement_micros(&self) -> i64;

    /// The session's active PostgreSQL `TimeZone` (`docs/internals/sql-and-types.md`).
    fn time_zone(&self) -> &crate::TimeZone;

    /// Whether the active transaction/session is in PostgreSQL `READ ONLY` mode (`25006` on
    /// write or sequence mutation).
    fn is_read_only(&self) -> bool;

    /// Looks up a user-defined enum definition by its stable [`crate::EnumTypeId`]
    /// (`docs/internals/sql-and-types.md`).
    fn enum_def(&self, id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>>;

    /// Looks up a live sequence definition by its stable [`crate::SequenceId`].
    fn sequence_def(&self, _id: crate::SequenceId) -> Option<alloc::sync::Arc<crate::SequenceDef>> {
        None
    }

    /// Generates a pseudo-random `u64` for SQL functions such as `gen_random_uuid()`.
    ///
    /// Production statements wire this to `Vfs::random_u64` (`StdVfs` OS entropy or `SimVfs`
    /// seeded stream; `ADR-0011`). Standalone resources without a VFS fall back to
    /// [`default_random_u64`].
    fn random_u64(&self) -> u64;

    /// Returns the 128-bit per-statement hash seed used by keyed query hash tables (`ADR-0011`,
    /// `ADR-0105`). Production statements derive this deterministically from the engine's
    /// `Vfs::random_u64()` seed and a monotonic statement nonce.
    fn hash_seed(&self) -> (u64, u64);

    /// Whether this [`Resources`] handle represents an active statement context (rather than
    /// a transaction-level overlay such as a catalog-enum wrapper over an empty statement slot).
    fn is_active_statement(&self) -> bool {
        true
    }

    /// Enters a speculative execution scope where hitting the memory budget returns
    /// `Err(Error::MemoryBudgetExceeded)` without latching failure on the underlying statement
    /// (`ADR-0080`). Prefer [`SpeculativeGuard::new`] for RAII pairing.
    #[doc(hidden)]
    fn enter_speculative_raw(&self) {}

    /// Exits a speculative execution scope previously entered with
    /// [`Resources::enter_speculative_raw`].
    #[doc(hidden)]
    fn exit_speculative_raw(&self) {}
}

/// RAII scope guard that prevents `MemoryBudgetExceeded` refusals inside a speculative
/// pre-emit execution path (such as `PreAggJoin` or late-materialized `TopN`) from latching
/// permanent failure on the underlying statement (`ADR-0080`).
///
/// While at least one guard is active, every [`Resources::reserve`] call (including storage
/// `ReadBudget` charges and allocator-backed `TrackedVec` growth) still enforces the exact
/// memory limit and rolls back on refusal, and cancellation/timeout checks still latch
/// unconditionally, but the caller may drop its speculative state and fall back to a spilling
/// plan on the same statement.
#[must_use]
pub struct SpeculativeGuard<'a> {
    res: &'a dyn Resources,
}

impl<'a> SpeculativeGuard<'a> {
    /// Enters a non-latching speculative memory-budget scope on `res`.
    pub fn new(res: &'a dyn Resources) -> Self {
        res.enter_speculative_raw();
        Self { res }
    }
}

impl Drop for SpeculativeGuard<'_> {
    fn drop(&mut self) {
        self.res.exit_speculative_raw();
    }
}

/// Bytes held against a [`Resources`] account, returned when dropped.
#[must_use]
pub struct Reservation<'a> {
    res: &'a dyn Resources,
    bytes: usize,
}

impl<'a> Reservation<'a> {
    /// An empty reservation on `res`.
    pub fn new(res: &'a dyn Resources) -> Self {
        Self { res, bytes: 0 }
    }

    /// A reservation of `bytes`, refused past `cap` bytes with `MemoryBudgetExceeded` (the
    /// ceiling of one value, after the account has counted them).
    ///
    /// # Errors
    ///
    /// The account's refusal, the cancel reason, or `bytes` above `cap`.
    pub fn capped(res: &'a dyn Resources, bytes: usize, cap: usize) -> Result<Self> {
        res.check_cancel()?;
        let mut r = Self::new(res);
        r.grow(bytes)?;
        if bytes > cap {
            return Err(Error::MemoryBudgetExceeded {
                used: bytes,
                budget: cap,
            });
        }
        Ok(r)
    }

    /// Counts `bytes` more.
    ///
    /// # Errors
    ///
    /// The account's refusal or the cancel reason; nothing is counted then.
    pub fn grow(&mut self, bytes: usize) -> Result<()> {
        if bytes > 0 {
            self.res.reserve(bytes)?;
            self.bytes = self.bytes.saturating_add(bytes);
        }
        Ok(())
    }

    /// Counts `bytes` more if the account has room, returning `Ok(false)` without failing when
    /// the budget would be exceeded (allowing an operator to spill; ADR-0080).
    ///
    /// # Errors
    ///
    /// The cancel reason; nothing is counted then.
    pub fn try_grow(&mut self, bytes: usize) -> Result<bool> {
        if bytes == 0 {
            return Ok(true);
        }
        if self.res.try_reserve(bytes)? {
            self.bytes = self.bytes.saturating_add(bytes);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Returns up to `bytes` of this reservation.
    pub fn shrink(&mut self, bytes: usize) {
        let n = bytes.min(self.bytes);
        if n > 0 {
            self.res.release(n);
            self.bytes -= n;
        }
    }

    /// Returns all bytes held by this reservation.
    pub fn clear(&mut self) {
        let n = self.bytes;
        if n > 0 {
            self.res.release(n);
            self.bytes = 0;
        }
    }

    /// Bytes held.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The account this reservation draws on.
    pub fn resources(&self) -> &'a dyn Resources {
        self.res
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.res.release(self.bytes);
        }
    }
}

/// A statement's resources shared with the storage its reads cross, which may hold them
/// past a borrow (a cursor, a transaction running the statement): no resources when empty,
/// so reads outside a statement are neither metered nor cancelled.
#[derive(Clone, Default)]
pub struct SharedResources(Option<alloc::sync::Arc<dyn Resources + Send + Sync>>);

impl core::fmt::Debug for SharedResources {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("SharedResources")
            .field(&self.0.is_some())
            .finish()
    }
}

impl SharedResources {
    /// The resources `res`.
    pub fn new(res: alloc::sync::Arc<dyn Resources + Send + Sync>) -> Self {
        Self(Some(res))
    }

    /// Whether there are active statement resources (a statement is running).
    ///
    /// Returns `false` for empty handles and for transaction-level overlays wrapping an empty
    /// statement slot.
    #[must_use]
    pub fn is_some(&self) -> bool {
        self.0
            .as_deref()
            .is_some_and(Resources::is_active_statement)
    }

    /// The resources, unmetered and never cancelled when there are none.
    #[must_use]
    pub fn get(&self) -> &dyn Resources {
        match &self.0 {
            Some(r) => r.as_ref(),
            None => &NONE,
        }
    }

    /// [`Resources::check_cancel`] of the resources.
    ///
    /// # Errors
    ///
    /// The cancel reason.
    #[inline]
    pub fn check_cancel(&self) -> Result<()> {
        match &self.0 {
            Some(r) => r.check_cancel(),
            None => Ok(()),
        }
    }

    /// Whether two `SharedResources` point to the same underlying statement account.
    #[inline]
    #[must_use]
    pub fn same_as(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => alloc::sync::Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// [`Resources::reserve`] of the resources (no-op when empty).
    ///
    /// # Errors
    ///
    /// The account's refusal or cancel reason.
    #[inline]
    pub fn reserve(&self, bytes: usize) -> Result<()> {
        match &self.0 {
            Some(r) => r.reserve(bytes),
            None => Ok(()),
        }
    }

    /// [`Resources::release`] of the resources (no-op when empty).
    #[inline]
    pub fn release(&self, bytes: usize) {
        if let Some(r) = &self.0 {
            r.release(bytes);
        }
    }
}

const NONE: Unmetered = Unmetered { micros: 0 };

/// Resources with no limit, no cancellation and the given statement time: constant folding
/// at plan time and tests.
#[derive(Clone, Copy, Debug)]
pub struct Unmetered {
    /// The statement time (`Resources::statement_micros`).
    pub micros: i64,
}

impl Resources for Unmetered {
    fn check_cancel(&self) -> Result<()> {
        Ok(())
    }
    fn reserve(&self, _bytes: usize) -> Result<()> {
        Ok(())
    }
    fn release(&self, _bytes: usize) {}
    fn try_claim_lock_free(&self, _bytes: usize) -> bool {
        true
    }
    fn release_lock_free(&self, _bytes: usize) {}
    fn try_reclaim_for(&self, _bytes: usize) -> bool {
        false
    }
    fn metered(&self) -> bool {
        false
    }
    fn statement_micros(&self) -> i64 {
        self.micros
    }
    fn time_zone(&self) -> &crate::TimeZone {
        &crate::TimeZone::UTC
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn enum_def(&self, _id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
        None
    }
    fn random_u64(&self) -> u64 {
        default_random_u64()
    }
    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }
}

/// Deterministic 1-indexed countdown failpoint (`OnIndex(n)`) for exhaustive `k = 1..=N` OOM and
/// cancellation sweeps.
#[cfg(feature = "testing")]
#[derive(Debug)]
pub struct OnIndexFailpoint {
    #[cfg(not(loom))]
    target: core::sync::atomic::AtomicU64,
    #[cfg(loom)]
    target: loom::sync::atomic::AtomicU64,
    #[cfg(not(loom))]
    seen: core::sync::atomic::AtomicU64,
    #[cfg(loom)]
    seen: loom::sync::atomic::AtomicU64,
    #[cfg(not(loom))]
    trips: core::sync::atomic::AtomicU64,
    #[cfg(loom)]
    trips: loom::sync::atomic::AtomicU64,
    #[cfg(not(loom))]
    sticky: core::sync::atomic::AtomicBool,
    #[cfg(loom)]
    sticky: loom::sync::atomic::AtomicBool,
}

#[cfg(feature = "testing")]
impl Default for OnIndexFailpoint {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "testing")]
impl OnIndexFailpoint {
    /// Creates a disarmed failpoint (`target == 0`).
    #[must_use]
    pub fn new() -> Self {
        #[cfg(not(loom))]
        use core::sync::atomic::{AtomicBool, AtomicU64};
        #[cfg(loom)]
        use loom::sync::atomic::{AtomicBool, AtomicU64};
        Self {
            target: AtomicU64::new(0),
            seen: AtomicU64::new(0),
            trips: AtomicU64::new(0),
            sticky: AtomicBool::new(false),
        }
    }

    /// Arms the failpoint to trip on the `k`-th (`1`-indexed) call to [`Self::step`], resetting
    /// [`Self::seen`] and [`Self::trips`] to `0`. Passing `k == 0` disarms the failpoint.
    /// When `sticky` is `true`, every subsequent call `>= k` also trips until disarmed; when
    /// `sticky` is `false`, only the exact `k`-th call trips (allowing spill/retry recovery).
    pub fn arm(&self, k: u64, sticky: bool) {
        #[cfg(not(loom))]
        use core::sync::atomic::Ordering;
        #[cfg(loom)]
        use loom::sync::atomic::Ordering;
        self.seen.store(0, Ordering::Release);
        self.trips.store(0, Ordering::Release);
        self.sticky.store(sticky, Ordering::Release);
        self.target.store(k, Ordering::Release);
    }

    /// Disarms the failpoint without clearing [`Self::seen`] / [`Self::trips`] counters.
    pub fn disarm(&self) {
        #[cfg(not(loom))]
        use core::sync::atomic::Ordering;
        #[cfg(loom)]
        use loom::sync::atomic::Ordering;
        self.target.store(0, Ordering::Release);
    }

    /// Whether a non-zero countdown target is currently armed.
    #[inline]
    #[must_use]
    pub fn is_armed(&self) -> bool {
        #[cfg(not(loom))]
        use core::sync::atomic::Ordering;
        #[cfg(loom)]
        use loom::sync::atomic::Ordering;
        self.target.load(Ordering::Acquire) != 0
    }

    /// Advances the countdown by one event and returns `true` iff this event trips the failpoint.
    #[inline]
    pub fn step(&self) -> bool {
        #[cfg(not(loom))]
        use core::sync::atomic::Ordering;
        #[cfg(loom)]
        use loom::sync::atomic::Ordering;
        let target = self.target.load(Ordering::Acquire);
        if target == 0 {
            return false;
        }
        let n = self.seen.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        let hit = if self.sticky.load(Ordering::Acquire) {
            n >= target
        } else {
            n == target
        };
        if hit {
            self.trips.fetch_add(1, Ordering::AcqRel);
        }
        hit
    }

    /// Total events observed since the last [`Self::arm`].
    #[inline]
    #[must_use]
    pub fn seen(&self) -> u64 {
        #[cfg(not(loom))]
        use core::sync::atomic::Ordering;
        #[cfg(loom)]
        use loom::sync::atomic::Ordering;
        self.seen.load(Ordering::Acquire)
    }

    /// Total times the failpoint fired since the last [`Self::arm`].
    #[inline]
    #[must_use]
    pub fn trips(&self) -> u64 {
        #[cfg(not(loom))]
        use core::sync::atomic::Ordering;
        #[cfg(loom)]
        use loom::sync::atomic::Ordering;
        self.trips.load(Ordering::Acquire)
    }
}

/// Deterministic [`Resources`] implementation whose [`Resources::check_cancel`] trips on the
/// `k`-th call (`sticky = true`) while optionally forwarding reservations to an inner
/// [`Resources`] account.
#[cfg(feature = "testing")]
pub struct OnIndexCancelResources {
    cancel: OnIndexFailpoint,
    inner: Option<alloc::sync::Arc<dyn Resources + Send + Sync>>,
}

#[cfg(feature = "testing")]
impl OnIndexCancelResources {
    /// Creates an unmetered cancel-failpoint [`Resources`] armed to trip on the `k`-th
    /// `check_cancel()` call (pass `u64::MAX` to count `N` without tripping).
    #[must_use]
    pub fn new(k: u64) -> Self {
        let cancel = OnIndexFailpoint::new();
        cancel.arm(k, true);
        Self {
            cancel,
            inner: None,
        }
    }

    /// Wraps `inner` so every `check_cancel()` / `reserve()` / `try_reserve()` first advances the
    /// deterministic `OnIndex(k)` cancel countdown.
    #[must_use]
    pub fn wrapping(inner: alloc::sync::Arc<dyn Resources + Send + Sync>, k: u64) -> Self {
        let cancel = OnIndexFailpoint::new();
        cancel.arm(k, true);
        Self {
            cancel,
            inner: Some(inner),
        }
    }

    /// Number of `check_cancel()` probes observed.
    #[must_use]
    pub fn seen(&self) -> u64 {
        self.cancel.seen()
    }

    /// Number of times cancellation tripped.
    #[must_use]
    pub fn trips(&self) -> u64 {
        self.cancel.trips()
    }
}

#[cfg(feature = "testing")]
impl Resources for OnIndexCancelResources {
    fn check_cancel(&self) -> Result<()> {
        if self.cancel.step() {
            return Err(Error::query_cancelled(
                crate::CancelKind::UserRequest,
                "on-index cancel failpoint",
            ));
        }
        if let Some(inner) = &self.inner {
            inner.check_cancel()?;
        }
        Ok(())
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.check_cancel()?;
        if let Some(inner) = &self.inner {
            inner.reserve(bytes)?;
        }
        Ok(())
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.check_cancel()?;
        match &self.inner {
            Some(inner) => inner.try_reserve(bytes),
            None => Ok(true),
        }
    }

    fn release(&self, bytes: usize) {
        if let Some(inner) = &self.inner {
            inner.release(bytes);
        }
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        if self.cancel.trips() > 0 {
            return false;
        }
        self.inner
            .as_ref()
            .is_none_or(|i| i.try_claim_lock_free(bytes))
    }

    fn release_lock_free(&self, bytes: usize) {
        if let Some(inner) = &self.inner {
            inner.release_lock_free(bytes);
        }
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|i| i.try_reclaim_for(bytes))
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|i| i.try_reclaim_and_retry(bytes, retry))
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.inner.as_ref().map_or(0, |i| i.oom_failpoint_trips())
    }

    fn metered(&self) -> bool {
        self.inner.as_ref().is_some_and(|i| i.metered())
    }

    fn remaining_bytes(&self) -> Option<usize> {
        self.inner.as_ref().and_then(|i| i.remaining_bytes())
    }

    fn observe_scan_batch(&self, bytes: usize) {
        if let Some(inner) = &self.inner {
            inner.observe_scan_batch(bytes);
        }
    }

    fn scan_batch_headroom(&self) -> usize {
        self.inner.as_ref().map_or(0, |i| i.scan_batch_headroom())
    }

    fn statement(&self) -> SharedResources {
        self.inner
            .as_ref()
            .map_or_else(SharedResources::default, |i| i.statement())
    }

    fn tracked_resources(&self) -> SharedResources {
        self.inner
            .as_ref()
            .map_or_else(SharedResources::default, |i| i.tracked_resources())
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        self.inner.as_ref().and_then(|i| i.as_any())
    }

    fn statement_micros(&self) -> i64 {
        self.inner.as_ref().map_or(0, |i| i.statement_micros())
    }

    fn time_zone(&self) -> &crate::TimeZone {
        self.inner
            .as_ref()
            .map_or(&crate::TimeZone::UTC, |i| i.time_zone())
    }

    fn is_read_only(&self) -> bool {
        self.inner.as_ref().is_some_and(|i| i.is_read_only())
    }

    fn enum_def(&self, id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
        self.inner.as_ref().and_then(|i| i.enum_def(id))
    }

    fn sequence_def(&self, id: crate::SequenceId) -> Option<alloc::sync::Arc<crate::SequenceDef>> {
        self.inner.as_ref().and_then(|i| i.sequence_def(id))
    }

    fn random_u64(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or_else(default_random_u64, |i| i.random_u64())
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.inner.as_ref().map_or((0, 0), |i| i.hash_seed())
    }

    fn is_active_statement(&self) -> bool {
        self.inner.as_ref().is_none_or(|i| i.is_active_statement())
    }

    fn enter_speculative_raw(&self) {
        if let Some(inner) = &self.inner {
            inner.enter_speculative_raw();
        }
    }

    fn exit_speculative_raw(&self) {
        if let Some(inner) = &self.inner {
            inner.exit_speculative_raw();
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use super::*;

    struct Counted {
        held: Cell<usize>,
        limit: usize,
    }

    impl Resources for Counted {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            let next = self.held.get() + bytes;
            if next > self.limit {
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.limit,
                });
            }
            self.held.set(next);
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.held.set(self.held.get() - bytes);
        }
        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &crate::TimeZone {
            &crate::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(&self, _id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    #[test]
    fn a_reservation_returns_its_bytes_when_dropped() {
        let acct = Counted {
            held: Cell::new(0),
            limit: 100,
        };
        {
            let mut r = Reservation::new(&acct);
            assert!(r.try_grow(60).unwrap());
            assert!(!r.try_grow(50).unwrap());
            assert!(r.grow(50).is_err());
            assert_eq!(r.bytes(), 60);
            r.shrink(10);
            assert_eq!(acct.held.get(), 50);
            r.clear();
            assert_eq!(r.bytes(), 0);
            assert_eq!(acct.held.get(), 0);
            assert!(r.try_grow(80).unwrap());
            assert_eq!(acct.held.get(), 80);
        }
        assert_eq!(acct.held.get(), 0);
        assert!(Reservation::capped(&acct, 20, 10).is_err());
        assert_eq!(acct.held.get(), 0);
    }

    #[test]
    fn unmetered_resources_contract() {
        let u = Unmetered { micros: 0 };
        u.check_cancel().unwrap();
        assert!(!u.metered());
        assert_eq!(u.remaining_bytes(), None);
        u.reserve(1024).unwrap();
        assert!(u.try_reserve(1024).unwrap());
        assert!(u.try_claim_lock_free(1024));
        u.release(1024);
        u.release_lock_free(1024);
        assert!(!u.try_reclaim_for(1024));
        assert_eq!(u.statement_micros(), 0);
    }
}
