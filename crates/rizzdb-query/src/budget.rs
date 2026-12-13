//! Memory pool shared by the queries of one database.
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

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
    /// Pool bytes currently held by this query (reduced by [`release`] when stages drop).
    charged: usize,
    /// Peak pool bytes held simultaneously by this query (for `Counter::MemoryBytes`).
    peak_charged: usize,
    exceeded: Option<usize>,
}

/// Cooperative statement deadline and cancellation state for the query running on this thread.
struct QueryControl {
    deadline: Option<Instant>,
    cancelled: Option<Arc<AtomicBool>>,
    disconnect_check: Option<Box<dyn Fn() -> bool>>,
    /// Latched once cancellation/timeout/disconnect fires so every subsequent `check_cancel`
    /// returns `Err(QueryCancelled)` immediately without waiting for the next sample tick.
    tripped: Option<&'static str>,
    /// Check counter so `Instant::now()` and socket `peek` are sampled at most every 16 ticks.
    ticks: u32,
}

/// The first bytes of every query are not charged to the pool: a point read, a checkout's
/// statements or a page of a listing run even while heavy queries hold the whole pool (the
/// pool bounds the heavy ones; `FREE_BYTES` times the concurrent queries is its slack).
pub(crate) const FREE_BYTES: usize = 256 * 1024;

thread_local! {
    static CURRENT: RefCell<Option<Meter>> = const { RefCell::new(None) };
    static CONTROL: RefCell<Option<QueryControl>> = const { RefCell::new(None) };
}

/// Ends the metered query: returns its charges to the pool, even on a panic.
struct Release;

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(m) = CURRENT.with(|c| c.borrow_mut().take()) {
            if m.charged > 0 {
                m.pool.used.fetch_sub(m.charged, Ordering::Relaxed);
            }
            rizzdb_core::profile::count(
                rizzdb_core::profile::Counter::MemoryBytes,
                (m.peak_charged + FREE_BYTES - m.free) as u64,
            );
        }
    }
}

/// Restores any outer [`QueryControl`] when a nested scope exits (even on panic).
struct ControlGuard {
    prev: Option<QueryControl>,
    prev_core_hook: Option<rizzdb_core::QueryCancelHook>,
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        rizzdb_core::set_query_cancel_hook(self.prev_core_hook);
        CONTROL.with(|c| {
            *c.borrow_mut() = self.prev.take();
        });
    }
}

/// Runs `f` with a cooperative statement `deadline` and/or atomic `cancelled` flag.
///
/// Operators poll `check_cancel` across scan/join/sort/expression loops and return
/// [`Error::QueryCancelled`] promptly if the deadline expires or `cancelled` becomes `true`.
pub fn with_query_control<T>(
    deadline: Option<Instant>,
    cancelled: Option<Arc<AtomicBool>>,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_query_control_hook(deadline, cancelled, None, f)
}

/// Like [`with_query_control`], also accepting an optional periodic `disconnect_check` callback
/// (returns `true` if the client connection was closed/reset).
pub fn with_query_control_hook<T>(
    deadline: Option<Instant>,
    cancelled: Option<Arc<AtomicBool>>,
    disconnect_check: Option<Box<dyn Fn() -> bool>>,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if deadline.is_none() && cancelled.is_none() && disconnect_check.is_none() {
        return f();
    }
    let prev = CONTROL.with(|c| {
        c.borrow_mut().replace(QueryControl {
            deadline,
            cancelled,
            disconnect_check,
            tripped: None,
            ticks: 0,
        })
    });
    let prev_core_hook = rizzdb_core::set_query_cancel_hook(Some(check_cancel));
    let _guard = ControlGuard {
        prev,
        prev_core_hook,
    };
    check_cancel_now()?;
    f()
}

/// Checks whether the current query's cancellation flag, statement deadline, or disconnect
/// hook has fired. Cheap in tight loops: samples wall-clock deadline and disconnect hook every
/// 16 calls while checking the atomic flag and latched reason on every call.
#[allow(clippy::disallowed_methods)] // cooperative wall-clock statement timeout outside engine core
pub(crate) fn check_cancel() -> Result<()> {
    CONTROL.with(|c| {
        let mut borrow = c.borrow_mut();
        let Some(ctrl) = borrow.as_mut() else {
            return Ok(());
        };
        if let Some(reason) = ctrl.tripped {
            return Err(Error::QueryCancelled {
                reason: reason.to_owned(),
            });
        }
        if ctrl
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            ctrl.tripped = Some("statement cancelled");
            return Err(Error::QueryCancelled {
                reason: "statement cancelled".to_owned(),
            });
        }
        let tick = ctrl.ticks;
        ctrl.ticks = ctrl.ticks.wrapping_add(1);
        if tick & 0x0f == 0 {
            if let Some(deadline) = ctrl.deadline
                && Instant::now() >= deadline
            {
                ctrl.tripped = Some("statement timeout exceeded");
                return Err(Error::QueryCancelled {
                    reason: "statement timeout exceeded".to_owned(),
                });
            }
            if let Some(ref check_disc) = ctrl.disconnect_check
                && check_disc()
            {
                ctrl.tripped = Some("client disconnected");
                return Err(Error::QueryCancelled {
                    reason: "client disconnected".to_owned(),
                });
            }
        }
        Ok(())
    })
}

/// Immediate unthrottled cancellation/deadline check (called at query start and major stage boundaries).
#[allow(clippy::disallowed_methods)] // cooperative wall-clock statement timeout outside engine core
pub(crate) fn check_cancel_now() -> Result<()> {
    CONTROL.with(|c| {
        let mut borrow = c.borrow_mut();
        let Some(ctrl) = borrow.as_mut() else {
            return Ok(());
        };
        if let Some(reason) = ctrl.tripped {
            return Err(Error::QueryCancelled {
                reason: reason.to_owned(),
            });
        }
        if ctrl
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            ctrl.tripped = Some("statement cancelled");
            return Err(Error::QueryCancelled {
                reason: "statement cancelled".to_owned(),
            });
        }
        if let Some(deadline) = ctrl.deadline
            && Instant::now() >= deadline
        {
            ctrl.tripped = Some("statement timeout exceeded");
            return Err(Error::QueryCancelled {
                reason: "statement timeout exceeded".to_owned(),
            });
        }
        if let Some(ref check_disc) = ctrl.disconnect_check
            && check_disc()
        {
            ctrl.tripped = Some("client disconnected");
            return Err(Error::QueryCancelled {
                reason: "client disconnected".to_owned(),
            });
        }
        Ok(())
    })
}

/// RAII reservation of `bytes` held against a [`QueryMemoryPool`] outside a single
/// [`QueryMemoryPool::run`] scope (for example, a suspended `pgwire` portal retaining a
/// materialized [`crate::ResultSet`]). Released automatically when dropped.
#[derive(Debug)]
pub struct MemoryReservation {
    pool: Arc<QueryMemoryPool>,
    bytes: usize,
}

impl MemoryReservation {
    /// Atomically shrinks this reservation in place to `new_bytes` (no-op if `new_bytes >= self.bytes`).
    /// Never releases and re-acquires, so concurrent queries cannot steal the retained bytes.
    pub fn shrink_to(&mut self, new_bytes: usize) {
        if new_bytes < self.bytes {
            let delta = self.bytes - new_bytes;
            self.pool.used.fetch_sub(delta, Ordering::Relaxed);
            self.bytes = new_bytes;
        }
    }

    /// Resizes this reservation in place: shrinks atomically via `fetch_sub`, or reserves only
    /// the incremental growth `new_bytes - self.bytes` against the shared pool.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` if growing to `new_bytes` would exceed the pool limit (leaving the
    /// existing reservation intact).
    pub fn resize(&mut self, new_bytes: usize) -> Result<()> {
        if new_bytes <= self.bytes {
            self.shrink_to(new_bytes);
            return Ok(());
        }
        let delta = new_bytes - self.bytes;
        let mut cur = self.pool.used.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(delta);
            if next > self.pool.limit {
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.pool.limit,
                });
            }
            match self.pool.used.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.bytes = new_bytes;
                    return Ok(());
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.pool.used.fetch_sub(self.bytes, Ordering::Relaxed);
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

    /// Reserves `bytes` directly against this pool until the returned [`MemoryReservation`] is
    /// dropped.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` if adding `bytes` would exceed [`Self::limit`].
    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Result<MemoryReservation> {
        if bytes == 0 {
            return Ok(MemoryReservation {
                pool: Arc::clone(self),
                bytes: 0,
            });
        }
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(bytes);
            if next > self.limit {
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.limit,
                });
            }
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => {
                    return Ok(MemoryReservation {
                        pool: Arc::clone(self),
                        bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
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
                peak_charged: 0,
                exceeded: None,
            });
        });
        let _release = Release;
        let out = f()?;
        check()?;
        Ok(out)
    }

    /// Runs one query under this pool and atomically transfers `keep_bytes(&out)` from the
    /// query's active meter into a [`MemoryReservation`] before releasing the remaining charges.
    ///
    /// Guarantees zero unmetered gap and zero double-counting when a materialized result (such as
    /// a `pgwire` `ResultSet`) outlives the execution scope during wire emission or portal
    /// suspension.
    ///
    /// # Errors
    ///
    /// `f`'s; `MemoryBudgetExceeded` if the query or retained reservation exceeds [`Self::limit`].
    pub fn run_keeping<T>(
        self: &Arc<Self>,
        f: impl FnOnce() -> Result<T>,
        keep_bytes: impl FnOnce(&T) -> usize,
    ) -> Result<(T, MemoryReservation)> {
        if CURRENT.with(|c| c.borrow().is_some()) {
            let out = f()?;
            let keep = keep_bytes(&out);
            let res = self.reserve(keep)?;
            return Ok((out, res));
        }
        CURRENT.with(|c| {
            *c.borrow_mut() = Some(Meter {
                pool: Arc::clone(self),
                free: FREE_BYTES,
                charged: 0,
                peak_charged: 0,
                exceeded: None,
            });
        });
        let _release = Release;
        let out = f()?;
        check()?;
        let keep = keep_bytes(&out);
        let transferred = CURRENT.with(|c| {
            let mut b = c.borrow_mut();
            let Some(m) = b.as_mut() else {
                return 0;
            };
            let take = keep.min(m.charged);
            m.charged -= take;
            take
        });
        let mut reservation = MemoryReservation {
            pool: Arc::clone(self),
            bytes: transferred,
        };
        if keep > transferred {
            reservation.resize(keep)?;
        }
        Ok((out, reservation))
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
                        m.peak_charged = m.peak_charged.max(m.charged);
                        return;
                    }
                    Err(actual) => cur = actual,
                }
            }
        }
    });
}

/// Refunds `bytes` previously charged by a stage whose intermediate buffers have been dropped.
/// Reduces live pool usage (clamped to the query's currently charged pool bytes) without
/// reducing `peak_charged`, so multi-stage queries with small live working sets do not falsely
/// exhaust the pool.
pub(crate) fn release(bytes: usize) {
    if bytes == 0 {
        return;
    }
    CURRENT.with(|c| {
        if let Some(m) = c.borrow_mut().as_mut() {
            let refund = bytes.min(m.charged);
            if refund > 0 {
                m.charged -= refund;
                m.pool.used.fetch_sub(refund, Ordering::Relaxed);
            }
        }
    });
}

/// RAII memory reservation for an operator's transient working buffer (hash-join build side,
/// sort input, materialized CTE, etc.). Automatically refunds its bytes when dropped.
#[derive(Default)]
pub(crate) struct BudgetGuard {
    reserved: usize,
}

impl BudgetGuard {
    pub(crate) fn new() -> Self {
        Self { reserved: 0 }
    }

    /// Charges `bytes` and checks the pool + cancellation; tracks `bytes` for refund on drop.
    pub(crate) fn reserve(&mut self, bytes: usize) -> Result<()> {
        if bytes > 0 {
            charge(bytes);
            check()?;
            self.reserved = self.reserved.saturating_add(bytes);
        } else {
            check_cancel()?;
        }
        Ok(())
    }

    /// Releases up to `bytes` of this guard's tracked reservation immediately.
    pub(crate) fn release(&mut self, bytes: usize) {
        let dec = bytes.min(self.reserved);
        if dec > 0 {
            release(dec);
            self.reserved -= dec;
        }
    }

    /// Releases all currently reserved bytes immediately.
    pub(crate) fn clear(&mut self) {
        if self.reserved > 0 {
            release(self.reserved);
            self.reserved = 0;
        }
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

/// `MemoryBudgetExceeded` when a charge of the running query took its pool past the limit,
/// or `QueryCancelled` when the statement deadline/cancellation fired.
///
/// # Errors
///
/// As above.
pub(crate) fn check() -> Result<()> {
    check_cancel()?;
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

/// Remaining bytes available to the running metered query (its remaining `free` allowance plus
/// remaining headroom in the shared pool), or `None` when running outside a [`QueryMemoryPool`].
pub(crate) fn remaining_bytes() -> Option<usize> {
    CURRENT.with(|c| {
        c.borrow().as_ref().map(|m| {
            let pool_rem = m
                .pool
                .limit
                .saturating_sub(m.pool.used.load(Ordering::Relaxed));
            m.free.saturating_add(pool_rem)
        })
    })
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

/// Approximate heap + inline bytes of a materialized row (`Vec<Value>` or [`rizzdb_core::Row`]).
pub(crate) fn row_values_bytes(vals: &[rizzdb_core::Value]) -> usize {
    std::mem::size_of::<Vec<rizzdb_core::Value>>()
        .saturating_add(vals.iter().map(value_bytes).sum::<usize>())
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

/// Estimates the heap + inline byte footprint of a materialized [`crate::ResultSet`].
pub fn estimate_result_set_bytes(rs: &crate::ResultSet) -> usize {
    rs.batches()
        .iter()
        .map(|b| columns_bytes(b.columns(), b.len()))
        .sum()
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

    #[test]
    fn run_keeping_transfers_reservation_atomically_without_gap_or_double_count() {
        let pool = QueryMemoryPool::new(1_000);

        // 1. keep <= m.charged: transfers directly from active meter without exceeding limit.
        let (val, res) = pool
            .run_keeping(
                || {
                    charge(FREE_BYTES);
                    charge_checked(800)?;
                    assert_eq!(pool.used(), 800);
                    Ok(42usize)
                },
                |_| 600,
            )
            .expect("transfer within limit must succeed without double counting");
        assert_eq!(val, 42);
        assert_eq!(pool.used(), 600, "excess 200 refunded, 600 kept");
        drop(res);
        assert_eq!(pool.used(), 0, "dropping reservation returns kept bytes");

        // 2. keep > m.charged: keeps transferred bytes and reserves only the delta.
        let (_, res2) = pool
            .run_keeping(
                || {
                    charge(FREE_BYTES);
                    charge_checked(300)?;
                    Ok(())
                },
                |_| 700,
            )
            .expect("delta reservation fits within 1000");
        assert_eq!(pool.used(), 700);
        drop(res2);
        assert_eq!(pool.used(), 0);

        // 3. keep exceeding pool limit fails with MemoryBudgetExceeded and leaks zero bytes.
        let err = pool
            .run_keeping(
                || {
                    charge(FREE_BYTES);
                    charge_checked(400)?;
                    Ok(())
                },
                |_| 1_200,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            Error::MemoryBudgetExceeded {
                used: 1_200,
                budget: 1_000
            }
        ));
        assert_eq!(pool.used(), 0, "failed run_keeping must release all bytes");
    }
}
