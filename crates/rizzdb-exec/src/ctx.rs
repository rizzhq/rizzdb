//! The query context (ADR-0080): one per statement execution, passed to every stage,
//! operator and storage call.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use rizzdb_core::ctx::{Resources, SharedResources};
use rizzdb_core::{Error, Result};

/// Shared query-execution budget backing [`QueryCtx`] and every [`rizzdb_core::TrackedVec`]
/// created from [`Resources::tracked_resources`].
struct QueryCtxBudget {
    limit: usize,
    used: AtomicUsize,
    cancelled: AtomicBool,
    statement: SharedResources,
    weak: Weak<Self>,
}

impl QueryCtxBudget {
    fn new(limit: usize, statement: SharedResources) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            limit,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            statement,
            weak: weak.clone(),
        })
    }

    fn try_add_local(&self, bytes: usize) -> std::result::Result<(), usize> {
        if bytes == 0 {
            return Ok(());
        }
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let next = cur.checked_add(bytes).ok_or(usize::MAX)?;
            if next > self.limit {
                return Err(next);
            }
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Resources for QueryCtxBudget {
    fn check_cancel(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(Error::QueryCancelled {
                reason: "canceling statement due to user request".into(),
            });
        }
        self.statement.check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return self.check_cancel();
        }
        if let Err(used) = self.try_add_local(bytes) {
            return Err(Error::MemoryBudgetExceeded {
                used,
                budget: self.limit,
            });
        }
        if let Err(e) = self.statement.get().reserve(bytes) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
            return Err(e);
        }
        Ok(())
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        if self.cancelled.load(Ordering::Relaxed) {
            self.check_cancel()?;
        }
        if self.try_add_local(bytes).is_err() {
            return Ok(false);
        }
        match self.statement.get().try_reserve(bytes) {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                Ok(false)
            }
            Err(e) => {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.used.fetch_sub(bytes, Ordering::Relaxed);
        self.statement.get().release(bytes);
    }

    fn metered(&self) -> bool {
        self.limit != usize::MAX || self.statement.get().metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        let own = (self.limit != usize::MAX)
            .then(|| self.limit.saturating_sub(self.used.load(Ordering::Relaxed)));
        match (own, self.statement.get().remaining_bytes()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn statement(&self) -> SharedResources {
        self.statement.clone()
    }

    fn tracked_resources(&self) -> SharedResources {
        match self.weak.upgrade() {
            Some(this) => SharedResources::new(this as Arc<dyn Resources + Send + Sync>),
            None => self.statement.clone(),
        }
    }

    fn statement_micros(&self) -> i64 {
        self.statement.get().statement_micros()
    }

    fn random_u64(&self) -> u64 {
        self.statement.get().random_u64()
    }

    fn enter_speculative_raw(&self) {
        self.statement.get().enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.statement.get().exit_speculative_raw();
    }
}

/// A statement's memory account, cancel state and statement time.
pub struct QueryCtx {
    budget: Arc<QueryCtxBudget>,
    max_scan_batch: AtomicUsize,
    micros: OnceLock<i64>,
    /// Reads the statement time when there is no statement to ask.
    clock: Option<fn() -> i64>,
    /// The values of the functions that read the system catalog, as the snapshot sees it.
    catalog_funcs: Option<std::sync::Arc<CatalogFuncs>>,
}

/// The functions that read the system catalog ([`crate::funcs::CATALOG_FUNCTIONS`]): the value
/// of `name` on its arguments, `None` for another name.
pub type CatalogFuncs =
    dyn Fn(&str, &[rizzdb_core::Value]) -> Option<Result<rizzdb_core::Value>> + Send + Sync;

impl QueryCtx {
    /// A context allowing `limit` bytes of operator state, with the statement time `micros`.
    #[must_use]
    pub fn new(limit: usize, micros: i64) -> Self {
        Self {
            budget: QueryCtxBudget::new(limit, SharedResources::default()),
            max_scan_batch: AtomicUsize::new(0),
            micros: OnceLock::from(micros),
            clock: None,
            catalog_funcs: None,
        }
    }

    /// A context of `statement`: its cancellation, memory account and time.
    #[must_use]
    pub fn over(statement: SharedResources) -> Self {
        Self {
            budget: QueryCtxBudget::new(usize::MAX, statement),
            max_scan_batch: AtomicUsize::new(0),
            micros: OnceLock::new(),
            clock: None,
            catalog_funcs: None,
        }
    }

    /// This context, reading the statement time from `clock` (once, when first asked) if it
    /// has no statement.
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = Some(clock);
        self
    }

    /// This context, answering the catalog functions with `funcs`.
    #[must_use]
    pub fn with_catalog_funcs(mut self, funcs: std::sync::Arc<CatalogFuncs>) -> Self {
        self.catalog_funcs = Some(funcs);
        self
    }

    /// The catalog functions of the statement, if it has them.
    #[must_use]
    pub fn catalog_funcs(&self) -> Option<&CatalogFuncs> {
        self.catalog_funcs.as_deref()
    }

    /// Cancels the statement: the next check fails.
    pub fn cancel(&self) {
        self.budget.cancelled.store(true, Ordering::Relaxed);
    }

    /// Bytes currently reserved.
    #[must_use]
    pub fn used(&self) -> usize {
        self.budget.used.load(Ordering::Relaxed)
    }
}

impl Resources for QueryCtx {
    fn check_cancel(&self) -> Result<()> {
        self.budget.check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.budget.reserve(bytes)
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.budget.try_reserve(bytes)
    }

    fn release(&self, bytes: usize) {
        self.budget.release(bytes);
    }

    fn metered(&self) -> bool {
        self.budget.metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        self.budget.remaining_bytes()
    }

    fn observe_scan_batch(&self, bytes: usize) {
        self.max_scan_batch.fetch_max(bytes, Ordering::Relaxed);
    }

    fn scan_batch_headroom(&self) -> usize {
        self.max_scan_batch.load(Ordering::Relaxed)
    }

    fn statement(&self) -> SharedResources {
        self.budget.statement()
    }

    fn tracked_resources(&self) -> SharedResources {
        SharedResources::new(Arc::clone(&self.budget) as Arc<dyn Resources + Send + Sync>)
    }

    fn statement_micros(&self) -> i64 {
        *self.micros.get_or_init(|| match self.clock {
            Some(clock) if !self.budget.statement.is_some() => clock(),
            _ => self.budget.statement.get().statement_micros(),
        })
    }

    fn random_u64(&self) -> u64 {
        self.budget.random_u64()
    }

    fn enter_speculative_raw(&self) {
        self.budget.enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.budget.exit_speculative_raw();
    }
}

/// Non-latching [`Resources`] adapter for speculative pre-emit execution paths (such as
/// `PreAggJoin` before falling back to Grace hash join + spilled `HashAggregate`).
///
/// Routes [`Resources::reserve`] through [`Resources::try_reserve`] so hitting the memory budget
/// returns `Err(Error::MemoryBudgetExceeded)` without latching `exceeded` on the underlying
/// `Statement`, allowing the caller to drop speculative reservations and execute a spilling plan
/// on the same statement (`ADR-0080`).
pub(crate) struct SoftResources<'a>(pub(crate) &'a dyn Resources);

impl Resources for SoftResources<'_> {
    fn check_cancel(&self) -> Result<()> {
        self.0.check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        if self.0.try_reserve(bytes)? {
            Ok(())
        } else {
            Err(Error::MemoryBudgetExceeded {
                used: bytes,
                budget: self.0.remaining_bytes().unwrap_or(0),
            })
        }
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.0.try_reserve(bytes)
    }

    fn release(&self, bytes: usize) {
        self.0.release(bytes);
    }

    fn metered(&self) -> bool {
        self.0.metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        self.0.remaining_bytes()
    }

    fn observe_scan_batch(&self, bytes: usize) {
        self.0.observe_scan_batch(bytes);
    }

    fn scan_batch_headroom(&self) -> usize {
        self.0.scan_batch_headroom()
    }

    fn statement(&self) -> SharedResources {
        self.0.statement()
    }

    fn tracked_resources(&self) -> SharedResources {
        self.0.tracked_resources()
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.0.as_any()
    }

    fn statement_micros(&self) -> i64 {
        self.0.statement_micros()
    }

    fn random_u64(&self) -> u64 {
        self.0.random_u64()
    }

    fn enter_speculative_raw(&self) {
        self.0.enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.0.exit_speculative_raw();
    }
}
