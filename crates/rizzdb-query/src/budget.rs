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

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};
use std::rc::Rc;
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

/// The pool of a running query, and what that query charged.
struct Meter {
    pool: Arc<QueryMemoryPool>,
    /// What is left of the query's [`FREE_BYTES`].
    free: usize,
    /// Pool bytes currently held by this query (reduced by [`release`] when stages drop).
    charged: usize,
    /// Peak pool bytes held simultaneously by this query (for `Counter::MemoryBytes`).
    peak_charged: usize,
    exceeded: Option<usize>,
    released: bool,
}

impl Meter {
    fn new(pool: Arc<QueryMemoryPool>) -> Self {
        Self {
            pool,
            free: FREE_BYTES,
            charged: 0,
            peak_charged: 0,
            exceeded: None,
            released: false,
        }
    }

    /// Charges `bytes` (drawing from `self.free` first, then `self.pool.used`) and returns the
    /// exact number of bytes added to `self.charged` / `self.pool.used`.
    fn charge(&mut self, bytes: usize) -> usize {
        if bytes == 0 || self.exceeded.is_some() || self.released {
            return 0;
        }
        // The query's free allowance first: a small query never depends on the pool.
        let from_free = bytes.min(self.free);
        self.free -= from_free;
        let bytes = bytes - from_free;
        if bytes == 0 {
            return 0;
        }
        let mut cur = self.pool.used.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(bytes);
            if next > self.pool.limit {
                self.exceeded = Some(next);
                return 0;
            }
            match self.pool.used.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.charged += bytes;
                    self.peak_charged = self.peak_charged.max(self.charged);
                    return bytes;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Attempts to charge `bytes` atomically without latching `self.exceeded` on failure.
    /// Returns `Some(pool_bytes)` on success, or `None` if headroom is insufficient (leaving
    /// `self.free`, `self.charged`, and `self.exceeded` unchanged).
    fn try_charge(&mut self, bytes: usize) -> Option<usize> {
        if bytes == 0 || self.released {
            return Some(0);
        }
        if self.exceeded.is_some() {
            return None;
        }
        let from_free = bytes.min(self.free);
        let pool_need = bytes - from_free;
        if pool_need == 0 {
            self.free -= from_free;
            return Some(0);
        }
        let mut cur = self.pool.used.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(pool_need);
            if next > self.pool.limit {
                return None;
            }
            match self.pool.used.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.free -= from_free;
                    self.charged += pool_need;
                    self.peak_charged = self.peak_charged.max(self.charged);
                    return Some(pool_need);
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn release(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let refund = bytes.min(self.charged);
        if refund > 0 {
            self.charged -= refund;
            self.pool.used.fetch_sub(refund, Ordering::Relaxed);
        }
    }

    fn check(&self) -> Result<()> {
        if let Some(used) = self.exceeded {
            return Err(Error::MemoryBudgetExceeded {
                used,
                budget: self.pool.limit,
            });
        }
        Ok(())
    }

    fn remaining_bytes(&self) -> usize {
        let pool_rem = self
            .pool
            .limit
            .saturating_sub(self.pool.used.load(Ordering::Relaxed));
        self.free.saturating_add(pool_rem)
    }

    fn finish(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if self.charged > 0 {
            self.pool.used.fetch_sub(self.charged, Ordering::Relaxed);
            self.charged = 0;
        }
        rizzdb_core::profile::count(
            rizzdb_core::profile::Counter::MemoryBytes,
            (self.peak_charged + FREE_BYTES - self.free) as u64,
        );
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Cooperative statement deadline and cancellation state for a running query.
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

impl QueryControl {
    #[allow(clippy::disallowed_methods)] // cooperative wall-clock statement timeout outside engine core
    fn check(&mut self, immediate: bool) -> Result<()> {
        if let Some(reason) = self.tripped {
            return Err(Error::QueryCancelled {
                reason: reason.to_owned(),
            });
        }
        if self
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            self.tripped = Some("statement cancelled");
            return Err(Error::QueryCancelled {
                reason: "statement cancelled".to_owned(),
            });
        }
        let sample = if immediate {
            true
        } else {
            let tick = self.ticks;
            self.ticks = self.ticks.wrapping_add(1);
            tick & 0x0f == 0
        };
        if sample {
            if let Some(deadline) = self.deadline
                && Instant::now() >= deadline
            {
                self.tripped = Some("statement timeout exceeded");
                return Err(Error::QueryCancelled {
                    reason: "statement timeout exceeded".to_owned(),
                });
            }
            if let Some(ref check_disc) = self.disconnect_check
                && check_disc()
            {
                self.tripped = Some("client disconnected");
                return Err(Error::QueryCancelled {
                    reason: "client disconnected".to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// Explicit cooperative cancellation and deadline handle threaded through query operators via
/// [`ExecCtx`]. Cheap to clone (shares control state via `Rc<RefCell<_>>`).
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Option<Rc<RefCell<QueryControl>>>,
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("active", &self.inner.is_some())
            .finish()
    }
}

impl CancelToken {
    /// An inactive token whose checks are no-ops.
    #[inline]
    #[must_use]
    pub const fn none() -> Self {
        Self { inner: None }
    }

    /// Creates a token with an optional wall-clock deadline and/or atomic cancel flag.
    #[must_use]
    pub fn new(deadline: Option<Instant>, cancelled: Option<Arc<AtomicBool>>) -> Self {
        Self::with_disconnect_hook(deadline, cancelled, None)
    }

    /// Creates a token with optional deadline, atomic cancel flag, and disconnect callback.
    #[must_use]
    pub fn with_disconnect_hook(
        deadline: Option<Instant>,
        cancelled: Option<Arc<AtomicBool>>,
        disconnect_check: Option<Box<dyn Fn() -> bool>>,
    ) -> Self {
        if deadline.is_none() && cancelled.is_none() && disconnect_check.is_none() {
            return Self::none();
        }
        Self {
            inner: Some(Rc::new(RefCell::new(QueryControl {
                deadline,
                cancelled,
                disconnect_check,
                tripped: None,
                ticks: 0,
            }))),
        }
    }

    /// Captures the active thread-local cancellation control (if any) in O(1).
    #[inline]
    #[must_use]
    pub fn current() -> Self {
        CONTROL.with(|c| Self {
            inner: c.borrow().clone(),
        })
    }

    /// Whether any cancellation source (deadline, atomic flag, or disconnect hook) is active.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Cooperative cancellation check (throttles wall-clock/socket checks to every 16 calls).
    #[inline]
    pub fn check(&self) -> Result<()> {
        match &self.inner {
            Some(ctrl) => ctrl.borrow_mut().check(false),
            None => Ok(()),
        }
    }

    /// Immediate unthrottled cancellation/deadline check.
    #[inline]
    pub fn check_now(&self) -> Result<()> {
        match &self.inner {
            Some(ctrl) => ctrl.borrow_mut().check(true),
            None => Ok(()),
        }
    }
}

/// Explicit per-query execution context carrying the shared [`QueryMemoryPool`] meter,
/// cooperative [`CancelToken`], and per-query fetched-row counter.
///
/// Operators receive `&ExecCtx` (or hold a cloned handle) instead of querying implicit
/// thread-locals inside hot loops. Crate-boundary compatibility helpers (`QueryMemoryPool::run`,
/// `with_query_control`) populate the boundary slots once, and entry points capture [`ExecCtx::current`]
/// once and thread it explicitly down the execution tree.
#[derive(Clone)]
pub struct ExecCtx {
    meter: Option<Rc<RefCell<Meter>>>,
    cancel_token: CancelToken,
    rows_fetched: Rc<Cell<usize>>,
}

impl Default for ExecCtx {
    fn default() -> Self {
        Self::unbounded()
    }
}

impl std::fmt::Debug for ExecCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecCtx")
            .field("metered", &self.meter.is_some())
            .field("cancel_token", &self.cancel_token)
            .field("rows_fetched", &self.rows_fetched.get())
            .finish()
    }
}

/// RAII guard returned by [`ExecCtx::new`] that refunds all remaining memory-pool charges when
/// dropped (even on panic).
pub struct ExecCtxGuard {
    meter: Option<Rc<RefCell<Meter>>>,
}

impl Drop for ExecCtxGuard {
    fn drop(&mut self) {
        if let Some(m) = self.meter.take() {
            m.borrow_mut().finish();
        }
    }
}

impl ExecCtx {
    /// Creates an unbounded, non-cancellable execution context.
    #[must_use]
    pub fn unbounded() -> Self {
        Self {
            meter: None,
            cancel_token: CancelToken::none(),
            rows_fetched: Rc::new(Cell::new(0)),
        }
    }

    /// Constructs a standalone execution context bound directly to `pool` and `cancel_token`
    /// without touching thread-locals. Drop the returned [`ExecCtxGuard`] when the query finishes
    /// to return its charges to `pool`.
    #[must_use]
    pub fn new(
        pool: Option<Arc<QueryMemoryPool>>,
        cancel_token: CancelToken,
    ) -> (Self, ExecCtxGuard) {
        let meter = pool.map(|p| Rc::new(RefCell::new(Meter::new(p))));
        let guard = ExecCtxGuard {
            meter: meter.clone(),
        };
        let ctx = Self {
            meter,
            cancel_token,
            rows_fetched: Rc::new(Cell::new(0)),
        };
        (ctx, guard)
    }

    /// Captures the active crate-boundary [`QueryMemoryPool`] meter and [`CancelToken`] into an
    /// explicit [`ExecCtx`] handle (O(1), zero allocation beyond the small `rows_fetched` cell).
    #[must_use]
    pub fn current() -> Self {
        let meter = CURRENT.with(|c| c.borrow().clone());
        let cancel_token = CancelToken::current();
        Self {
            meter,
            cancel_token,
            rows_fetched: Rc::new(Cell::new(0)),
        }
    }

    /// Returns the cooperative [`CancelToken`] of this context.
    #[inline]
    #[must_use]
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel_token
    }

    /// Polls cooperative cancellation/deadline (throttled every 16 calls).
    #[inline]
    pub fn check_cancel(&self) -> Result<()> {
        self.cancel_token.check()
    }

    /// Immediate unthrottled cancellation/deadline poll.
    #[inline]
    pub fn check_cancel_now(&self) -> Result<()> {
        self.cancel_token.check_now()
    }

    /// Whether a [`QueryMemoryPool`] meters this execution context.
    #[inline]
    #[must_use]
    pub fn metered(&self) -> bool {
        self.meter.is_some()
    }

    /// Charges `bytes` against this context's pool (no-op when unmetered).
    #[inline]
    pub fn charge(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Some(m) = &self.meter {
            m.borrow_mut().charge(bytes);
        }
    }

    /// Refunds `bytes` previously charged by a transient stage.
    #[inline]
    pub fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Some(m) = &self.meter {
            m.borrow_mut().release(bytes);
        }
    }

    /// Checks cancellation and whether any prior charge exceeded the pool limit.
    #[inline]
    pub fn check(&self) -> Result<()> {
        self.cancel_token.check()?;
        if let Some(m) = &self.meter {
            m.borrow().check()?;
        }
        Ok(())
    }

    /// Charges `bytes` and immediately checks cancellation and pool limits.
    #[inline]
    pub fn charge_checked(&self, bytes: usize) -> Result<()> {
        self.charge(bytes);
        self.check()
    }

    /// Charges a whole scan [`Batch`] kept in memory (no-op when unmetered).
    #[inline]
    pub fn charge_batch(&self, batch: &Batch) {
        if self.metered() {
            self.charge(columns_bytes(&batch.columns, batch.len()) + batch.len() * 8);
        }
    }

    /// Charges an output [`ResultBatch`] kept in memory (no-op when unmetered).
    #[inline]
    pub fn charge_result(&self, batch: &ResultBatch) {
        if self.metered() {
            self.charge(columns_bytes(batch.columns(), batch.len()));
        }
    }

    /// Remaining bytes available to this query (free slack + pool headroom), or `None` if unmetered.
    #[must_use]
    pub fn remaining_bytes(&self) -> Option<usize> {
        self.meter.as_ref().map(|m| m.borrow().remaining_bytes())
    }

    /// Creates a [`BudgetGuard`] bound directly to this context's meter and cancel token.
    #[inline]
    #[must_use]
    pub(crate) fn budget_guard(&self) -> BudgetGuard {
        BudgetGuard {
            meter: self.meter.clone(),
            cancel_token: self.cancel_token.clone(),
            reserved: 0,
            charged: 0,
        }
    }

    /// Records the number of rows fetched by an ordered-index or PK scan in this query.
    #[inline]
    pub(crate) fn set_rows_fetched(&self, n: usize) {
        self.rows_fetched.set(n);
    }

    /// Returns the number of rows fetched by the last scan in this context.
    #[inline]
    #[must_use]
    pub(crate) fn rows_fetched(&self) -> usize {
        self.rows_fetched.get()
    }

    /// Runs `f` with this context's memory meter and cancellation token installed as the active
    /// thread-local query scope (restoring any outer scope on exit, even on panic).
    ///
    /// When `self` already matches the active thread-local scope (e.g., from `ExecCtx::current()`),
    /// this is a pointer-equality fast path with zero allocations. When `self` was created via
    /// standalone [`ExecCtx::new`], this ensures all internal helpers (`SparseGroups`, `Distinct`,
    /// planner checks, and `rizzdb_core::check_query_cancel` storage hooks) honor `self`.
    pub fn enter<T>(&self, f: impl FnOnce() -> T) -> T {
        let prev_meter = CURRENT.with(|c| {
            let mut slot = c.borrow_mut();
            let same = match (&*slot, &self.meter) {
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if same {
                None
            } else {
                Some(std::mem::replace(&mut *slot, self.meter.clone()))
            }
        });
        let prev_ctrl = CONTROL.with(|c| {
            let mut slot = c.borrow_mut();
            let same = match (&*slot, &self.cancel_token.inner) {
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if same {
                None
            } else {
                Some(std::mem::replace(
                    &mut *slot,
                    self.cancel_token.inner.clone(),
                ))
            }
        });
        let prev_core_hook = if prev_ctrl.is_some() {
            let hook = self
                .cancel_token
                .inner
                .as_ref()
                .map(|_| check_cancel as rizzdb_core::QueryCancelHook);
            Some(rizzdb_core::set_query_cancel_hook(hook))
        } else {
            None
        };
        struct EnterGuard {
            prev_meter: Option<Option<Rc<RefCell<Meter>>>>,
            prev_ctrl: Option<Option<Rc<RefCell<QueryControl>>>>,
            prev_core_hook: Option<Option<rizzdb_core::QueryCancelHook>>,
        }
        impl Drop for EnterGuard {
            fn drop(&mut self) {
                if let Some(hook) = self.prev_core_hook.take() {
                    rizzdb_core::set_query_cancel_hook(hook);
                }
                if let Some(ctrl) = self.prev_ctrl.take() {
                    CONTROL.with(|c| *c.borrow_mut() = ctrl);
                }
                if let Some(meter) = self.prev_meter.take() {
                    CURRENT.with(|c| *c.borrow_mut() = meter);
                }
            }
        }
        let _guard = EnterGuard {
            prev_meter,
            prev_ctrl,
            prev_core_hook,
        };
        f()
    }
}

/// The first bytes of every query are not charged to the pool: a point read, a checkout's
/// statements or a page of a listing run even while heavy queries hold the whole pool (the
/// pool bounds the heavy ones; `FREE_BYTES` times the concurrent queries is its slack).
pub(crate) const FREE_BYTES: usize = 256 * 1024;

thread_local! {
    static CURRENT: RefCell<Option<Rc<RefCell<Meter>>>> = const { RefCell::new(None) };
    static CONTROL: RefCell<Option<Rc<RefCell<QueryControl>>>> = const { RefCell::new(None) };
}

/// Ends the metered query: returns its charges to the pool, even on a panic.
struct Release;

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(m) = CURRENT.with(|c| c.borrow_mut().take()) {
            m.borrow_mut().finish();
        }
    }
}

/// Restores any outer [`QueryControl`] when a nested scope exits (even on panic).
struct ControlGuard {
    prev: Option<Rc<RefCell<QueryControl>>>,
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
/// Operators poll `ExecCtx::check_cancel` across scan/join/sort/expression loops and return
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
    let ctrl = Rc::new(RefCell::new(QueryControl {
        deadline,
        cancelled,
        disconnect_check,
        tripped: None,
        ticks: 0,
    }));
    let prev = CONTROL.with(|c| c.borrow_mut().replace(ctrl));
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
pub(crate) fn check_cancel() -> Result<()> {
    CONTROL.with(|c| {
        let borrow = c.borrow();
        let Some(ctrl) = borrow.as_ref() else {
            return Ok(());
        };
        ctrl.borrow_mut().check(false)
    })
}

/// Immediate unthrottled cancellation/deadline check (called at query start and major stage boundaries).
pub(crate) fn check_cancel_now() -> Result<()> {
    CONTROL.with(|c| {
        let borrow = c.borrow();
        let Some(ctrl) = borrow.as_ref() else {
            return Ok(());
        };
        ctrl.borrow_mut().check(true)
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
            *c.borrow_mut() = Some(Rc::new(RefCell::new(Meter::new(Arc::clone(self)))));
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
            *c.borrow_mut() = Some(Rc::new(RefCell::new(Meter::new(Arc::clone(self)))));
        });
        let _release = Release;
        let out = f()?;
        check()?;
        let keep = keep_bytes(&out);
        let transferred = CURRENT.with(|c| {
            let b = c.borrow();
            let Some(m_rc) = b.as_ref() else {
                return 0;
            };
            let mut m = m_rc.borrow_mut();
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
        if let Some(m) = c.borrow().as_ref() {
            m.borrow_mut().charge(bytes);
        }
    });
}

/// RAII memory reservation for an operator's transient working buffer (hash-join build side,
/// sort input, materialized CTE, etc.). Bound directly to an [`ExecCtx`]'s meter so reserve,
/// release, and drop perform zero thread-local lookups.
pub(crate) struct BudgetGuard {
    meter: Option<Rc<RefCell<Meter>>>,
    cancel_token: CancelToken,
    reserved: usize,
    charged: usize,
}

impl Default for BudgetGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl BudgetGuard {
    /// Captures the active thread-local meter and cancel token (prefer [`ExecCtx::budget_guard`]
    /// when an explicit [`ExecCtx`] is in scope).
    pub(crate) fn new() -> Self {
        ExecCtx::current().budget_guard()
    }

    /// Whether this guard is backed by an active [`QueryMemoryPool`].
    #[inline]
    pub(crate) fn metered(&self) -> bool {
        self.meter.is_some()
    }

    /// Total bytes currently held by this guard.
    #[inline]
    pub(crate) fn reserved(&self) -> usize {
        self.reserved
    }

    /// Charges `bytes` and checks the pool + cancellation; tracks `bytes` for refund on drop.
    pub(crate) fn reserve(&mut self, bytes: usize) -> Result<()> {
        self.cancel_token.check()?;
        if bytes > 0 {
            let mut from_pool = 0usize;
            if let Some(m) = &self.meter {
                let mut m = m.borrow_mut();
                from_pool = m.charge(bytes);
                m.check()?;
            }
            self.reserved = self.reserved.saturating_add(bytes);
            self.charged = self.charged.saturating_add(from_pool);
        }
        Ok(())
    }

    /// Attempts to reserve `bytes` atomically without latching `Meter::exceeded` on insufficient
    /// headroom. Returns `Ok(true)` if reserved, `Ok(false)` if insufficient headroom (allowing
    /// clean fallback), or `Err(QueryCancelled)` if cancelled.
    pub(crate) fn try_reserve(&mut self, bytes: usize) -> Result<bool> {
        self.cancel_token.check()?;
        if bytes > 0 {
            let mut from_pool = 0usize;
            if let Some(m) = &self.meter {
                let mut m = m.borrow_mut();
                let Some(pool_bytes) = m.try_charge(bytes) else {
                    return Ok(false);
                };
                from_pool = pool_bytes;
            }
            self.reserved = self.reserved.saturating_add(bytes);
            self.charged = self.charged.saturating_add(from_pool);
        }
        Ok(true)
    }

    /// Releases up to `bytes` of this guard's tracked reservation immediately.
    pub(crate) fn release(&mut self, bytes: usize) {
        let dec = bytes.min(self.reserved);
        if dec > 0 {
            let pool_dec = dec.min(self.charged);
            if pool_dec > 0
                && let Some(m) = &self.meter
            {
                m.borrow_mut().release(pool_dec);
            }
            self.reserved -= dec;
            self.charged -= pool_dec;
        }
    }

    /// Releases all currently reserved bytes immediately.
    pub(crate) fn clear(&mut self) {
        if self.charged > 0
            && let Some(m) = &self.meter
        {
            m.borrow_mut().release(self.charged);
        }
        self.reserved = 0;
        self.charged = 0;
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Checked allocation extension trait for [`Vec`] that reserves growth against a [`BudgetGuard`]
/// **before** allocating or pushing.
pub(crate) trait VecAllocExt<T> {
    /// Inline buffer allocation size (`capacity * size_of::<T>()`).
    fn allocated_size(&self) -> usize;

    /// Reserves capacity for `additional` elements after charging projected capacity growth
    /// against `guard`.
    fn try_reserve_budgeted(&mut self, additional: usize, guard: &mut BudgetGuard) -> Result<()>;

    /// Pushes `value` after charging any projected `Vec` capacity growth plus `extra_bytes`
    /// (heap bytes owned by `value`) against `guard` **before** growing the `Vec`.
    fn try_push_budgeted(
        &mut self,
        value: T,
        extra_bytes: usize,
        guard: &mut BudgetGuard,
    ) -> Result<()>;
}

impl<T> VecAllocExt<T> for Vec<T> {
    #[inline]
    fn allocated_size(&self) -> usize {
        self.capacity().saturating_mul(std::mem::size_of::<T>())
    }

    fn try_reserve_budgeted(&mut self, additional: usize, guard: &mut BudgetGuard) -> Result<()> {
        let need = self.len().saturating_add(additional);
        if need <= self.capacity() {
            return Ok(());
        }
        let elem = std::mem::size_of::<T>();
        if guard.metered() && elem > 0 {
            let projected_cap = self.capacity().saturating_mul(2).max(need);
            let pre_delta = projected_cap
                .saturating_sub(self.capacity())
                .saturating_mul(elem);
            guard.reserve(pre_delta)?;
            let before = self.allocated_size();
            self.reserve(additional);
            let actual = self.allocated_size().saturating_sub(before);
            if actual > pre_delta {
                guard.reserve(actual - pre_delta)?;
            } else if pre_delta > actual {
                guard.release(pre_delta - actual);
            }
        } else {
            guard.cancel_token.check()?;
            self.reserve(additional);
        }
        Ok(())
    }

    #[inline]
    fn try_push_budgeted(
        &mut self,
        value: T,
        extra_bytes: usize,
        guard: &mut BudgetGuard,
    ) -> Result<()> {
        if !guard.metered() {
            guard.cancel_token.check()?;
            self.push(value);
            return Ok(());
        }
        let elem = std::mem::size_of::<T>();
        let mut pre_cap_delta = 0usize;
        if self.len() == self.capacity() && elem > 0 {
            let next_cap = if self.capacity() == 0 {
                4
            } else {
                self.capacity().saturating_mul(2)
            };
            pre_cap_delta = next_cap
                .saturating_sub(self.capacity())
                .saturating_mul(elem);
        }
        guard.reserve(pre_cap_delta.saturating_add(extra_bytes))?;
        let before = self.allocated_size();
        self.push(value);
        let actual_cap = self.allocated_size().saturating_sub(before);
        if actual_cap > pre_cap_delta {
            guard.reserve(actual_cap - pre_cap_delta)?;
        } else if pre_cap_delta > actual_cap {
            guard.release(pre_cap_delta - actual_cap);
        }
        Ok(())
    }
}

/// Checked allocation extension trait for [`HashMap`] that charges bucket growth and owned heap
/// bytes against a [`BudgetGuard`] **before** growing the table.
pub(crate) trait HashMapAllocExt<K, V> {
    /// Inserts `(key, value)` after charging any projected bucket-table growth plus `extra_bytes`
    /// against `guard`.
    fn try_insert_budgeted(
        &mut self,
        key: K,
        value: V,
        extra_bytes: usize,
        guard: &mut BudgetGuard,
    ) -> Result<Option<V>>;
}

impl<K, V, S> HashMapAllocExt<K, V> for HashMap<K, V, S>
where
    K: Eq + Hash,
    S: BuildHasher,
{
    fn try_insert_budgeted(
        &mut self,
        key: K,
        value: V,
        extra_bytes: usize,
        guard: &mut BudgetGuard,
    ) -> Result<Option<V>> {
        if !guard.metered() {
            guard.cancel_token.check()?;
            return Ok(self.insert(key, value));
        }
        // Hashbrown bucket overhead: `(K, V)` + 1 control byte, rounded by load factor (~8/7).
        let entry_size = std::mem::size_of::<(K, V)>().saturating_add(8);
        let mut grow_bytes = 0usize;
        if self.len() >= self.capacity() {
            let bump = self.capacity().max(8);
            grow_bytes = bump.saturating_mul(entry_size);
        }
        guard.reserve(grow_bytes.saturating_add(extra_bytes))?;
        Ok(self.insert(key, value))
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
        Some(m) => m.borrow().check(),
        None => Ok(()),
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
    CURRENT.with(|c| c.borrow().as_ref().map(|m| m.borrow().remaining_bytes()))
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
/// Byte estimate for a fetched columnar [`Batch`] (columns + row-id vector).
pub(crate) fn batch_bytes(batch: &Batch) -> usize {
    columns_bytes(&batch.columns, batch.len()).saturating_add(batch.len().saturating_mul(8))
}

pub(crate) fn charge_batch(batch: &Batch) {
    if metered() {
        charge(batch_bytes(batch));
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

    #[test]
    fn exec_ctx_standalone_meters_and_cancels_without_thread_locals() {
        let pool = QueryMemoryPool::new(1_024);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let (ctx, guard) = ExecCtx::new(
            Some(Arc::clone(&pool)),
            CancelToken::new(None, Some(Arc::clone(&cancel_flag))),
        );
        assert!(ctx.metered());
        assert!(ctx.cancel_token().is_active());
        assert!(
            !metered(),
            "standalone ExecCtx must not touch thread-local CURRENT"
        );

        ctx.charge(FREE_BYTES);
        ctx.charge_checked(512).unwrap();
        assert_eq!(pool.used(), 512);

        // BudgetGuard bound to ExecCtx charges and refunds directly without thread-locals.
        {
            let mut bg = ctx.budget_guard();
            bg.reserve(256).unwrap();
            assert_eq!(pool.used(), 768);
            assert!(matches!(
                bg.reserve(512),
                Err(Error::MemoryBudgetExceeded { budget: 1_024, .. })
            ));
        }
        assert_eq!(pool.used(), 512, "BudgetGuard drop must refund its bytes");

        // Cancellation latches immediately.
        cancel_flag.store(true, Ordering::Relaxed);
        assert!(matches!(
            ctx.check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
        cancel_flag.store(false, Ordering::Relaxed);
        assert!(
            matches!(ctx.check_cancel(), Err(Error::QueryCancelled { .. })),
            "cancellation reason must stay latched"
        );

        drop(guard);
        assert_eq!(
            pool.used(),
            0,
            "ExecCtxGuard drop must refund all pool bytes"
        );
    }

    #[test]
    fn vec_and_hashmap_alloc_ext_reject_before_exceeding_budget() {
        let pool = QueryMemoryPool::new(256);
        let (ctx, _ctx_guard) = ExecCtx::new(Some(Arc::clone(&pool)), CancelToken::none());
        ctx.charge(FREE_BYTES);

        let mut bg = ctx.budget_guard();
        let mut v: Vec<u64> = Vec::new();
        for i in 0..8u64 {
            v.try_push_budgeted(i, 0, &mut bg).unwrap();
        }
        assert!(bg.reserved() >= v.allocated_size());
        // Attempting to reserve 1024 * 8 = 8192 bytes must fail BEFORE growing the Vec.
        let cap_before = v.capacity();
        let err = v.try_reserve_budgeted(1_024, &mut bg).unwrap_err();
        assert!(matches!(
            err,
            Error::MemoryBudgetExceeded { budget: 256, .. }
        ));
        assert_eq!(
            v.capacity(),
            cap_before,
            "rejected try_reserve_budgeted must not grow Vec"
        );
        drop(bg);
        drop(_ctx_guard);
        assert_eq!(pool.used(), 0);

        // HashMapAllocExt: fresh context rejects oversized extra_bytes before inserting.
        let (ctx2, _ctx_guard2) = ExecCtx::new(Some(Arc::clone(&pool)), CancelToken::none());
        ctx2.charge(FREE_BYTES);
        let mut bg2 = ctx2.budget_guard();
        let mut map: HashMap<u64, u64> = HashMap::new();
        map.try_insert_budgeted(1, 10, 0, &mut bg2).unwrap();
        let err = map.try_insert_budgeted(2, 20, 1_024, &mut bg2).unwrap_err();
        assert!(matches!(
            err,
            Error::MemoryBudgetExceeded { budget: 256, .. }
        ));
        assert!(!map.contains_key(&2), "rejected insert must not mutate map");
        drop(bg2);
        drop(_ctx_guard2);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn budget_guard_from_free_allowance_never_refunds_pool_used() {
        let pool = QueryMemoryPool::new(1_000);
        let (ctx, ctx_guard) = ExecCtx::new(Some(Arc::clone(&pool)), CancelToken::none());

        // g1's 1,000-byte reservation comes entirely out of `FREE_BYTES` (`pool.used() == 0`).
        let mut g1 = ctx.budget_guard();
        g1.reserve(1_000).unwrap();
        assert_eq!(pool.used(), 0);

        // Drain the rest of `FREE_BYTES`, then reserve 1,000 bytes from `pool.used`.
        ctx.charge(FREE_BYTES - 1_000);
        let mut g2 = ctx.budget_guard();
        g2.reserve(1_000).unwrap();
        assert_eq!(pool.used(), 1_000);

        // Dropping g1 must NOT refund g2's live pool bytes!
        drop(g1);
        assert_eq!(
            pool.used(),
            1_000,
            "dropping a FREE_BYTES-backed BudgetGuard must never refund pool.used"
        );
        let mut g3 = ctx.budget_guard();
        assert!(matches!(
            g3.reserve(1),
            Err(Error::MemoryBudgetExceeded { budget: 1_000, .. })
        ));

        drop(g3);
        drop(g2);
        assert_eq!(pool.used(), 0);
        drop(ctx_guard);
    }

    #[test]
    fn exec_ctx_enter_binds_thread_locals_and_guard_drop_prevents_pool_leak() {
        let pool = QueryMemoryPool::new(2_048);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let token = CancelToken::new(None, Some(Arc::clone(&cancel_flag)));
        let (ctx, ctx_guard) = ExecCtx::new(Some(Arc::clone(&pool)), token);

        ctx.enter(|| {
            // Internal thread-local helpers (`charge`, `check_cancel`, and `rizzdb_core` hook)
            // must observe the standalone `ExecCtx` inside `enter`.
            charge(FREE_BYTES + 512);
            assert_eq!(pool.used(), 512);
            assert!(rizzdb_core::check_query_cancel().is_ok());
            cancel_flag.store(true, Ordering::Relaxed);
            assert!(matches!(
                rizzdb_core::check_query_cancel(),
                Err(Error::QueryCancelled { .. })
            ));
        });

        // Exiting `enter` must restore the outer (empty) thread-local scope.
        assert!(rizzdb_core::check_query_cancel().is_ok());

        // Dropping `ctx_guard` while `ctx` is still alive must release all pool bytes and prevent
        // subsequent charges on the stale `ctx` from leaking into `pool.used()`.
        drop(ctx_guard);
        assert_eq!(pool.used(), 0);
        ctx.charge(4_096);
        assert_eq!(
            pool.used(),
            0,
            "charging a finished ExecCtx must not re-add bytes to pool.used()"
        );
        drop(ctx);
        assert_eq!(pool.used(), 0);
    }
}
