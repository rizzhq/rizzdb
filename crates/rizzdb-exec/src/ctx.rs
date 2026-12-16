//! The query context (ADR-0080): one per statement execution, passed to every stage,
//! operator and storage call.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rizzdb_core::ctx::Resources;
use rizzdb_core::{Error, Result};

/// A statement's memory account, cancel state and statement time.
pub struct QueryCtx {
    limit: usize,
    used: AtomicUsize,
    cancelled: AtomicBool,
    micros: OnceLock<i64>,
    /// Where the statement time comes from when it is first read.
    clock: Option<fn() -> i64>,
    /// A cancel check of the caller's, such as the old engine's statement deadline while both
    /// engines exist.
    outer_cancel: Option<fn() -> Result<()>>,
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
            cancelled: AtomicBool::new(false),
            micros: OnceLock::from(micros),
            clock: None,
            outer_cancel: None,
            catalog_funcs: None,
        }
    }

    /// A context allowing `limit` bytes of operator state, whose statement time `clock` gives
    /// when it is first read (reading a clock can be a system call).
    #[must_use]
    pub fn with_clock(limit: usize, clock: fn() -> i64) -> Self {
        Self {
            clock: Some(clock),
            micros: OnceLock::new(),
            ..Self::new(limit, 0)
        }
    }

    /// This context, also failing its cancel check when `check` fails.
    #[must_use]
    pub fn with_cancel_check(mut self, check: fn() -> Result<()>) -> Self {
        self.outer_cancel = Some(check);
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
        self.outer_cancel.map_or(Ok(()), |f| f())
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.check_cancel()?;
        let used = self.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if used > self.limit {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
            return Err(Error::MemoryBudgetExceeded {
                used,
                budget: self.limit,
            });
        }
        Ok(())
    }

    fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }

    fn metered(&self) -> bool {
        self.limit != usize::MAX
    }

    fn statement_micros(&self) -> i64 {
        *self
            .micros
            .get_or_init(|| self.clock.map_or(0, |clock| clock()))
    }
}
