//! The statement context (ADR-0080): one [`Statement`] per SQL statement, entered on the
//! transaction it runs in ([`rizzdb_txn::Txn::enter_statement`]), so every layer below reads it
//! from the handle it already holds instead of from a thread-local.
//!
//! A statement under a [`QueryMemoryPool`] charges the bytes it keeps while it runs: a scan batch
//! held whole, a sort's input, the output batches it collects, its aggregate groups, a join's
//! materialized result. Its charges return to the pool when the statement ends, however it ends.
//! A charge that would take the pool past its limit is refused and latched: the statement fails
//! with `MemoryBudgetExceeded` at its next check instead of growing the process. Concurrent
//! statements share the limit, so a cheap statement is never queued behind a heavy one, and the
//! heavy ones together stay under it. The first [`FREE_BYTES`] of every statement are free.
//!
//! The statement also carries its cancellation (a flag another thread sets, a deadline, a
//! disconnect check) and its time (`CURRENT_TIMESTAMP` is the same in every row).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rizzdb_core::ctx::{Resources, SharedResources};
use rizzdb_core::{Batch, Column, Error, Result};

/// The memory a database's statements may hold at once (module docs).
#[derive(Debug)]
pub struct QueryMemoryPool {
    limit: usize,
    used: AtomicUsize,
    manager: Arc<rizzdb_core::MemoryManager>,
    weak: std::sync::Weak<Self>,
}

/// The first bytes of every statement are not charged to the pool: a point read, a checkout's
/// statements or a page of a listing run even while heavy statements hold the whole pool (the
/// pool bounds the heavy ones; `FREE_BYTES` times the concurrent statements is its slack).
pub(crate) const FREE_BYTES: usize = 256 * 1024;

/// What a metered statement charged to its pool (lock-free atomics; `ADR-0113`).
#[derive(Debug)]
struct Account {
    pool: Arc<QueryMemoryPool>,
    /// Initial free allowance (reset value for `fresh_for_retry`; `FREE_BYTES` unless disabled).
    initial_free: usize,
    /// Optional per-statement cap on charged pool bytes (`usize::MAX` means unbounded beyond pool).
    max_charged: usize,
    /// What is left of the statement's [`FREE_BYTES`].
    free: AtomicUsize,
    /// Pool bytes the statement holds.
    charged: AtomicUsize,
    /// The most pool bytes it held at once.
    peak_charged: AtomicUsize,
    /// The `(used, budget)` pair of the first refused charge.
    exceeded: OnceLock<(usize, usize)>,
}

impl Account {
    fn new(pool: Arc<QueryMemoryPool>) -> Self {
        Self::with_free_and_cap(pool, FREE_BYTES, usize::MAX)
    }

    fn with_free_and_cap(
        pool: Arc<QueryMemoryPool>,
        initial_free: usize,
        max_charged: usize,
    ) -> Self {
        Self {
            pool,
            initial_free,
            max_charged,
            free: AtomicUsize::new(initial_free),
            charged: AtomicUsize::new(0),
            peak_charged: AtomicUsize::new(0),
            exceeded: OnceLock::new(),
        }
    }

    /// Charges `bytes` (from the free allowance first); `latch` records a refusal so every
    /// later check fails. When `allow_reclaim` is false, executes lock-free with no cache
    /// reclamation so it is safe inside `std::alloc::Allocator` (`ADR-0113`).
    fn charge(&self, bytes: usize, latch: bool, allow_reclaim: bool) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        if let Some(&(used, budget)) = self.exceeded.get() {
            return Err(Error::MemoryBudgetExceeded { used, budget });
        }
        let from_free = {
            let mut cur = self.free.load(Ordering::Relaxed);
            loop {
                let take = cur.min(bytes);
                if take == 0 {
                    break 0;
                }
                match self.free.compare_exchange_weak(
                    cur,
                    cur - take,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break take,
                    Err(actual) => cur = actual,
                }
            }
        };
        let need = bytes - from_free;
        if need > 0 {
            // Reserve per-statement cap before hitting the shared pool so concurrent allocations
            // on the same statement cannot breach `max_charged`.
            let after = if self.max_charged < usize::MAX {
                let mut cur = self.charged.load(Ordering::Relaxed);
                loop {
                    let Some(next) = cur.checked_add(need) else {
                        if from_free > 0 {
                            self.free.fetch_add(from_free, Ordering::Relaxed);
                        }
                        let err = Error::MemoryBudgetExceeded {
                            used: usize::MAX,
                            budget: self.max_charged,
                        };
                        if latch {
                            let _ = self.exceeded.set((usize::MAX, self.max_charged));
                        }
                        return Err(err);
                    };
                    if next > self.max_charged {
                        if from_free > 0 {
                            self.free.fetch_add(from_free, Ordering::Relaxed);
                        }
                        let err = Error::MemoryBudgetExceeded {
                            used: next,
                            budget: self.max_charged,
                        };
                        if latch {
                            let _ = self.exceeded.set((next, self.max_charged));
                        }
                        return Err(err);
                    }
                    match self.charged.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break next,
                        Err(actual) => cur = actual,
                    }
                }
            } else {
                self.charged
                    .fetch_add(need, Ordering::Relaxed)
                    .saturating_add(need)
            };

            let res = if allow_reclaim {
                self.pool.try_add_used(need)
            } else {
                self.pool.try_add_used_no_reclaim(need)
            };
            if let Err(err) = res {
                self.charged.fetch_sub(need, Ordering::Relaxed);
                if from_free > 0 {
                    self.free.fetch_add(from_free, Ordering::Relaxed);
                }
                if latch && let Error::MemoryBudgetExceeded { used, budget } = err {
                    let _ = self.exceeded.set((used, budget));
                }
                return Err(err);
            }
            self.peak_charged.fetch_max(after, Ordering::Relaxed);
        }
        Ok(())
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut cur = self.charged.load(Ordering::Relaxed);
        let refund = loop {
            let take = cur.min(bytes);
            if take == 0 {
                return;
            }
            match self.charged.compare_exchange_weak(
                cur,
                cur - take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break take,
                Err(actual) => cur = actual,
            }
        };
        self.pool.sub_used(refund);
    }

    fn remaining_bytes(&self) -> usize {
        let pool_rem = self.pool.remaining_bytes();
        let cap_rem = if self.max_charged < usize::MAX {
            self.max_charged
                .saturating_sub(self.charged.load(Ordering::Relaxed))
                .min(pool_rem)
        } else {
            pool_rem
        };
        self.free.load(Ordering::Relaxed).saturating_add(cap_rem)
    }
}

/// A check whether the client of the statement went away.
pub type DisconnectCheck = Box<dyn Fn() -> bool + Send + Sync>;

/// Per-session sequence state for PostgreSQL `currval(seq)` and `lastval()`.
#[derive(Clone, Debug, Default)]
pub struct SessionSeqState {
    /// Last value returned by `nextval` or set by `setval` for each structured sequence name.
    pub by_seq: std::collections::BTreeMap<rizzdb_core::ObjectName, i64>,
    /// Last value returned by `nextval` or set by `setval` for any sequence in this session.
    pub last: Option<i64>,
}

impl SessionSeqState {
    /// Records a value produced by `nextval` or `setval` for `seq_key`.
    pub fn record(&mut self, seq_key: &rizzdb_core::ObjectName, value: i64) {
        self.by_seq.insert(seq_key.clone(), value);
        self.last = Some(value);
    }

    /// Returns the last session value for `seq_key`, if `nextval`/`setval` was called on it.
    #[must_use]
    pub fn currval(&self, seq_key: &rizzdb_core::ObjectName) -> Option<i64> {
        self.by_seq.get(seq_key).copied()
    }

    /// Returns the last session sequence value across all sequences, if any.
    #[must_use]
    pub fn lastval(&self) -> Option<i64> {
        self.last
    }
}

/// Parses a PostgreSQL `search_path` GUC string (e.g. `"\"$user\", public"` or `"app, public"`)
/// into ordered schema names (lowercased for unquoted identifiers).
#[must_use]
pub fn parse_search_path(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut was_quoted = false;
    let mut chars = raw.chars().peekable();
    let flush = |out: &mut Vec<String>, cur: &mut String, quoted: &mut bool| {
        let trimmed = if *quoted {
            cur.clone()
        } else {
            cur.trim().to_ascii_lowercase()
        };
        cur.clear();
        *quoted = false;
        if !trimmed.is_empty() {
            out.push(trimmed);
        }
    };
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
            was_quoted = true;
        } else if ch == ',' {
            flush(&mut out, &mut cur, &mut was_quoted);
        } else {
            cur.push(ch);
        }
    }
    flush(&mut out, &mut cur, &mut was_quoted);
    out
}

/// One SQL statement's memory account, cancellation and time (module docs).
pub struct Statement {
    account: Option<Account>,
    deadline: Option<Instant>,
    cancelled: Option<Arc<AtomicBool>>,
    disconnected: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Why the statement was cancelled, once it was: every later check fails at once.
    tripped: OnceLock<(rizzdb_core::CancelKind, Option<&'static str>)>,
    /// Checks so far: the clock and the disconnect check are read every 16th.
    ticks: AtomicU32,
    micros: OnceLock<i64>,
    /// The plans the statement reports, while a caller collects them.
    capture: Mutex<Option<PlanCapture>>,
    /// Session `search_path` schema resolution order (default: `["public"]`).
    search_path: Vec<String>,
    /// Session PostgreSQL `TimeZone` (`docs/internals/sql-and-types.md`, default: `UTC`).
    time_zone: rizzdb_core::TimeZone,
    /// Effective read-only transaction mode (`transaction_read_only` / `default_transaction_read_only`).
    read_only: bool,
    /// Per-session `currval`/`lastval` state shared across statements in one session.
    seq_state: Arc<Mutex<SessionSeqState>>,
    /// Nesting depth of active [`rizzdb_core::ctx::SpeculativeGuard`]s. While `> 0`,
    /// [`Resources::reserve`] enforces the exact pool limit without latching `Account::exceeded`
    /// so speculative pre-emit plans can fall back to spilling operators on the same statement.
    speculative_depth: AtomicUsize,
    /// Weak self-reference eagerly initialized in [`Self::into_arc`] / [`Self::shared`] so
    /// [`Resources::statement`] and [`Resources::tracked_resources`] route cancellations and
    /// [`rizzdb_core::TrackedVec`] allocations back through this statement's account.
    self_weak: OnceLock<std::sync::Weak<Self>>,
    /// Random `u64` source bound to the engine's `Vfs::random_u64` on [`Self::enter`] (`ADR-0011`).
    rng: OnceLock<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Per-statement 128-bit hash seed derived from `(engine_hash_seed, stmt_nonce)` (`ADR-0011`,
    /// `ADR-0105`).
    hash_seed: OnceLock<(u64, u64)>,
    /// Deterministic `OnIndex(k)` cancel countdown failpoint for fault-injection sweeps.
    #[cfg(feature = "testing")]
    cancel_failpoint: Arc<rizzdb_core::ctx::OnIndexFailpoint>,
}

/// The plans a statement ran, collected for its query stats or its `EXPLAIN ANALYZE`.
#[derive(Debug, Default)]
pub(crate) struct PlanCapture {
    /// The read line of the last plan run (query stats).
    pub(crate) line: String,
    /// The rows the last plan read from table storage (query stats).
    pub(crate) rows_fetched: u64,
    /// The whole text of every plan run, in execution order (`EXPLAIN ANALYZE`).
    pub(crate) plans: Vec<String>,
}

impl std::fmt::Debug for Statement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Statement")
            .field("metered", &self.account.is_some())
            .field("deadline", &self.deadline)
            .field("tripped", &self.tripped.get())
            .finish_non_exhaustive()
    }
}

impl Default for Statement {
    fn default() -> Self {
        Self::new()
    }
}

impl Statement {
    /// An unmetered statement that is never cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            account: None,
            deadline: None,
            cancelled: None,
            disconnected: None,
            tripped: OnceLock::new(),
            ticks: AtomicU32::new(0),
            micros: OnceLock::new(),
            // lock: leaf (held only to swap or append a captured plan)
            capture: Mutex::new(None),
            search_path: vec!["public".to_owned()],
            time_zone: rizzdb_core::TimeZone::Utc,
            read_only: false,
            // lock: leaf (held only to read/update per-session currval/lastval map)
            seq_state: Arc::new(Mutex::new(SessionSeqState::default())),
            speculative_depth: AtomicUsize::new(0),
            self_weak: OnceLock::new(),
            rng: OnceLock::new(),
            hash_seed: OnceLock::new(),
            #[cfg(feature = "testing")]
            cancel_failpoint: Arc::new(rizzdb_core::ctx::OnIndexFailpoint::new()),
        }
    }

    /// Wraps this statement in an [`Arc`] and eagerly initializes `self_weak` so
    /// [`Resources::statement`] and [`Resources::tracked_resources`] work immediately even before
    /// [`Self::shared`] is called.
    #[must_use]
    pub fn into_arc(self) -> Arc<Self> {
        let st = Arc::new(self);
        let _ = st.self_weak.set(Arc::downgrade(&st));
        st
    }

    /// Arms a deterministic 1-indexed `OnIndex(k)` cancellation countdown failpoint on this
    /// statement (`k = u64::MAX` counts `check_cancel()` calls without tripping).
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn with_cancel_on_index(self, k: u64) -> Self {
        self.cancel_failpoint.arm(k, true);
        self
    }

    /// Number of `check()` / `check_cancel()` probes observed by the `OnIndex(k)` failpoint.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn cancel_failpoint_seen(&self) -> u64 {
        self.cancel_failpoint.seen()
    }

    /// Number of times the `OnIndex(k)` cancel failpoint fired.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn cancel_failpoint_trips(&self) -> u64 {
        self.cancel_failpoint.trips()
    }

    /// Disables the per-statement `FREE_BYTES` allowance so every reservation hits the backing
    /// [`QueryMemoryPool`] and [`rizzdb_core::MemoryManager`] immediately (for `OnIndex(k)` OOM
    /// fault-injection sweeps).
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn without_free_allowance(mut self) -> Self {
        if let Some(account) = &mut self.account {
            account.initial_free = 0;
            *account.free.get_mut() = 0;
        }
        self
    }

    /// Sets the session `search_path` for unqualified object lookup and DDL creation.
    #[must_use]
    pub fn with_search_path(mut self, search_path: Vec<String>) -> Self {
        self.search_path = search_path;
        self
    }

    /// Sets the session PostgreSQL `TimeZone` for this statement (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn with_time_zone(mut self, time_zone: rizzdb_core::TimeZone) -> Self {
        self.time_zone = time_zone;
        self
    }

    /// Sets the effective read-only transaction flag for this statement.
    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Attaches shared per-session sequence state (`currval`/`lastval`).
    #[must_use]
    pub fn with_seq_state(mut self, seq_state: Arc<Mutex<SessionSeqState>>) -> Self {
        self.seq_state = seq_state;
        self
    }

    /// The statement's active `search_path` schema list.
    #[must_use]
    pub fn search_path(&self) -> &[String] {
        &self.search_path
    }

    /// The statement's active PostgreSQL [`rizzdb_core::TimeZone`] (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &self.time_zone
    }

    /// Whether this statement executes under a read-only transaction / session setting.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Shared per-session `currval`/`lastval` sequence state.
    #[must_use]
    pub fn seq_state(&self) -> &Arc<Mutex<SessionSeqState>> {
        &self.seq_state
    }

    /// This statement, charging `pool` (none: unmetered).
    #[must_use]
    pub fn metered(mut self, pool: Option<&Arc<QueryMemoryPool>>) -> Self {
        self.account = pool.map(|pool| Account::new(Arc::clone(pool)));
        self
    }

    /// Caps the bytes this statement may charge from its backing [`QueryMemoryPool`].
    #[must_use]
    pub fn with_memory_cap(mut self, max_charged: usize) -> Self {
        if let Some(account) = &mut self.account {
            account.max_charged = max_charged;
        }
        self
    }

    /// This statement, cancelled once `deadline` passes.
    #[must_use]
    pub fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    /// This statement, cancelled once `flag` is set.
    #[must_use]
    pub fn with_cancel_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancelled = Some(flag);
        self
    }

    /// Returns the cooperative cancellation flag attached to this statement, if any.
    #[must_use]
    pub fn cancel_flag(&self) -> Option<&Arc<AtomicBool>> {
        self.cancelled.as_ref()
    }

    /// This statement, cancelled once `check` says the client went away.
    #[must_use]
    pub fn with_disconnect_check(mut self, check: Option<DisconnectCheck>) -> Self {
        self.disconnected = check.map(Arc::from);
        self
    }

    /// Allocates a fresh statement attempt inheriting this statement's pool, deadline, cancel flag,
    /// disconnect check, `search_path`, and session sequence state, with clean per-attempt memory
    /// accounting and timestamp (ADR-0082 lock-wait retries).
    #[must_use]
    pub fn fresh_for_retry(&self) -> Arc<Self> {
        let account = self.account.as_ref().map(|a| {
            Account::with_free_and_cap(Arc::clone(&a.pool), a.initial_free, a.max_charged)
        });
        Self {
            account,
            deadline: self.deadline,
            cancelled: self.cancelled.clone(),
            disconnected: self.disconnected.clone(),
            tripped: OnceLock::new(),
            ticks: AtomicU32::new(0),
            micros: OnceLock::new(),
            // lock: leaf (held only to swap or append a captured plan)
            capture: Mutex::new(None),
            search_path: self.search_path.clone(),
            time_zone: self.time_zone.clone(),
            read_only: self.read_only,
            seq_state: Arc::clone(&self.seq_state),
            speculative_depth: AtomicUsize::new(0),
            self_weak: OnceLock::new(),
            rng: self
                .rng
                .get()
                .map(|r| OnceLock::from(Arc::clone(r)))
                .unwrap_or_default(),
            hash_seed: self
                .hash_seed
                .get()
                .copied()
                .map(OnceLock::from)
                .unwrap_or_default(),
            #[cfg(feature = "testing")]
            cancel_failpoint: Arc::clone(&self.cancel_failpoint),
        }
        .into_arc()
    }

    /// This statement as the transaction layer holds it.
    #[must_use]
    pub fn shared(self: &Arc<Self>) -> SharedResources {
        let _ = self.self_weak.set(Arc::downgrade(self));
        SharedResources::new(Arc::clone(self) as Arc<dyn Resources + Send + Sync>)
    }

    /// Runs `f` as this statement on `txn`, then fails if a charge was refused.
    ///
    /// # Errors
    ///
    /// `f`'s; `QueryCancelled` or `MemoryBudgetExceeded` as the statement's checks report.
    pub fn run<T>(
        self: &Arc<Self>,
        txn: &rizzdb_txn::Txn<'_>,
        f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let _entered = self.enter(txn)?;
        let out = f()?;
        self.finish()?;
        Ok(out)
    }

    /// Binds this statement's RNG source and per-statement hash seed to `engine` when no
    /// transaction is currently entered (for example autocommit or bulk-load `COPY FROM STDIN`).
    pub fn attach_engine(&self, engine: &rizzdb_txn::Engine) {
        let _ = self.rng.get_or_init(|| engine.random_u64_source());
        let _ = self.hash_seed.get_or_init(|| engine.next_stmt_hash_seed());
    }

    /// Enters this statement on `txn` without repeating [`Self::check_now`], binding its RNG
    /// source and per-statement hash seed to `txn`'s engine.
    pub fn enter_in_txn(self: &Arc<Self>, txn: &rizzdb_txn::Txn<'_>) -> rizzdb_txn::StatementGuard {
        let _ = self.rng.get_or_init(|| txn.random_u64_source());
        let _ = self.hash_seed.get_or_init(|| txn.next_stmt_hash_seed());
        txn.enter_statement(self.shared())
    }

    /// Enters this statement on `txn` until the guard drops (ADR-0080), failing first if it
    /// was already cancelled. Call [`Statement::finish`] when the statement ends.
    ///
    /// # Errors
    ///
    /// `QueryCancelled`.
    pub fn enter(
        self: &Arc<Self>,
        txn: &rizzdb_txn::Txn<'_>,
    ) -> Result<rizzdb_txn::StatementGuard> {
        self.check_now()?;
        Ok(self.enter_in_txn(txn))
    }

    /// Fails at once if the statement was cancelled (the clock and the client are read now).
    ///
    /// # Errors
    ///
    /// `QueryCancelled`.
    pub fn check_now(&self) -> Result<()> {
        self.check(true)
    }

    /// Fails if the statement was cancelled or a charge of it refused: call when it ends, so a
    /// cancellation a step swallowed (a `LIKE` match that stopped early) is still reported.
    ///
    /// # Errors
    ///
    /// `QueryCancelled` or `MemoryBudgetExceeded`.
    pub fn finish(&self) -> Result<()> {
        if let Some(&(kind, detail)) = self.tripped.get() {
            return Err(Self::cancel_error(kind, detail));
        }
        self.check_memory()
    }

    fn check_memory(&self) -> Result<()> {
        if let Some(account) = &self.account
            && let Some(&(used, budget)) = account.exceeded.get()
        {
            return Err(Error::MemoryBudgetExceeded { used, budget });
        }
        Ok(())
    }

    /// Charges `bytes` that outlive the statement, such as a result held for the client, to a
    /// reservation of their own: the bytes the statement already charged move to it, so they
    /// are never counted twice nor uncounted in between. `None` when unmetered.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` when the pool cannot hold them.
    pub fn keep(&self, bytes: usize) -> Result<Option<MemoryReservation>> {
        let Some(account) = &self.account else {
            return Ok(None);
        };
        let mut cur = account.charged.load(Ordering::Relaxed);
        let moved = loop {
            let take = cur.min(bytes);
            if take == 0 {
                break 0;
            }
            match account.charged.compare_exchange_weak(
                cur,
                cur - take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break take,
                Err(actual) => cur = actual,
            }
        };
        let mut reservation = MemoryReservation {
            pool: Arc::clone(&account.pool),
            bytes: moved,
        };
        reservation.resize(bytes)?;
        Ok(Some(reservation))
    }

    /// The bytes charged so far beyond the free allowance.
    #[must_use]
    pub fn charged(&self) -> usize {
        self.account
            .as_ref()
            .map_or(0, |a| a.charged.load(Ordering::Relaxed))
    }

    /// Peak bytes charged by this statement against its [`QueryMemoryPool`].
    #[must_use]
    pub fn peak_charged(&self) -> usize {
        self.account
            .as_ref()
            .map_or(0, |a| a.peak_charged.load(Ordering::Relaxed))
    }

    fn cancel_error(kind: rizzdb_core::CancelKind, detail: Option<&'static str>) -> Error {
        match detail {
            Some(msg) => Error::query_cancelled(kind, msg),
            None => Error::cancelled(kind),
        }
    }

    fn trip(&self, kind: rizzdb_core::CancelKind, detail: Option<&'static str>) -> Error {
        let (kind, detail) = *self.tripped.get_or_init(|| (kind, detail));
        Self::cancel_error(kind, detail)
    }

    #[allow(clippy::disallowed_methods)] // cooperative wall-clock statement timeout outside engine core
    fn check(&self, immediate: bool) -> Result<()> {
        if let Some(&(kind, detail)) = self.tripped.get() {
            return Err(Self::cancel_error(kind, detail));
        }
        if self
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return Err(self.trip(rizzdb_core::CancelKind::UserRequest, None));
        }
        #[cfg(feature = "testing")]
        if self.cancel_failpoint.step() {
            return Err(self.trip(rizzdb_core::CancelKind::UserRequest, None));
        }
        if self.deadline.is_none() && self.disconnected.is_none() {
            return Ok(());
        }
        if !immediate && self.ticks.fetch_add(1, Ordering::Relaxed) & 0x0f != 0 {
            return Ok(());
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(self.trip(rizzdb_core::CancelKind::StatementTimeout, None));
        }
        if self.disconnected.as_ref().is_some_and(|check| check()) {
            return Err(self.trip(
                rizzdb_core::CancelKind::Shutdown,
                Some("client disconnected"),
            ));
        }
        Ok(())
    }
}

impl Drop for Statement {
    fn drop(&mut self) {
        if let Some(account) = &mut self.account {
            let held = *account.charged.get_mut();
            if held > 0 {
                *account.charged.get_mut() = 0;
                account.pool.sub_used(held);
            }
            let peak = *account.peak_charged.get_mut();
            let free_left = *account.free.get_mut();
            rizzdb_core::profile::count(
                rizzdb_core::profile::Counter::MemoryBytes,
                (peak + FREE_BYTES.saturating_sub(free_left)) as u64,
            );
        }
    }
}

impl Statement {
    /// The statement `res` belongs to, when this crate made it.
    pub(crate) fn of(res: &SharedResources) -> Option<&Self> {
        res.get().as_any()?.downcast_ref()
    }

    /// Starts collecting the plans the statement runs, dropping any collected so far.
    pub(crate) fn start_capture(&self) {
        *lock(&self.capture) = Some(PlanCapture::default());
    }

    /// Whether a caller collects the statement's plans.
    pub(crate) fn capturing(&self) -> bool {
        lock(&self.capture).is_some()
    }

    /// Records a plan the statement ran: its read `line` and its whole `text`.
    pub(crate) fn record_plan(&self, line: String, text: String, rows_fetched: u64) {
        if let Some(c) = lock(&self.capture).as_mut() {
            c.line = line;
            c.rows_fetched = rows_fetched;
            c.plans.push(text);
        }
    }

    /// Stops collecting and returns what was collected.
    pub(crate) fn take_capture(&self) -> PlanCapture {
        lock(&self.capture).take().unwrap_or_default()
    }
}

impl Resources for Statement {
    fn check_cancel(&self) -> Result<()> {
        self.check(false)?;
        self.check_memory()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.check(false)?;
        let latch = self.speculative_depth.load(Ordering::Acquire) == 0;
        match &self.account {
            Some(account) => account.charge(bytes, latch, true),
            None => Ok(()),
        }
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.check(false)?;
        match &self.account {
            Some(account) => match account.charge(bytes, false, true) {
                Ok(()) => Ok(true),
                Err(Error::MemoryBudgetExceeded { .. }) => Ok(false),
                Err(e) => Err(e),
            },
            None => Ok(true),
        }
    }

    fn release(&self, bytes: usize) {
        if let Some(account) = &self.account {
            account.release(bytes);
        }
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        if self.tripped.get().is_some()
            || self
                .cancelled
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return false;
        }
        match &self.account {
            Some(account) => account.charge(bytes, false, false).is_ok(),
            None => true,
        }
    }

    fn release_lock_free(&self, bytes: usize) {
        if let Some(account) = &self.account {
            account.release(bytes);
        }
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.account
            .as_ref()
            .is_some_and(|account| account.pool.try_reclaim_for(bytes))
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.account
            .as_ref()
            .is_some_and(|account| account.pool.try_reclaim_and_retry(bytes, retry))
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.account
            .as_ref()
            .map_or(0, |account| account.pool.oom_failpoint_trips())
    }

    fn metered(&self) -> bool {
        self.account.is_some()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        self.account.as_ref().map(Account::remaining_bytes)
    }

    fn statement(&self) -> SharedResources {
        self.tracked_resources()
    }

    fn tracked_resources(&self) -> SharedResources {
        if let Some(this) = self.self_weak.get().and_then(std::sync::Weak::upgrade) {
            return SharedResources::new(this as Arc<dyn Resources + Send + Sync>);
        }
        self.account
            .as_ref()
            .map(|a| a.pool.tracked_resources())
            .unwrap_or_default()
    }

    fn enter_speculative_raw(&self) {
        self.speculative_depth.fetch_add(1, Ordering::AcqRel);
    }

    fn exit_speculative_raw(&self) {
        let prev = self.speculative_depth.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "speculative_depth underflow");
    }

    fn statement_micros(&self) -> i64 {
        *self.micros.get_or_init(system_utc_micros)
    }

    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &self.time_zone
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn enum_def(&self, _id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        None
    }

    fn random_u64(&self) -> u64 {
        if let Some(rng) = self.rng.get() {
            rng()
        } else {
            rizzdb_core::ctx::default_random_u64()
        }
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.hash_seed.get().copied().unwrap_or((0, 0))
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reads wall-clock UTC microseconds strictly for SQL `CURRENT_TIMESTAMP` / `NOW()` /
/// `CURRENT_DATE` (never used for engine scheduling, durability, or liveness; ADR-0017).
#[allow(clippy::disallowed_methods)]
pub(crate) fn system_utc_micros() -> i64 {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_micros()).unwrap_or(i64::MAX)
}

/// The statement entered on `txn`, or a new engine-metered one entered until the guard drops.
pub(crate) fn ensure(txn: &rizzdb_txn::Txn<'_>) -> Option<rizzdb_txn::StatementGuard> {
    (!txn.has_statement()).then(|| {
        let pool = QueryMemoryPool::from_manager(txn.memory_manager());
        let st = pool.statement();
        let _ = st.rng.set(txn.random_u64_source());
        let _ = st.hash_seed.set(txn.next_stmt_hash_seed());
        txn.enter_statement(st.shared())
    })
}

/// Bytes an operator's working buffer holds, reserved from the statement and returned when it
/// drops.
pub(crate) struct BudgetGuard {
    res: SharedResources,
    reserved: usize,
}

impl BudgetGuard {
    pub(crate) fn new(res: &SharedResources) -> Self {
        Self {
            res: res.clone(),
            reserved: 0,
        }
    }

    /// Reserves `bytes` more.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded` or `QueryCancelled`.
    pub(crate) fn reserve(&mut self, bytes: usize) -> Result<()> {
        self.res.get().reserve(bytes)?;
        self.reserved += bytes;
        Ok(())
    }

    /// Returns up to `bytes` now.
    pub(crate) fn release(&mut self, bytes: usize) {
        let n = bytes.min(self.reserved);
        if n > 0 {
            self.res.get().release(n);
            self.reserved -= n;
        }
    }

    /// Returns everything reserved.
    pub(crate) fn clear(&mut self) {
        let n = self.reserved;
        self.release(n);
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

/// About the heap and inline bytes of `rows` rows of `cols`.
pub(crate) fn columns_bytes(cols: &[Column], rows: usize) -> usize {
    rizzdb_core::query_memory::columns_bytes(cols, rows)
}

/// Byte estimate for a fetched columnar [`Batch`] (columns + row-id vector).
pub(crate) fn batch_bytes(batch: &Batch) -> usize {
    rizzdb_core::query_memory::batch_bytes(batch)
}

/// Estimates the heap + inline byte footprint of a materialized [`crate::ResultSet`].
pub fn estimate_result_set_bytes(rs: &crate::ResultSet) -> usize {
    rs.batches()
        .iter()
        .map(|b| columns_bytes(b.columns(), b.len()))
        .sum()
}

/// RAII reservation of `bytes` held against a [`QueryMemoryPool`] beyond the [`Statement`] that
/// charged them (for example, a suspended `pgwire` portal retaining a materialized
/// [`crate::ResultSet`]; see [`Statement::keep`]). Released automatically when dropped.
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
            self.pool.sub_used(delta);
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
        self.pool.try_add_used(delta)?;
        self.bytes = new_bytes;
        Ok(())
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.pool.sub_used(self.bytes);
        }
    }
}

impl Resources for QueryMemoryPool {
    fn check_cancel(&self) -> Result<()> {
        Ok(())
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.try_add_used(bytes)
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        match self.try_add_used(bytes) {
            Ok(()) => Ok(true),
            Err(Error::MemoryBudgetExceeded { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn release(&self, bytes: usize) {
        self.sub_used(bytes);
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        self.try_add_used_no_reclaim(bytes).is_ok()
    }

    fn release_lock_free(&self, bytes: usize) {
        self.sub_used(bytes);
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.used.load(Ordering::Relaxed).saturating_add(bytes) <= self.limit
            && self
                .manager
                .try_reclaim_for_class(rizzdb_core::MemoryClass::Query, bytes as u64)
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.used.load(Ordering::Relaxed).saturating_add(bytes) <= self.limit
            && self
                .manager
                .with_reclaim_retry(rizzdb_core::MemoryClass::Query, bytes as u64, retry)
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.manager.oom_failpoint_trips()
    }

    fn metered(&self) -> bool {
        true
    }

    fn remaining_bytes(&self) -> Option<usize> {
        Some(self.remaining_bytes())
    }

    fn statement(&self) -> SharedResources {
        self.tracked_resources()
    }

    fn tracked_resources(&self) -> SharedResources {
        match self.weak.upgrade() {
            Some(this) => SharedResources::new(this as Arc<dyn Resources + Send + Sync>),
            None => SharedResources::default(),
        }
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

    fn enum_def(&self, _id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        None
    }

    fn random_u64(&self) -> u64 {
        rizzdb_core::ctx::default_random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }
}

impl QueryMemoryPool {
    /// A pool of `limit` bytes backed by an uncoordinated unlimited [`rizzdb_core::MemoryManager`].
    /// Intended for unit tests; production engines must construct pools via
    /// [`Self::with_manager`] or [`Self::from_manager`].
    pub fn new(limit: usize) -> Arc<Self> {
        Self::with_manager(limit, rizzdb_core::MemoryManager::unlimited())
    }

    /// A pool of `limit` bytes coordinated under the engine's unified
    /// [`rizzdb_core::MemoryManager`] (`MemoryClass::Query`).
    pub fn with_manager(limit: usize, manager: Arc<rizzdb_core::MemoryManager>) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            limit,
            used: AtomicUsize::new(0),
            manager,
            weak: weak.clone(),
        })
    }

    /// A pool sized to the engine [`rizzdb_core::MemoryManager`]'s fixed `MemoryClass::Query` share.
    pub fn from_manager(manager: Arc<rizzdb_core::MemoryManager>) -> Arc<Self> {
        let limit =
            usize::try_from(manager.share(rizzdb_core::MemoryClass::Query)).unwrap_or(usize::MAX);
        Self::with_manager(limit, manager)
    }

    /// Returns a [`SharedResources`] view charging this pool and its backing
    /// [`rizzdb_core::MemoryManager`] (`MemoryClass::Query`) directly (for wire/COPY
    /// [`rizzdb_core::TrackedBuf`] buffers outside a SQL [`Statement`]).
    #[must_use]
    pub fn shared_resources(self: &Arc<Self>) -> SharedResources {
        SharedResources::new(Arc::clone(self) as Arc<dyn Resources + Send + Sync>)
    }

    /// A new statement charging this pool, with `self_weak` eagerly initialized.
    #[must_use]
    pub fn statement(self: &Arc<Self>) -> Arc<Statement> {
        Statement::new().metered(Some(self)).into_arc()
    }

    /// The limit in bytes.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Remaining bytes available before hitting either `self.limit` or the attached
    /// `MemoryManager`'s `MemoryClass::Query` share / global `total_budget` / soft process limit.
    fn remaining_bytes(&self) -> usize {
        let pool_rem = self.limit.saturating_sub(self.used.load(Ordering::Relaxed));
        if self.manager.share(rizzdb_core::MemoryClass::Query) != u64::MAX
            || self.manager.total_budget() != u64::MAX
            || self.manager.soft_process_limit() > 0
        {
            let mgr_rem = usize::try_from(self.manager.remaining(rizzdb_core::MemoryClass::Query))
                .unwrap_or(usize::MAX);
            pool_rem.min(mgr_rem)
        } else {
            pool_rem
        }
    }

    fn try_add_used(&self, bytes: usize) -> Result<()> {
        #[cfg(feature = "testing")]
        let trips_before = self.manager.oom_failpoint_trips();
        match self.try_add_used_no_reclaim(bytes) {
            Ok(()) => Ok(()),
            Err(err) => {
                #[cfg(feature = "testing")]
                if self.manager.oom_failpoint_trips() > trips_before {
                    return Err(err);
                }
                let mut last_err = err;
                if self.used.load(Ordering::Relaxed).saturating_add(bytes) <= self.limit
                    && self.manager.with_reclaim_retry(
                        rizzdb_core::MemoryClass::Query,
                        bytes as u64,
                        || match self.try_add_used_no_reclaim(bytes) {
                            Ok(()) => true,
                            Err(e) => {
                                last_err = e;
                                false
                            }
                        },
                    )
                {
                    return Ok(());
                }
                Err(last_err)
            }
        }
    }

    fn try_add_used_no_reclaim(&self, bytes: usize) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(bytes) else {
                return Err(Error::MemoryBudgetExceeded {
                    used: usize::MAX,
                    budget: self.limit,
                });
            };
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
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        let b = bytes as u64;
        if !self
            .manager
            .try_claim_bounded(rizzdb_core::MemoryClass::Query, b)
        {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
            return Err(self
                .manager
                .budget_exceeded_error(rizzdb_core::MemoryClass::Query, b));
        }
        Ok(())
    }

    fn sub_used(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut cur = self.used.load(Ordering::Relaxed);
        let released = loop {
            let take = cur.min(bytes);
            if take == 0 {
                return;
            }
            match self.used.compare_exchange_weak(
                cur,
                cur - take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break take,
                Err(actual) => cur = actual,
            }
        };
        self.manager
            .sub_bytes(rizzdb_core::MemoryClass::Query, released as u64);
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
        self.try_add_used(bytes)?;
        Ok(MemoryReservation {
            pool: Arc::clone(self),
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statement(pool: &Arc<QueryMemoryPool>) -> Arc<Statement> {
        Arc::new(Statement::new().metered(Some(pool)))
    }

    #[test]
    fn charges_fail_past_the_limit_and_return_at_the_end() {
        let pool = QueryMemoryPool::new(1000);
        let st = statement(&pool);
        st.reserve(FREE_BYTES + 600).unwrap();
        assert_eq!(pool.used(), 600);
        drop(st);
        assert_eq!(pool.used(), 0, "returned at the end");
        let st = statement(&pool);
        st.reserve(FREE_BYTES + 600).unwrap();
        assert!(matches!(
            st.reserve(600),
            Err(Error::MemoryBudgetExceeded { budget: 1000, .. })
        ));
        assert!(st.check_cancel().is_err(), "a refusal is latched");
        drop(st);
        assert_eq!(pool.used(), 0, "returned after a failure");
        let free = Statement::new();
        assert!(
            free.reserve(usize::MAX / 2).is_ok(),
            "unmetered charges are free"
        );
    }

    #[test]
    fn an_oversized_charge_does_not_poison_concurrent_statements() {
        let pool = QueryMemoryPool::new(1000);
        let a = statement(&pool);
        a.reserve(FREE_BYTES + 600).unwrap();
        let b = statement(&pool);
        assert!(b.reserve(FREE_BYTES + 500).is_err());
        assert_eq!(pool.used(), 600, "the refused charge took nothing");
        a.reserve(300).unwrap();
        assert_eq!(pool.used(), 900);
        drop((a, b));
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn try_reserve_does_not_latch() {
        let pool = QueryMemoryPool::new(100);
        let st = statement(&pool);
        assert!(!st.try_reserve(FREE_BYTES + 200).unwrap());
        assert!(st.check_cancel().is_ok());
        assert!(st.try_reserve(FREE_BYTES + 50).unwrap());
        assert_eq!(pool.used(), 50);
    }

    #[test]
    fn keep_moves_charges_without_gap_or_double_count() {
        let pool = QueryMemoryPool::new(1_000);
        let st = statement(&pool);
        st.reserve(FREE_BYTES + 800).unwrap();
        let kept = st.keep(600).unwrap().unwrap();
        drop(st);
        assert_eq!(pool.used(), 600, "excess 200 refunded, 600 kept");
        drop(kept);
        assert_eq!(pool.used(), 0);

        let st = statement(&pool);
        st.reserve(FREE_BYTES + 300).unwrap();
        let kept = st.keep(700).unwrap().unwrap();
        drop(st);
        assert_eq!(pool.used(), 700, "only the difference is reserved anew");
        drop(kept);

        let st = statement(&pool);
        st.reserve(FREE_BYTES + 400).unwrap();
        assert!(matches!(
            st.keep(1_200),
            Err(Error::MemoryBudgetExceeded {
                used: 1_200,
                budget: 1_000
            })
        ));
        drop(st);
        assert_eq!(pool.used(), 0, "a failed keep leaks nothing");
    }

    #[test]
    fn cancellation_latches_and_is_seen_across_threads() {
        let flag = Arc::new(AtomicBool::new(false));
        let st = Arc::new(Statement::new().with_cancel_flag(Arc::clone(&flag)));
        assert!(st.check_cancel().is_ok());
        let other = Arc::clone(&st);
        flag.store(true, Ordering::Relaxed);
        #[allow(clippy::disallowed_methods)] // a thread reading the statement another set
        let seen = std::thread::spawn(move || other.check_cancel())
            .join()
            .expect("join");
        assert!(matches!(seen, Err(Error::QueryCancelled { .. })));
        flag.store(false, Ordering::Relaxed);
        assert!(st.check_cancel().is_err(), "cancellation is latched");
    }

    #[test]
    fn the_statement_time_is_read_once() {
        let st = Statement::new();
        assert_eq!(st.statement_micros(), st.statement_micros());
    }

    #[test]
    fn budget_guard_returns_what_it_reserved() {
        let pool = QueryMemoryPool::new(10_000);
        let st = statement(&pool);
        st.reserve(FREE_BYTES).unwrap();
        let shared = st.shared();
        let mut g = BudgetGuard::new(&shared);
        g.reserve(4_000).unwrap();
        assert_eq!(pool.used(), 4_000);
        g.release(1_000);
        assert_eq!(pool.used(), 3_000);
        drop(g);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn with_manager_enforces_fixed_query_share_independently() {
        use rizzdb_core::{MemoryClass, MemoryManager, MemoryShares};

        let shares = MemoryShares::from_budget(40_000).with_query(6_000);
        let mgr = MemoryManager::with_shares(40_000, shares);
        let cache = Arc::new(mgr.slot(MemoryClass::Cache));
        cache.set(18_000);
        let cache_for_hook = Arc::downgrade(&cache);
        mgr.set_reclaim_hook(Arc::new(move || {
            if let Some(cache) = cache_for_hook.upgrade() {
                cache.set(0);
            }
        }));

        // Even with a larger local pool limit (8_000), the manager's fixed Query share (6_000)
        // governs without evicting Cache.
        let pool = QueryMemoryPool::with_manager(8_000, Arc::clone(&mgr));
        let st = statement(&pool);

        st.reserve(FREE_BYTES + 5_000).unwrap();
        assert_eq!(pool.used(), 5_000);
        assert_eq!(mgr.used(MemoryClass::Query), 5_000);
        assert_eq!(mgr.used(MemoryClass::Cache), 18_000);
        assert_eq!(mgr.snapshot().reclaims, 0);

        // Filling WriteBuffer and ResidentMeta within total_budget (18k + 5k + 10k + 5k = 38k <= 40k)
        // does not steal Query's remaining 1_000 bytes.
        let wb = mgr.reserve_mandatory(MemoryClass::WriteBuffer, 10_000);
        let meta = mgr.reserve_mandatory(MemoryClass::ResidentMeta, 5_000);
        st.reserve(1_000).unwrap();
        assert_eq!(pool.used(), 6_000);
        assert_eq!(mgr.used(MemoryClass::Query), 6_000);

        // Exceeding Query's fixed 6_000-byte share fails cleanly with MemoryBudgetExceeded.
        assert!(matches!(
            st.reserve(1),
            Err(Error::MemoryBudgetExceeded {
                used: 6_001,
                budget: 6_000
            })
        ));
        assert_eq!(pool.used(), 6_000);
        assert_eq!(mgr.used(MemoryClass::Cache), 18_000);

        // Keep transfers bytes out of statement into MemoryReservation without double-counting.
        let kept = st.keep(3_000).unwrap().unwrap();
        drop(st);
        assert_eq!(pool.used(), 3_000);
        assert_eq!(mgr.used(MemoryClass::Query), 3_000);

        drop(kept);
        drop((wb, meta));
        assert_eq!(pool.used(), 0);
        assert_eq!(mgr.used(MemoryClass::Query), 0);
    }

    #[test]
    fn speculative_guard_prevents_oom_latch_while_preserving_cancel_latch() {
        let pool = QueryMemoryPool::new(4_000);
        let cancel = Arc::new(AtomicBool::new(false));
        let st = Statement::new()
            .metered(Some(&pool))
            .with_cancel_flag(Arc::clone(&cancel));
        st.reserve(FREE_BYTES).unwrap();

        {
            let _outer = rizzdb_core::ctx::SpeculativeGuard::new(&st);
            {
                let _inner = rizzdb_core::ctx::SpeculativeGuard::new(&st);
                assert!(matches!(
                    st.reserve(8_000),
                    Err(Error::MemoryBudgetExceeded { .. })
                ));
                // Must NOT latch Statement::account.exceeded while guard is held.
                st.check_cancel().unwrap();
                st.reserve(1_000).unwrap();
                st.release(1_000);
            }
            // Outer guard still active: refusal still does not latch.
            assert!(matches!(
                st.reserve(8_000),
                Err(Error::MemoryBudgetExceeded { .. })
            ));
            st.check_cancel().unwrap();
        }

        // After all SpeculativeGuards drop, refusal latches normally.
        assert!(matches!(
            st.reserve(8_000),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            st.check_cancel(),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(pool.used(), 0);

        // Cancellation inside a SpeculativeGuard STILL latches unconditionally.
        let st2 = Statement::new()
            .metered(Some(&pool))
            .with_cancel_flag(Arc::clone(&cancel));
        {
            let _spec = rizzdb_core::ctx::SpeculativeGuard::new(&st2);
            cancel.store(true, Ordering::Relaxed);
            assert!(matches!(st2.reserve(16), Err(Error::QueryCancelled { .. })));
        }
        cancel.store(false, Ordering::Relaxed);
        assert!(matches!(
            st2.check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
    }
}
