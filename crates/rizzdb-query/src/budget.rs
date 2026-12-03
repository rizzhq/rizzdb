//! Phase 64 (ISS-0037): a memory pool shared by the queries of one database.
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
    /// What is left of the query's [`FREE_BYTES`].
    free: usize,
    charged: usize,
    exceeded: Option<usize>,
}

/// The first bytes of every query are not charged to the pool: a point read, a checkout's
/// statements or a page of a listing run even while heavy queries hold the whole pool (the
/// pool bounds the heavy ones; `FREE_BYTES` times the concurrent queries is its slack).
pub(crate) const FREE_BYTES: usize = 256 * 1024;

thread_local! {
    static CURRENT: RefCell<Option<Meter>> = const { RefCell::new(None) };
}

/// Ends the metered query: returns its charges to the pool, even on a panic.
struct Release;

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(m) = CURRENT.with(|c| c.borrow_mut().take()) {
            m.pool.used.fetch_sub(m.charged, Ordering::Relaxed);
            rizzdb_core::profile::count(
                rizzdb_core::profile::Counter::MemoryBytes,
                (m.charged + FREE_BYTES - m.free) as u64,
            );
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
                free: FREE_BYTES,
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

/// Charges `bytes` to the running query's pool (no-op outside a pool). A charge that would
/// take the pool past its limit is refused without incrementing the shared counter (so an
/// oversized query never poisons concurrent queries) and is reported by the next [`check`].
pub(crate) fn charge(bytes: usize) {
    if bytes == 0 {
        return;
    }
    CURRENT.with(|c| {
        if let Some(m) = c.borrow_mut().as_mut() {
            if m.exceeded.is_some() {
                return;
            }
            // The query's free allowance first: a small query never depends on the pool.
            let from_free = bytes.min(m.free);
            m.free -= from_free;
            let bytes = bytes - from_free;
            if bytes == 0 {
                return;
            }
            let mut cur = m.pool.used.load(Ordering::Relaxed);
            loop {
                let next = cur.saturating_add(bytes);
                if next > m.pool.limit {
                    m.exceeded = Some(next);
                    return;
                }
                match m.pool.used.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        m.charged += bytes;
                        return;
                    }
                    Err(actual) => cur = actual,
                }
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

/// Approximate heap + inline bytes of a single [`rizzdb_core::Value`].
pub(crate) fn value_bytes(v: &rizzdb_core::Value) -> usize {
    let heap = match v {
        rizzdb_core::Value::Text(s) => s.len() + VALUE_OVERHEAD,
        rizzdb_core::Value::Json(j) => j.as_str().len() + VALUE_OVERHEAD,
        rizzdb_core::Value::Bytes(b) => b.len() + VALUE_OVERHEAD,
        _ => 0,
    };
    std::mem::size_of::<rizzdb_core::Value>() + heap
}

/// Approximate bytes of materializing `rs` into `Vec<Vec<Value>>` rows.
pub(crate) fn result_rows_bytes(rs: &crate::ResultSet) -> usize {
    let mut bytes = rs.row_count() * std::mem::size_of::<Vec<rizzdb_core::Value>>();
    for b in rs.batches() {
        let n = b.len();
        bytes += n * b.columns().len() * std::mem::size_of::<rizzdb_core::Value>();
        for col in b.columns() {
            match col.data() {
                ColumnVec::Text(v) => {
                    bytes += v.iter().map(|s| s.len() + VALUE_OVERHEAD).sum::<usize>();
                }
                ColumnVec::Dict(d) => {
                    bytes += d
                        .dict
                        .iter()
                        .chain(d.extra().iter())
                        .map(|s| s.len() + VALUE_OVERHEAD)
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
    }
    bytes
}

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
        assert!(
            pool.run(|| {
                charge(FREE_BYTES);
                charge_checked(600)
            })
            .is_ok()
        );
        assert_eq!(pool.used(), 0, "returned at the end");
        let err = pool.run(|| {
            charge(FREE_BYTES);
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

    #[test]
    #[allow(clippy::disallowed_methods)] // OS thread to test cross-thread pool isolation
    fn oversized_charge_does_not_poison_concurrent_queries() {
        let pool = QueryMemoryPool::new(1000);
        let p2 = Arc::clone(&pool);
        pool.run(|| {
            charge(FREE_BYTES);
            charge_checked(600)?;
            // A concurrent runaway query tries to reserve 500 bytes (would exceed 1000),
            // fails without incrementing pool.used, and leaves our query unharmed.
            let other = std::thread::spawn(move || {
                p2.run(|| {
                    charge(FREE_BYTES);
                    charge(500);
                    check()
                })
            })
            .join()
            .expect("join");
            assert!(matches!(
                other,
                Err(Error::MemoryBudgetExceeded {
                    used: 1100,
                    budget: 1000
                })
            ));
            assert_eq!(pool.used(), 600);
            charge_checked(300)?;
            assert_eq!(pool.used(), 900);
            Ok(())
        })
        .expect("innocent query must succeed");
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn a_small_query_runs_while_the_pool_is_full() {
        let pool = QueryMemoryPool::new(1000);
        pool.run(|| {
            charge(FREE_BYTES);
            charge_checked(1000)?;
            assert_eq!(pool.used(), 1000);
            Ok(())
        })
        .expect("fills the pool");
        // Held by another query: emulate with a pool already at its limit.
        pool.used.store(1000, Ordering::Relaxed);
        assert!(pool.run(|| charge_checked(FREE_BYTES)).is_ok());
        assert!(pool.run(|| charge_checked(FREE_BYTES + 1)).is_err());
        pool.used.store(0, Ordering::Relaxed);
    }
}
