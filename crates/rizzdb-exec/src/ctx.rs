//! The query context (ADR-0080): one per statement execution, passed to every stage,
//! operator and storage call.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rizzdb_core::ctx::{Resources, SharedResources};
use rizzdb_core::{Error, Result};

/// A statement's memory account, cancel state and statement time.
pub struct QueryCtx {
    limit: usize,
    used: AtomicUsize,
    max_scan_batch: AtomicUsize,
    cancelled: AtomicBool,
    micros: OnceLock<i64>,
    /// Reads the statement time when there is no statement to ask.
    clock: Option<fn() -> i64>,
    /// The statement this execution belongs to: its cancellation, memory account and time.
    statement: SharedResources,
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
            limit,
            used: AtomicUsize::new(0),
            max_scan_batch: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            micros: OnceLock::from(micros),
            clock: None,
            statement: SharedResources::default(),
            catalog_funcs: None,
        }
    }

    /// A context of `statement`: its cancellation, memory account and time.
    #[must_use]
    pub fn over(statement: SharedResources) -> Self {
        Self {
            micros: OnceLock::new(),
            statement,
            ..Self::new(usize::MAX, 0)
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
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Bytes currently reserved.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
}

impl Resources for QueryCtx {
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
        let used = self.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if used > self.limit {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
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
        let used = self.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if used > self.limit {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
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
        self.used.fetch_sub(bytes, Ordering::Relaxed);
        self.statement.get().release(bytes);
    }

    fn metered(&self) -> bool {
        self.limit != usize::MAX || self.statement.get().metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        let own = (self.limit != usize::MAX).then(|| self.limit.saturating_sub(self.used()));
        match (own, self.statement.get().remaining_bytes()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn observe_scan_batch(&self, bytes: usize) {
        self.max_scan_batch.fetch_max(bytes, Ordering::Relaxed);
    }

    fn scan_batch_headroom(&self) -> usize {
        self.max_scan_batch.load(Ordering::Relaxed)
    }

    fn statement(&self) -> SharedResources {
        self.statement.clone()
    }

    fn statement_micros(&self) -> i64 {
        *self.micros.get_or_init(|| match self.clock {
            Some(clock) if !self.statement.is_some() => clock(),
            _ => self.statement.get().statement_micros(),
        })
    }
}
