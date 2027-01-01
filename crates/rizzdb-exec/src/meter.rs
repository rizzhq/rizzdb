//! The memory account of a blocking operator's hash tables (ADR-0080): charges go to the
//! statement's [`Resources`] as they happen, a refusal is kept and reported at the operator's
//! next check, and everything charged is returned when the meter is dropped.

use std::cell::{Cell, RefCell};

use rizzdb_core::ctx::Resources;
use rizzdb_core::{Error, Result};

/// Bytes counted per group of a grouping hash table besides its keys.
pub const GROUP_BYTES: usize = 160;

/// A statement's memory and cancellation as an operator's hot loops use them.
pub struct Meter<'a> {
    res: &'a dyn Resources,
    held: Cell<usize>,
    refused: RefCell<Option<Error>>,
    /// When true, uses `try_reserve` so a budget refusal signals spill without latching
    /// `MemoryBudgetExceeded` on the underlying statement.
    soft: bool,
    budget_hit: Cell<bool>,
}

impl<'a> Meter<'a> {
    /// A meter drawing on `res`.
    pub fn new(res: &'a dyn Resources) -> Self {
        Self {
            res,
            held: Cell::new(0),
            refused: RefCell::new(None),
            soft: false,
            budget_hit: Cell::new(false),
        }
    }

    /// A spillable meter drawing on `res` via `try_reserve` so exceeding the budget sets
    /// [`Self::budget_exceeded`] without latching `MemoryBudgetExceeded` on `res`.
    pub fn new_spillable(res: &'a dyn Resources) -> Self {
        Self {
            res,
            held: Cell::new(0),
            refused: RefCell::new(None),
            soft: true,
            budget_hit: Cell::new(false),
        }
    }

    /// Whether a spillable meter encountered a budget refusal.
    #[must_use]
    pub fn budget_exceeded(&self) -> bool {
        self.budget_hit.get()
    }

    /// Whether any refusal (hard error or soft spill trigger) has been recorded.
    #[must_use]
    pub fn is_refused(&self) -> bool {
        self.budget_hit.get() || self.refused.borrow().is_some()
    }

    /// Returns a [`rizzdb_core::ctx::SharedResources`] handle for [`rizzdb_core::TrackedVec`]
    /// collections owned by operators metered through `self`.
    #[must_use]
    pub fn tracked_resources(&self) -> rizzdb_core::ctx::SharedResources {
        self.res.tracked_resources()
    }

    /// Records a refusal returned by a [`rizzdb_core::TrackedVec`] allocation, treating
    /// `MemoryBudgetExceeded` on a spillable meter as a soft spill signal.
    pub fn record_refusal(&self, err: Error) {
        if self.budget_hit.get() || self.refused.borrow().is_some() {
            return;
        }
        if self.soft && matches!(err, Error::MemoryBudgetExceeded { .. }) {
            self.budget_hit.set(true);
            return;
        }
        *self.refused.borrow_mut() = Some(err);
    }

    /// Whether charges count against a limit (a caller may skip measuring them).
    pub fn metered(&self) -> bool {
        self.res.metered()
    }

    /// Counts `bytes`; a refusal is kept for [`Meter::check`].
    pub fn charge(&self, bytes: usize) {
        if bytes == 0 || self.budget_hit.get() || self.refused.borrow().is_some() {
            return;
        }
        if self.soft {
            match self.res.try_reserve(bytes) {
                Ok(true) => self.held.set(self.held.get().saturating_add(bytes)),
                Ok(false) => self.budget_hit.set(true),
                Err(e) => *self.refused.borrow_mut() = Some(e),
            }
            return;
        }
        match self.res.reserve(bytes) {
            Ok(()) => self.held.set(self.held.get().saturating_add(bytes)),
            Err(e) => *self.refused.borrow_mut() = Some(e),
        }
    }

    /// Charges `bytes` and returns `true` iff the meter accepted the reservation (not refused or
    /// over budget).
    pub fn try_charge(&self, bytes: usize) -> bool {
        if self.is_refused() {
            return false;
        }
        self.charge(bytes);
        !self.is_refused()
    }

    /// Returns up to `bytes` of previously charged memory back to the underlying `Resources`.
    pub fn release(&self, bytes: usize) {
        let cur = self.held.get();
        let give = bytes.min(cur);
        if give > 0 {
            self.held.set(cur - give);
            self.res.release(give);
        }
    }

    /// The first refusal since the meter was made, or the cancel reason.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` or the cancel reason.
    pub fn check(&self) -> Result<()> {
        if let Some(e) = self.refused.borrow().as_ref() {
            return Err(e.clone());
        }
        if self.budget_hit.get() {
            return Err(Error::MemoryBudgetExceeded {
                used: self.held.get(),
                budget: self.held.get(),
            });
        }
        self.res.check_cancel()
    }

    /// The cancel reason, if the statement is cancelled.
    ///
    /// # Errors
    ///
    /// The cancel reason.
    pub fn check_cancel(&self) -> Result<()> {
        self.res.check_cancel()
    }

    /// Underlying [`Resources`] handle for cancellation and hash-seed propagation.
    #[inline]
    #[must_use]
    pub fn resources(&self) -> &'a dyn Resources {
        self.res
    }

    /// Per-statement 128-bit hash seed from the underlying [`Resources`].
    #[inline]
    #[must_use]
    pub fn hash_seed(&self) -> (u64, u64) {
        self.res.hash_seed()
    }
}

impl Drop for Meter<'_> {
    fn drop(&mut self) {
        let n = self.held.get();
        if n > 0 {
            self.res.release(n);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    struct MockResources {
        budget: usize,
        metered: bool,
        used: Cell<usize>,
        releases: Cell<usize>,
        cancelled: Cell<bool>,
    }

    impl MockResources {
        fn new(budget: usize, metered: bool) -> Self {
            Self {
                budget,
                metered,
                used: Cell::new(0),
                releases: Cell::new(0),
                cancelled: Cell::new(false),
            }
        }
    }

    impl Resources for MockResources {
        fn check_cancel(&self) -> Result<()> {
            if self.cancelled.get() {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        }

        fn reserve(&self, bytes: usize) -> Result<()> {
            self.check_cancel()?;
            let next = self.used.get().saturating_add(bytes);
            if next > self.budget {
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.budget,
                });
            }
            self.used.set(next);
            Ok(())
        }

        fn release(&self, bytes: usize) {
            self.releases.set(self.releases.get() + 1);
            self.used.set(self.used.get().saturating_sub(bytes));
        }

        fn metered(&self) -> bool {
            self.metered
        }

        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    #[test]
    fn meter_hard_charge_check_cancel_and_drop_release() {
        let res = MockResources::new(100, true);
        {
            let m = Meter::new(&res);
            assert!(m.metered());
            assert!(!m.budget_exceeded());
            // Zero-byte charge must be a no-op and must not trigger release on drop.
            m.charge(0);
            assert_eq!(res.used.get(), 0);
            m.check().unwrap();
            m.check_cancel().unwrap();
        }
        assert_eq!(res.releases.get(), 0);

        let unmetered = MockResources::new(100, false);
        assert!(!Meter::new(&unmetered).metered());

        {
            let m = Meter::new(&res);
            m.charge(60);
            assert_eq!(res.used.get(), 60);
            m.check().unwrap();
            // Exceeding hard budget latches `MemoryBudgetExceeded` and ignores subsequent charges.
            m.charge(50);
            assert_eq!(res.used.get(), 60);
            assert!(matches!(m.check(), Err(Error::MemoryBudgetExceeded { .. })));
            m.charge(10);
            assert_eq!(res.used.get(), 60);
        }
        assert_eq!(res.used.get(), 0);
        assert_eq!(res.releases.get(), 1);

        res.cancelled.set(true);
        let m = Meter::new(&res);
        assert!(matches!(
            m.check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(m.check(), Err(Error::QueryCancelled { .. })));
    }

    #[test]
    fn meter_spillable_sets_budget_exceeded_and_releases_on_drop() {
        let res = MockResources::new(100, true);
        {
            let m = Meter::new_spillable(&res);
            m.charge(40);
            assert!(!m.budget_exceeded());
            assert_eq!(res.used.get(), 40);
            m.charge(80);
            assert!(m.budget_exceeded());
            // Subsequent charges after budget_hit must be ignored.
            m.charge(10);
            assert_eq!(res.used.get(), 40);
            assert!(matches!(
                m.check(),
                Err(Error::MemoryBudgetExceeded {
                    used: 40,
                    budget: 40
                })
            ));
        }
        assert_eq!(res.used.get(), 0);
        assert_eq!(res.releases.get(), 1);
    }
}
