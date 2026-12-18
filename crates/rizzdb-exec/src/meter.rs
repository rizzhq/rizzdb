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
}

impl Drop for Meter<'_> {
    fn drop(&mut self) {
        let n = self.held.get();
        if n > 0 {
            self.res.release(n);
        }
    }
}
