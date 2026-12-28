//! The statement's resources as code below the query engine sees them (ADR-0080): memory
//! accounting, cancellation and the statement time, passed explicitly instead of read from a
//! thread-local.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::{Error, Result};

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
    fn tracked_resources(&self) -> SharedResources {
        self.statement()
    }

    /// These resources as [`std::any::Any`], so the layer that made them can reach its own
    /// statement state (the plans it reports); none by default.
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        None
    }

    /// The statement time, microseconds since the Unix epoch in UTC, fixed for the statement
    /// (`now()`, `CURRENT_TIMESTAMP`).
    fn statement_micros(&self) -> i64;

    /// Generates a pseudo-random `u64` for SQL functions such as `gen_random_uuid()`.
    ///
    /// Production statements wire this to `Vfs::random_u64` (`StdVfs` OS entropy or `SimVfs`
    /// seeded stream; `ADR-0011`). Standalone resources without a VFS fall back to
    /// [`default_random_u64`].
    fn random_u64(&self) -> u64 {
        default_random_u64()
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

    /// Whether there are resources (a statement is running).
    #[must_use]
    pub fn is_some(&self) -> bool {
        self.0.is_some()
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
    fn metered(&self) -> bool {
        false
    }
    fn statement_micros(&self) -> i64 {
        self.micros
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
}
