//! The statement's resources as code below the query engine sees them (ADR-0080): memory
//! accounting, cancellation and the statement time, passed explicitly instead of read from a
//! thread-local.

use crate::{Error, Result};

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

    /// The statement these resources belong to, as storage holds it beyond one call (a scan's
    /// `LIKE` filters poll its cancellation); none by default.
    fn statement(&self) -> SharedResources {
        SharedResources::default()
    }

    /// These resources as [`std::any::Any`], so the layer that made them can reach its own
    /// statement state (the plans it reports); none by default.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// The statement time, microseconds since the Unix epoch in UTC, fixed for the statement
    /// (`now()`, `CURRENT_TIMESTAMP`).
    fn statement_micros(&self) -> i64;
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

    /// Returns up to `bytes` of this reservation.
    pub fn shrink(&mut self, bytes: usize) {
        let n = bytes.min(self.bytes);
        if n > 0 {
            self.res.release(n);
            self.bytes -= n;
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
pub struct SharedResources(Option<std::sync::Arc<dyn Resources + Send + Sync>>);

impl std::fmt::Debug for SharedResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SharedResources")
            .field(&self.0.is_some())
            .finish()
    }
}

impl SharedResources {
    /// The resources `res`.
    pub fn new(res: std::sync::Arc<dyn Resources + Send + Sync>) -> Self {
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
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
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
    use std::cell::Cell;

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
            r.grow(60).unwrap();
            assert!(r.grow(50).is_err());
            assert_eq!(r.bytes(), 60);
            r.shrink(10);
            assert_eq!(acct.held.get(), 50);
        }
        assert_eq!(acct.held.get(), 0);
        assert!(Reservation::capped(&acct, 20, 10).is_err());
        assert_eq!(acct.held.get(), 0);
    }
}
