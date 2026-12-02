//! Phase 64 (`#37`): a memory pool shared by the queries of one database.
//!
//! A query run under a pool ([`QueryMemoryPool::run`]) charges the bytes it keeps while it
//! runs: a scan batch held whole, a sort's input, the output batches it collects, its aggregate
//! groups, a join's materialized result. A charge is never refunded before the query ends (an
//! upper bound of what it held at once); the query's charges return to the pool when it ends,
//! however it ends. Operators check the pool at batch boundaries: a query whose charges take
//! the pool past its limit fails with `MemoryBudgetExceeded` (and frees its memory) instead of
//! growing the process: concurrent queries share the limit, so a cheap query is never queued
//! behind a heavy one, and the heavy ones together stay under it.
//!
//! Charging is per thread (the query runs on the caller's thread); outside a pool, charges and
//! checks are no-ops.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rizzdb_core::{Batch, Column, ColumnVec, Error, Result, ResultBatch};

/// The memory a database's queries may hold at once (module docs).
#[derive(Debug)]
pub struct QueryMemoryPool {
    limit: usize,
    used: AtomicUsize,
}

/// The pool of the query running on this thread, and what that query charged.
struct Meter {
    pool: Arc<QueryMemoryPool>,
    charged: usize,
    exceeded: Option<usize>,
}

thread_local! {
    static CURRENT: RefCell<Option<Meter>> = const { RefCell::new(None) };
}

/// Ends the metered query: returns its charges to the pool, even on a panic.
struct Release;

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(m) = CURRENT.with(|c| c.borrow_mut().take()) {
            m.pool.used.fetch_sub(m.charged, Ordering::Relaxed);
        }
    }
}

impl QueryMemoryPool {
    /// A pool of `limit` bytes.
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
        })
    }

    /// The limit in bytes.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// The bytes the running queries hold.
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// Runs one query under this pool. A query already metered on this thread (a nested call)
    /// keeps its meter.
    ///
    /// # Errors
    ///
    /// `f`'s; `MemoryBudgetExceeded` when the query's charges take the pool past its limit.
    pub fn run<T>(self: &Arc<Self>, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if CURRENT.with(|c| c.borrow().is_some()) {
            return f();
        }
        CURRENT.with(|c| {
            *c.borrow_mut() = Some(Meter {
                pool: Arc::clone(self),
                charged: 0,
                exceeded: None,
            });
        });
        let _release = Release;
        let out = f()?;
        check()?;
        Ok(out)
    }
}

/// Charges `bytes` to the running query's pool (no-op outside a pool). A charge past the
/// limit is reported by the next [`check`].
pub(crate) fn charge(bytes: usize) {
    CURRENT.with(|c| {
        if let Some(m) = c.borrow_mut().as_mut() {
            m.charged += bytes;
            let used = m.pool.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
            if used > m.pool.limit && m.exceeded.is_none() {
                m.exceeded = Some(used);
            }
        }
    });
}

/// `MemoryBudgetExceeded` when a charge of the running query took its pool past the limit.
///
/// # Errors
///
/// As above.
pub(crate) fn check() -> Result<()> {
    CURRENT.with(|c| match c.borrow().as_ref() {
        Some(Meter {
            pool,
            exceeded: Some(used),
            ..
        }) => Err(Error::MemoryBudgetExceeded {
            used: *used,
            budget: pool.limit,
        }),
        _ => Ok(()),
    })
}

/// [`charge`] then [`check`].
///
/// # Errors
///
/// As [`check`].
pub(crate) fn charge_checked(bytes: usize) -> Result<()> {
    charge(bytes);
    check()
}

/// Whether a pool meters this thread (callers skip the size estimate otherwise).
pub(crate) fn metered() -> bool {
    CURRENT.with(|c| c.borrow().is_some())
}

/// The heap bytes of one `Arc<str>` / `Arc<[u8]>` value beyond its length: the slice pointer
/// in the column (16), the `Arc` header (16) and the allocator's rounding and header (~16).
const VALUE_OVERHEAD: usize = 48;

/// About the heap and inline bytes of `rows` rows of `cols`.
pub(crate) fn columns_bytes(cols: &[Column], rows: usize) -> usize {
    let mut bytes = rows * (cols.len() * std::mem::size_of::<i64>() + 1);
    for col in cols {
        match col.data() {
            ColumnVec::Text(v) => {
                bytes += v.iter().map(|s| s.len() + VALUE_OVERHEAD).sum::<usize>();
            }
            ColumnVec::Dict(d) => {
                bytes += d
                    .dict
                    .iter()
                    .chain(d.extra().iter())
                    .map(|s| s.len())
                    .sum::<usize>();
            }
            ColumnVec::Json(v) => {
                bytes += v
                    .iter()
                    .map(|j| j.as_str().len() + VALUE_OVERHEAD)
                    .sum::<usize>();
            }
            ColumnVec::Bytes(v) => {
                bytes += v.iter().map(|b| b.len() + VALUE_OVERHEAD).sum::<usize>();
            }
            _ => {}
        }
    }
    bytes
}

/// [`charge`] a batch kept whole (no-op outside a pool).
pub(crate) fn charge_batch(batch: &Batch) {
    if metered() {
        charge(columns_bytes(&batch.columns, batch.len()) + batch.len() * 8);
    }
}

/// [`charge`] an output batch kept (no-op outside a pool).
pub(crate) fn charge_result(batch: &ResultBatch) {
    if metered() {
        charge(columns_bytes(batch.columns(), batch.len()));
    }
}

/// The bytes charged per aggregate group (its key, slots and index entry).
pub(crate) const GROUP_BYTES: usize = 160;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charges_fail_past_the_limit_and_return_at_the_end() {
        let pool = QueryMemoryPool::new(1000);
        assert!(pool.run(|| charge_checked(600)).is_ok());
        assert_eq!(pool.used(), 0, "returned at the end");
        let err = pool.run(|| {
            charge_checked(600)?;
            charge_checked(600)
        });
        assert!(matches!(
            err,
            Err(Error::MemoryBudgetExceeded { budget: 1000, .. })
        ));
        assert_eq!(pool.used(), 0, "returned after a failure");
        // Outside a pool, charges are free.
        assert!(charge_checked(usize::MAX / 2).is_ok());
    }
}
