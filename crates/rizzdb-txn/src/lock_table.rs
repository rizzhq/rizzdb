//! In-memory sharded multi-granularity lock table with an 8-mode `{Intent, Escalated} ×
//! {KeyShare, Share, NoKeyUpdate, Update}` table lock lattice, FIFO waiters, lazy-registered
//! [`WaitGraph`] deadlock detection triggered after `deadlock_timeout` on the [`Clock`] seam,
//! `lock_timeout`, and upgrade-safe cancel/timeout handling (`ADR-0082`).
//!
//! Lock order inside `RowLockTable`:
//! `single_shard` (`table_shard` OR `row_shard`) < `wait_graph` (never nested with
//! `WaiterNode::state`). Every acquire, release, cancel, and deadlock check holds at most **one**
//! shard lock at a time — zero multi-shard or stop-the-world lock acquisitions.

use rizzdb_core::{FxMap, FxSet};
use std::collections::VecDeque;
use std::time::Duration;

use rizzdb_core::ctx::SharedResources;
use rizzdb_core::{Error, LockMode, LockWait, Result, RowId, TxnId};
use rizzdb_sync::locks::{KeyedRankedMutex, RankedMutex, rank};
use rizzdb_sync::sync::{Arc, AtomicBool, Condvar, Ordering};

use crate::Clock;
use crate::catalog::CommittedTableId;

/// Number of table-lock shards (power of two).
#[cfg(not(loom))]
const TABLE_SHARDS: usize = 16;
#[cfg(loom)]
const TABLE_SHARDS: usize = 2;

/// Number of row-lock shards (power of two).
#[cfg(not(loom))]
const ROW_SHARDS: usize = 64;
#[cfg(loom)]
const ROW_SHARDS: usize = 2;

/// Approximate memory charged to the transaction's memory account per held row lock (`ADR-0082`).
pub(crate) const ROW_LOCK_ENTRY_BYTES: usize = 64;

/// Polling slice while waiting for a lock so cancellation and `statement_timeout` are observed
/// promptly without busy-spinning.
const WAIT_POLL_SLICE: Duration = Duration::from_millis(10);

/// Default delay before a blocked waiter lazily registers in `WaitGraph` and runs cycle detection.
/// `Duration::ZERO` under `#[cfg(any(loom, shuttle))]` so model checkers explore cycles
/// immediately without relying on real-time `Condvar::wait_timeout` wakeups.
#[cfg(not(any(loom, shuttle)))]
const DEFAULT_DEADLOCK_TIMEOUT: Duration = Duration::from_millis(5);
#[cfg(any(loom, shuttle))]
const DEFAULT_DEADLOCK_TIMEOUT: Duration = Duration::ZERO;

/// Result of an internal lock-table acquisition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcquireResult {
    /// Lock acquired without blocking.
    Immediate,
    /// Lock acquired after waiting for another transaction.
    AfterWait,
    /// Row lock was skipped (`LockWait::SkipLocked`).
    Skipped,
}

/// Multi-granularity table-level lock mode (`ADR-0082`): exact 8-mode product lattice
/// `{Intent, Escalated} × {KeyShare, Share, NoKeyUpdate, Update}`.
///
/// Intent modes are mutually compatible with one another so distinct transactions can hold
/// arbitrary row locks on different rows concurrently. Escalated modes cover every row of the
/// table and follow the exact [`LockMode::compatible`] matrix against both intent and escalated
/// locks of other transactions (for example, escalated [`TableLockMode::KeyShare`] remains
/// compatible with concurrent [`TableLockMode::IntentNoKeyUpdate`] and
/// [`TableLockMode::NoKeyUpdate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TableLockMode {
    /// Intent `KeyShare`: transaction holds (or is acquiring) `KeyShare` row locks on this table.
    IntentKeyShare,
    /// Intent `Share`: transaction holds (or is acquiring) `Share` row locks on this table.
    IntentShare,
    /// Intent `NoKeyUpdate`: transaction holds (or is acquiring) `NoKeyUpdate` row locks on this table.
    IntentNoKeyUpdate,
    /// Intent `Update`: transaction holds (or is acquiring) `Update` row locks on this table.
    IntentUpdate,
    /// Escalated table-level `KeyShare` lock covering every row of the table.
    KeyShare,
    /// Escalated table-level `Share` lock covering every row of the table.
    Share,
    /// Escalated table-level `NoKeyUpdate` lock covering every row of the table.
    NoKeyUpdate,
    /// Escalated table-level `Update` lock covering every row of the table.
    Update,
}

impl TableLockMode {
    /// All eight table lock modes.
    #[cfg(all(test, not(loom)))]
    pub(crate) const ALL: [Self; 8] = [
        Self::IntentKeyShare,
        Self::IntentShare,
        Self::IntentNoKeyUpdate,
        Self::IntentUpdate,
        Self::KeyShare,
        Self::Share,
        Self::NoKeyUpdate,
        Self::Update,
    ];

    /// Table intent mode required before acquiring a row lock of `mode`.
    #[inline]
    pub(crate) const fn from_row_intent(mode: LockMode) -> Self {
        match mode {
            LockMode::KeyShare => Self::IntentKeyShare,
            LockMode::Share => Self::IntentShare,
            LockMode::NoKeyUpdate => Self::IntentNoKeyUpdate,
            LockMode::Update => Self::IntentUpdate,
        }
    }

    /// Escalated table lock mode corresponding to row lock strength `mode`.
    #[inline]
    pub(crate) const fn escalated_from_row(mode: LockMode) -> Self {
        match mode {
            LockMode::KeyShare => Self::KeyShare,
            LockMode::Share => Self::Share,
            LockMode::NoKeyUpdate => Self::NoKeyUpdate,
            LockMode::Update => Self::Update,
        }
    }

    /// Underlying row lock strength component of this table lock mode.
    #[inline]
    pub(crate) const fn row_mode(self) -> LockMode {
        match self {
            Self::IntentKeyShare | Self::KeyShare => LockMode::KeyShare,
            Self::IntentShare | Self::Share => LockMode::Share,
            Self::IntentNoKeyUpdate | Self::NoKeyUpdate => LockMode::NoKeyUpdate,
            Self::IntentUpdate | Self::Update => LockMode::Update,
        }
    }

    /// Whether this table lock is an escalated table-wide lock rather than an intent lock.
    #[inline]
    pub(crate) const fn is_escalated(self) -> bool {
        matches!(
            self,
            Self::KeyShare | Self::Share | Self::NoKeyUpdate | Self::Update
        )
    }

    /// Whether this escalated table lock covers a row lock of `mode`.
    #[inline]
    pub(crate) const fn covers_row(self, mode: LockMode) -> bool {
        self.is_escalated() && self.row_mode().index() >= mode.index()
    }
}

/// Mode algebra shared by row-level ([`LockMode`]) and table-level ([`TableLockMode`]) entries.
pub(crate) trait LockModeOps: Copy + Eq + std::fmt::Debug {
    /// Whether `self` and `other` can be held simultaneously by distinct transactions.
    fn compatible(self, other: Self) -> bool;
    /// Whether holding `self` already satisfies a request for `req`.
    fn covers(self, req: Self) -> bool;
    /// Least upper bound covering both `self` and `other` for a single transaction.
    fn join(self, other: Self) -> Self;
}

impl LockModeOps for LockMode {
    #[inline]
    fn compatible(self, other: Self) -> bool {
        LockMode::compatible(self, other)
    }

    #[inline]
    fn covers(self, req: Self) -> bool {
        self >= req
    }

    #[inline]
    fn join(self, other: Self) -> Self {
        self.max_mode(other)
    }
}

impl LockModeOps for TableLockMode {
    #[inline]
    fn compatible(self, other: Self) -> bool {
        (!self.is_escalated() && !other.is_escalated())
            || self.row_mode().compatible(other.row_mode())
    }

    #[inline]
    fn covers(self, req: Self) -> bool {
        (self.is_escalated() || !req.is_escalated())
            && self.row_mode().index() >= req.row_mode().index()
    }

    #[inline]
    fn join(self, other: Self) -> Self {
        let escalated = self.is_escalated() || other.is_escalated();
        let row_mode = self.row_mode().max_mode(other.row_mode());
        if escalated {
            Self::escalated_from_row(row_mode)
        } else {
            Self::from_row_intent(row_mode)
        }
    }
}

#[derive(Debug)]
struct WaiterState {
    granted: bool,
    closed: bool,
}

#[derive(Debug)]
struct WaiterNode {
    state: RankedMutex<WaiterState, { rank::LEAF }>,
    cv: Condvar,
    /// 1-bit flag indicating this waiter currently has edges registered in `WaitGraph`.
    /// Fast-path uncontended/short waits never touch the global `WaitGraph` mutex.
    in_wait_graph: AtomicBool,
}

impl WaiterNode {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: RankedMutex::new(WaiterState {
                granted: false,
                closed: false,
            }),
            cv: Condvar::new(),
            in_wait_graph: AtomicBool::new(false),
        })
    }

    fn mark_granted(&self) {
        let mut s = self.state.lock();
        s.granted = true;
        self.cv.notify_one();
    }

    fn mark_closed(&self) {
        let mut s = self.state.lock();
        s.closed = true;
        self.cv.notify_one();
    }

    fn notify(&self) {
        let _g = self.state.lock();
        self.cv.notify_one();
    }
}

/// Lazy-registered global wait-for graph (`waiter_txn -> blocker_txns`).
/// Acquired strictly under a single shard lock (`single_shard < wait_graph`) only after a
/// waiter has blocked for `deadlock_timeout`, or when removing an already-registered waiter.
#[derive(Debug, Default)]
struct WaitGraph {
    edges: FxMap<TxnId, Vec<TxnId>>,
}

#[derive(Debug)]
struct Waiter<M> {
    txn: TxnId,
    mode: M,
    /// `true` when `txn` already holds a weaker mode in `holders` and is upgrading to `mode`.
    upgrade: bool,
    node: Arc<WaiterNode>,
}

#[derive(Debug)]
struct LockEntry<M> {
    holders: FxMap<TxnId, M>,
    waiters: VecDeque<Waiter<M>>,
}

impl<M> Default for LockEntry<M> {
    fn default() -> Self {
        Self {
            holders: FxMap::new(),
            waiters: VecDeque::new(),
        }
    }
}

impl<M: LockModeOps> LockEntry<M> {
    fn is_empty(&self) -> bool {
        self.holders.is_empty() && self.waiters.is_empty()
    }

    /// Whether `txn` requesting `mode` conflicts with any OTHER holder on this entry.
    fn conflicts_with_holders(&self, txn: TxnId, mode: M) -> bool {
        self.holders
            .iter()
            .any(|(&h, &m)| h != txn && !m.compatible(mode))
    }

    /// Whether a non-upgrade `txn` requesting `mode` must wait behind an incompatible queued
    /// waiter (FIFO fairness preventing starvation of stronger requests).
    fn blocked_by_waiters(&self, txn: TxnId, mode: M) -> bool {
        if self.holders.contains_key(&txn) {
            return false;
        }
        self.waiters
            .iter()
            .any(|w| w.txn != txn && !w.mode.compatible(mode))
    }

    /// Grants every waiter whose grant precondition holds:
    /// 1. Upgrade waiters (`w.upgrade`) are checked first and granted whenever
    ///    `!conflicts_with_holders(w.txn, w.mode)`.
    /// 2. Remaining waiters are scanned in FIFO order and granted whenever
    ///    `!conflicts_with_holders(w.txn, w.mode)` and every earlier still-queued waiter has a
    ///    mode compatible with `w.mode`.
    ///
    /// This predicate is the exact dual of the wait-for edges collected by
    /// [`LockEntry::collect_waiter_blockers`], guaranteeing zero stranded waiters and exact
    /// deadlock detection.
    fn grant_ready(&mut self, wait_graph: &RankedMutex<WaitGraph, { rank::WAIT_GRAPH }>) {
        // Pass 1: upgrade waiters (never blocked by non-upgrade waiters).
        let mut i = 0;
        while i < self.waiters.len() {
            let can_grant = {
                let w = &self.waiters[i];
                w.upgrade && !self.conflicts_with_holders(w.txn, w.mode)
            };
            if can_grant {
                let w = self.waiters.remove(i).expect("index valid");
                self.holders
                    .entry(w.txn)
                    .and_modify(|m| *m = m.join(w.mode))
                    .or_insert(w.mode);
                // Remove old WaitGraph edge BEFORE waking the waiter so it cannot resume,
                // block on another shard, register a new edge, and have us delete that live edge.
                if w.node.in_wait_graph.swap(false, Ordering::AcqRel) {
                    wait_graph.lock().edges.remove(&w.txn);
                }
                w.node.mark_granted();
            } else {
                i += 1;
            }
        }

        // Pass 2: FIFO non-upgrade waiters compatible with holders and all earlier queued waiters.
        let mut i = 0;
        while i < self.waiters.len() {
            let can_grant = {
                let w = &self.waiters[i];
                if w.upgrade || self.conflicts_with_holders(w.txn, w.mode) {
                    false
                } else {
                    self.waiters
                        .iter()
                        .take(i)
                        .all(|earlier| earlier.txn == w.txn || earlier.mode.compatible(w.mode))
                }
            };
            if can_grant {
                let w = self.waiters.remove(i).expect("index valid");
                self.holders
                    .entry(w.txn)
                    .and_modify(|m| *m = m.join(w.mode))
                    .or_insert(w.mode);
                if w.node.in_wait_graph.swap(false, Ordering::AcqRel) {
                    wait_graph.lock().edges.remove(&w.txn);
                }
                w.node.mark_granted();
            } else {
                i += 1;
            }
        }

        self.refresh_registered_waiters(wait_graph);
    }

    /// Refreshes `wait_graph` edges for any remaining registered waiters whose blocker set changed
    /// (e.g. a co-holder released, an earlier waiter canceled, or a co-holder upgraded in place).
    /// Must be called under the single shard lock (`single_shard < wait_graph`).
    fn refresh_registered_waiters(
        &self,
        wait_graph: &RankedMutex<WaitGraph, { rank::WAIT_GRAPH }>,
    ) {
        if self.waiters.is_empty() {
            return;
        }
        let mut refreshed: Vec<(TxnId, Vec<TxnId>)> = Vec::new();
        for w in &self.waiters {
            if w.node.in_wait_graph.load(Ordering::Acquire)
                && let Some(blockers) = self.collect_waiter_blockers(&w.node)
            {
                refreshed.push((w.txn, blockers));
            }
        }
        if !refreshed.is_empty() {
            let mut wg = wait_graph.lock();
            for (txn, blockers) in refreshed {
                wg.edges.insert(txn, blockers);
            }
        }
    }

    /// Returns the blocker transactions currently blocking `node` if `node` is still queued in
    /// `self.waiters`, or `None` if `node` was already granted/removed.
    fn collect_waiter_blockers(&self, node: &Arc<WaiterNode>) -> Option<Vec<TxnId>> {
        let pos = self
            .waiters
            .iter()
            .position(|w| Arc::ptr_eq(&w.node, node))?;
        let w = &self.waiters[pos];
        let mut blockers = Vec::new();
        for (&h, &hm) in &self.holders {
            if h != w.txn && !hm.compatible(w.mode) && !blockers.contains(&h) {
                blockers.push(h);
            }
        }
        if !w.upgrade {
            for earlier in self.waiters.iter().take(pos) {
                if earlier.txn != w.txn
                    && !earlier.mode.compatible(w.mode)
                    && !blockers.contains(&earlier.txn)
                {
                    blockers.push(earlier.txn);
                }
            }
        }
        Some(blockers)
    }

    /// Enqueues `waiter` (upgrades ahead of non-upgrade waiters, preserving FIFO within each).
    fn enqueue(&mut self, waiter: Waiter<M>) {
        if waiter.upgrade {
            let pos = self
                .waiters
                .iter()
                .position(|w| !w.upgrade)
                .unwrap_or(self.waiters.len());
            self.waiters.insert(pos, waiter);
        } else {
            self.waiters.push_back(waiter);
        }
    }

    /// Cancels `node` on timeout/cancel/close. If `node` was concurrently granted before the
    /// shard lock was acquired, restores `txn` to `prev_mode` (`Some(old)` -> downgrade back to
    /// `old`; `None` -> remove `txn` from `holders`), preserving any pre-existing weaker lock.
    fn cancel_waiter(
        &mut self,
        txn: TxnId,
        node: &Arc<WaiterNode>,
        prev_mode: Option<M>,
        wait_graph: &RankedMutex<WaitGraph, { rank::WAIT_GRAPH }>,
    ) {
        if node.in_wait_graph.swap(false, Ordering::AcqRel) {
            wait_graph.lock().edges.remove(&txn);
        }
        if let Some(pos) = self.waiters.iter().position(|w| Arc::ptr_eq(&w.node, node)) {
            self.waiters.remove(pos);
        } else if node.state.lock().granted {
            match prev_mode {
                Some(old) => {
                    self.holders.insert(txn, old);
                }
                None => {
                    self.holders.remove(&txn);
                }
            }
        }
        self.grant_ready(wait_graph);
    }
}

#[derive(Clone, Copy, Debug)]
enum EntryTarget {
    Table(CommittedTableId),
    Row(CommittedTableId, RowId),
}

#[inline]
fn table_shard_index(table: CommittedTableId, shard_count: usize) -> usize {
    let mut x = table.raw().get() as u64;
    x ^= x >> 16;
    x = x.wrapping_mul(0x045d_9f3b);
    x ^= x >> 16;
    (x as usize) % shard_count
}

#[inline]
fn row_shard_index(table: CommittedTableId, row: RowId, shard_count: usize) -> usize {
    // Mix table and row bits (SplitMix64 finalizer).
    let mut x = ((table.raw().get() as u64) << 32) ^ row.sequence;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x as usize) % shard_count
}

type TableShardMap = FxMap<CommittedTableId, LockEntry<TableLockMode>>;
type RowShardMap = FxMap<(CommittedTableId, RowId), LockEntry<LockMode>>;

/// Engine-wide sharded multi-granularity lock table (`ADR-0082`).
#[derive(Debug)]
pub(crate) struct RowLockTable {
    /// Sharded table-level locks (`IS`, `IX`, `S`, `X`), ranked by ascending shard index (`ADR-0019`).
    table_shards: Box<[KeyedRankedMutex<TableShardMap, { rank::TABLE_LOCK_SHARD }>]>,
    /// Sharded row-level locks (`Shared`, `Exclusive`) keyed by `(CommittedTableId, RowId)`, ranked by
    /// ascending shard index (`ADR-0019`).
    row_shards: Box<[KeyedRankedMutex<RowShardMap, { rank::ROW_LOCK_SHARD }>]>,
    /// Lazy-registered wait-for graph for single-shard deadlock detection (`rank::WAIT_GRAPH`).
    wait_graph: RankedMutex<WaitGraph, { rank::WAIT_GRAPH }>,
    /// Delay before a blocked waiter registers in `wait_graph` and runs cycle detection.
    deadlock_timeout: Duration,
    /// Set on engine close to wake all blocked waiters with `Error::Closed`.
    closed: AtomicBool,
}

impl Default for RowLockTable {
    fn default() -> Self {
        Self::new()
    }
}

impl RowLockTable {
    pub(crate) fn new() -> Self {
        Self::with_shards(TABLE_SHARDS, ROW_SHARDS)
    }

    pub(crate) fn with_shards(table_shard_count: usize, row_shard_count: usize) -> Self {
        Self::with_shards_and_deadlock_timeout(
            table_shard_count,
            row_shard_count,
            DEFAULT_DEADLOCK_TIMEOUT,
        )
    }

    pub(crate) fn with_shards_and_deadlock_timeout(
        table_shard_count: usize,
        row_shard_count: usize,
        deadlock_timeout: Duration,
    ) -> Self {
        debug_assert!(table_shard_count > 0 && row_shard_count > 0);
        let mut table_shards = Vec::with_capacity(table_shard_count.min(1024));
        for idx in 0..table_shard_count {
            table_shards.push(KeyedRankedMutex::new(idx as u64, FxMap::new()));
        }
        let mut row_shards = Vec::with_capacity(row_shard_count.min(1024));
        for idx in 0..row_shard_count {
            row_shards.push(KeyedRankedMutex::new(idx as u64, FxMap::new()));
        }
        Self {
            table_shards: table_shards.into_boxed_slice(),
            row_shards: row_shards.into_boxed_slice(),
            wait_graph: RankedMutex::new(WaitGraph::default()),
            deadlock_timeout,
            closed: AtomicBool::new(false),
        }
    }

    /// Returns `true` when no table or row locks/waiters or wait-graph edges remain (for models/tests).
    #[cfg(all(test, any(loom, shuttle)))]
    pub(crate) fn is_empty(&self) -> bool {
        let table_guards: Vec<_> = self
            .table_shards
            .iter()
            .map(KeyedRankedMutex::lock)
            .collect();
        let row_guards: Vec<_> = self.row_shards.iter().map(KeyedRankedMutex::lock).collect();
        let wg_empty = self.wait_graph.lock().edges.is_empty();
        table_guards.iter().all(|g| g.is_empty())
            && row_guards.iter().all(|g| g.is_empty())
            && wg_empty
    }

    /// Marks the lock table closed and wakes every blocked waiter so they fail with `Error::Closed`.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        for shard in self.table_shards.iter() {
            let map = shard.lock();
            let mut keys: Vec<CommittedTableId> = map.keys().copied().collect();
            keys.sort_unstable();
            for k in keys {
                if let Some(entry) = map.get(&k) {
                    for w in &entry.waiters {
                        w.node.mark_closed();
                    }
                }
            }
        }
        for shard in self.row_shards.iter() {
            let map = shard.lock();
            let mut keys: Vec<(CommittedTableId, RowId)> = map.keys().copied().collect();
            keys.sort_unstable();
            for k in keys {
                if let Some(entry) = map.get(&k) {
                    for w in &entry.waiters {
                        w.node.mark_closed();
                    }
                }
            }
        }
    }

    /// Acquires a table-level lock (`IS`, `IX`, `S`, or `X`) on `table` for `txn`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn acquire_table_mode(
        &self,
        txn: TxnId,
        table: CommittedTableId,
        mode: TableLockMode,
        wait: LockWait,
        timeout: Option<Duration>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<AcquireResult> {
        let deadline = timeout.map(|d| clock.now().saturating_add(d));
        self.acquire_table_mode_until(txn, table, mode, wait, deadline, stmt, clock)
    }

    #[allow(clippy::too_many_arguments)]
    fn acquire_table_mode_until(
        &self,
        txn: TxnId,
        table: CommittedTableId,
        mode: TableLockMode,
        wait: LockWait,
        deadline: Option<crate::MonoTime>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<AcquireResult> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        stmt.check_cancel()?;

        let shard = &self.table_shards[table_shard_index(table, self.table_shards.len())];
        let (node, prev_mode): (Arc<WaiterNode>, Option<TableLockMode>) = {
            let mut map = shard.lock();
            let entry = map.entry(table).or_default();
            let existing = entry.holders.get(&txn).copied();
            if let Some(held) = existing
                && held.covers(mode)
            {
                return Ok(AcquireResult::Immediate);
            }
            let target_mode = existing.map_or(mode, |h| h.join(mode));
            let conflict = entry.conflicts_with_holders(txn, target_mode)
                || entry.blocked_by_waiters(txn, target_mode);
            if !conflict {
                entry.holders.insert(txn, target_mode);
                entry.refresh_registered_waiters(&self.wait_graph);
                return Ok(AcquireResult::Immediate);
            }

            match wait {
                LockWait::NoWait => {
                    if entry.is_empty() {
                        map.remove(&table);
                    }
                    return Err(Error::LockNotAvailable { table: table.raw() });
                }
                LockWait::SkipLocked => {
                    if entry.is_empty() {
                        map.remove(&table);
                    }
                    return Ok(AcquireResult::Skipped);
                }
                LockWait::Wait => {
                    let node = WaiterNode::new();
                    let is_upgrade = existing.is_some();
                    entry.enqueue(Waiter {
                        txn,
                        mode: target_mode,
                        upgrade: is_upgrade,
                        node: Arc::clone(&node),
                    });
                    if is_upgrade {
                        // Upgrade waiters are inserted ahead of non-upgrade waiters, so any
                        // already-registered incompatible non-upgrade waiter behind us gains
                        // a new blocker edge.
                        entry.refresh_registered_waiters(&self.wait_graph);
                    }
                    (node, existing)
                }
            }
        };

        match self.wait_on_node(
            txn,
            EntryTarget::Table(table),
            &node,
            table,
            deadline,
            stmt,
            clock,
        ) {
            Ok(()) => Ok(AcquireResult::AfterWait),
            Err(Error::DeadlockDetected) => Err(Error::DeadlockDetected),
            Err(e) => {
                self.cancel_table_waiter(table, txn, &node, prev_mode);
                Err(e)
            }
        }
    }

    /// Acquires a row lock on `(table, row)` in `mode` for `txn`, first ensuring `txn` holds the
    /// covering table intent lock (`TableLockMode::from_row_intent(mode)`).
    ///
    /// `prev_table_mode` is the table lock mode `txn` already holds on `table` (if any). If a
    /// table intent is newly acquired or upgraded for this call and the row lock subsequently
    /// fails, deadlocks, times out, or skips, the table entry is restored to `prev_table_mode`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn acquire_row(
        &self,
        txn: TxnId,
        table: CommittedTableId,
        row: RowId,
        mode: LockMode,
        prev_table_mode: Option<TableLockMode>,
        wait: LockWait,
        timeout: Option<Duration>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<AcquireResult> {
        let deadline = timeout.map(|d| clock.now().saturating_add(d));
        let intent = TableLockMode::from_row_intent(mode);
        let need_table_intent = !prev_table_mode.is_some_and(|m| m.covers(intent));
        let mut waited = false;

        // 1. Acquire covering table intent lock before touching the row shard so table escalation
        //    conflicts directly on `table_shards` with zero TOCTOU race.
        if need_table_intent {
            match self.acquire_table_mode_until(txn, table, intent, wait, deadline, stmt, clock)? {
                AcquireResult::Immediate => {}
                AcquireResult::AfterWait => waited = true,
                AcquireResult::Skipped => return Ok(AcquireResult::Skipped),
            }
        }

        // 2. Acquire the row lock in its shard.
        let row_res =
            self.acquire_row_only_until(txn, table, row, mode, wait, deadline, stmt, clock);
        match row_res {
            Ok(AcquireResult::Immediate) => Ok(if waited {
                AcquireResult::AfterWait
            } else {
                AcquireResult::Immediate
            }),
            Ok(AcquireResult::AfterWait) => Ok(AcquireResult::AfterWait),
            Ok(AcquireResult::Skipped) => {
                if need_table_intent {
                    self.restore_table_mode(txn, table, prev_table_mode);
                }
                Ok(AcquireResult::Skipped)
            }
            Err(e) => {
                if need_table_intent {
                    self.restore_table_mode(txn, table, prev_table_mode);
                }
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn acquire_row_only_until(
        &self,
        txn: TxnId,
        table: CommittedTableId,
        row: RowId,
        mode: LockMode,
        wait: LockWait,
        deadline: Option<crate::MonoTime>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<AcquireResult> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        stmt.check_cancel()?;

        let shard = &self.row_shards[row_shard_index(table, row, self.row_shards.len())];
        let (node, prev_mode): (Arc<WaiterNode>, Option<LockMode>) = {
            let mut map = shard.lock();
            let entry = map.entry((table, row)).or_default();
            let existing = entry.holders.get(&txn).copied();
            if let Some(held) = existing
                && held.covers(mode)
            {
                return Ok(AcquireResult::Immediate);
            }
            let target_mode = existing.map_or(mode, |h| h.join(mode));
            let conflict = entry.conflicts_with_holders(txn, target_mode)
                || entry.blocked_by_waiters(txn, target_mode);
            if !conflict {
                entry.holders.insert(txn, target_mode);
                entry.refresh_registered_waiters(&self.wait_graph);
                return Ok(AcquireResult::Immediate);
            }

            match wait {
                LockWait::NoWait => {
                    if entry.is_empty() {
                        map.remove(&(table, row));
                    }
                    return Err(Error::LockNotAvailable { table: table.raw() });
                }
                LockWait::SkipLocked => {
                    if entry.is_empty() {
                        map.remove(&(table, row));
                    }
                    return Ok(AcquireResult::Skipped);
                }
                LockWait::Wait => {
                    let node = WaiterNode::new();
                    let is_upgrade = existing.is_some();
                    entry.enqueue(Waiter {
                        txn,
                        mode: target_mode,
                        upgrade: is_upgrade,
                        node: Arc::clone(&node),
                    });
                    if is_upgrade {
                        entry.refresh_registered_waiters(&self.wait_graph);
                    }
                    (node, existing)
                }
            }
        };

        match self.wait_on_node(
            txn,
            EntryTarget::Row(table, row),
            &node,
            table,
            deadline,
            stmt,
            clock,
        ) {
            Ok(()) => Ok(AcquireResult::AfterWait),
            Err(Error::DeadlockDetected) => Err(Error::DeadlockDetected),
            Err(e) => {
                self.cancel_row_waiter(table, row, txn, &node, prev_mode);
                Err(e)
            }
        }
    }

    /// Restores `txn`'s table lock on `table` to `mode` (`None` removes `txn` from `holders`),
    /// waking any waiters now unblocked.
    pub(crate) fn restore_table_mode(
        &self,
        txn: TxnId,
        table: CommittedTableId,
        mode: Option<TableLockMode>,
    ) {
        let shard = &self.table_shards[table_shard_index(table, self.table_shards.len())];
        let mut map = shard.lock();
        if let Some(entry) = map.get_mut(&table) {
            match mode {
                Some(m) => {
                    entry.holders.insert(txn, m);
                }
                None => {
                    entry.holders.remove(&txn);
                }
            }
            entry.grant_ready(&self.wait_graph);
            if entry.is_empty() {
                map.remove(&table);
            }
        }
    }

    /// Restores `txn`'s row lock on `(table, row)` to `prev_mode` (`Some(m)` downgrades a failed
    /// or skipped upgrade back to `m`; `None` removes `txn` from `holders`), waking any waiters
    /// now unblocked.
    pub(crate) fn restore_row_mode(
        &self,
        txn: TxnId,
        table: CommittedTableId,
        row: RowId,
        prev_mode: Option<LockMode>,
    ) {
        let shard = &self.row_shards[row_shard_index(table, row, self.row_shards.len())];
        let mut map = shard.lock();
        if let Some(entry) = map.get_mut(&(table, row)) {
            match prev_mode {
                Some(m) => {
                    entry.holders.insert(txn, m);
                }
                None => {
                    entry.holders.remove(&txn);
                }
            }
            entry.grant_ready(&self.wait_graph);
            if entry.is_empty() {
                map.remove(&(table, row));
            }
        }
    }

    /// Releases all individual row locks on `table` held by `txn` (used right after `txn`
    /// escalates to a table-level `S`/`X` lock on `table`).
    pub(crate) fn release_rows(&self, txn: TxnId, table: CommittedTableId, rows: &[RowId]) {
        for &row in rows {
            let shard = &self.row_shards[row_shard_index(table, row, self.row_shards.len())];
            let mut map = shard.lock();
            if let Some(entry) = map.get_mut(&(table, row)) {
                entry.holders.remove(&txn);
                entry.grant_ready(&self.wait_graph);
                if entry.is_empty() {
                    map.remove(&(table, row));
                }
            }
            if map.is_empty() && map.capacity() > 64 {
                map.shrink_to(0);
            }
        }
    }

    /// Releases all row locks and table locks (intent and escalated) held by `txn` at
    /// transaction end (after publish or rollback; `ADR-0082`).
    pub(crate) fn release_all(
        &self,
        txn: TxnId,
        rows: &[(CommittedTableId, RowId)],
        tables: &[CommittedTableId],
    ) {
        for &(table, row) in rows {
            let shard = &self.row_shards[row_shard_index(table, row, self.row_shards.len())];
            let mut map = shard.lock();
            if let Some(entry) = map.get_mut(&(table, row)) {
                entry.holders.remove(&txn);
                entry.grant_ready(&self.wait_graph);
                if entry.is_empty() {
                    map.remove(&(table, row));
                }
            }
            if map.is_empty() && map.capacity() > 64 {
                map.shrink_to(0);
            }
        }

        for &table in tables {
            let shard = &self.table_shards[table_shard_index(table, self.table_shards.len())];
            let mut map = shard.lock();
            if let Some(entry) = map.get_mut(&table) {
                entry.holders.remove(&txn);
                entry.grant_ready(&self.wait_graph);
                if entry.is_empty() {
                    map.remove(&table);
                }
            }
            if map.is_empty() && map.capacity() > 64 {
                map.shrink_to(0);
            }
        }
    }

    /// Single-shard lazy wait-graph registration and deadlock DFS.
    ///
    /// Acquires **only** the single shard for `target`, then `wait_graph` (`single_shard <
    /// wait_graph`). If `node` is still queued, registers `txn -> blockers` and checks for a
    /// cycle reaching `txn`. On cycle, atomically unregisters `txn`, removes `node` from the
    /// shard's waiter queue, runs `grant_ready`, and returns `Err(Error::DeadlockDetected)`.
    fn register_and_check_deadlock(
        &self,
        txn: TxnId,
        target: EntryTarget,
        node: &Arc<WaiterNode>,
    ) -> Result<()> {
        match target {
            EntryTarget::Table(t) => {
                let shard = &self.table_shards[table_shard_index(t, self.table_shards.len())];
                let mut map = shard.lock();
                let Some(entry) = map.get_mut(&t) else {
                    return Ok(());
                };
                if self.check_entry_deadlock(txn, node, entry) {
                    if entry.is_empty() {
                        map.remove(&t);
                    }
                    return Err(Error::DeadlockDetected);
                }
            }
            EntryTarget::Row(t, r) => {
                let shard = &self.row_shards[row_shard_index(t, r, self.row_shards.len())];
                let mut map = shard.lock();
                let Some(entry) = map.get_mut(&(t, r)) else {
                    return Ok(());
                };
                if self.check_entry_deadlock(txn, node, entry) {
                    if entry.is_empty() {
                        map.remove(&(t, r));
                    }
                    return Err(Error::DeadlockDetected);
                }
            }
        }
        Ok(())
    }

    /// Helper invoked while holding a single shard lock: registers `txn`'s current blockers in
    /// `wait_graph` and cancels `node` atomically if a cycle is detected. Returns `true` on cycle.
    fn check_entry_deadlock<M: LockModeOps>(
        &self,
        txn: TxnId,
        node: &Arc<WaiterNode>,
        entry: &mut LockEntry<M>,
    ) -> bool {
        let Some(blockers) = entry.collect_waiter_blockers(node) else {
            return false;
        };
        let is_cycle = {
            let mut wg = self.wait_graph.lock();
            wg.edges.insert(txn, blockers);
            node.in_wait_graph.store(true, Ordering::Release);
            if has_cycle_to(&wg.edges, txn) {
                wg.edges.remove(&txn);
                node.in_wait_graph.store(false, Ordering::Release);
                true
            } else {
                false
            }
        };
        if !is_cycle {
            return false;
        }
        if let Some(pos) = entry
            .waiters
            .iter()
            .position(|w| Arc::ptr_eq(&w.node, node))
        {
            entry.waiters.remove(pos);
        }
        entry.grant_ready(&self.wait_graph);
        true
    }

    fn cancel_row_waiter(
        &self,
        table: CommittedTableId,
        row: RowId,
        txn: TxnId,
        node: &Arc<WaiterNode>,
        prev_mode: Option<LockMode>,
    ) {
        let shard = &self.row_shards[row_shard_index(table, row, self.row_shards.len())];
        let mut map = shard.lock();
        if let Some(entry) = map.get_mut(&(table, row)) {
            entry.cancel_waiter(txn, node, prev_mode, &self.wait_graph);
            if entry.is_empty() {
                map.remove(&(table, row));
            }
        }
    }

    fn cancel_table_waiter(
        &self,
        table: CommittedTableId,
        txn: TxnId,
        node: &Arc<WaiterNode>,
        prev_mode: Option<TableLockMode>,
    ) {
        let shard = &self.table_shards[table_shard_index(table, self.table_shards.len())];
        let mut map = shard.lock();
        if let Some(entry) = map.get_mut(&table) {
            entry.cancel_waiter(txn, node, prev_mode, &self.wait_graph);
            if entry.is_empty() {
                map.remove(&table);
            }
        }
    }

    /// Blocks on `node` until granted, closed, cancelled, deadlocked (after `deadlock_timeout`
    /// on `clock`), or `deadline` passes on `clock`.
    #[allow(clippy::too_many_arguments)]
    fn wait_on_node(
        &self,
        txn: TxnId,
        target: EntryTarget,
        node: &Arc<WaiterNode>,
        table: CommittedTableId,
        deadline: Option<crate::MonoTime>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<()> {
        // Register a wake hook on the clock so `SimClock::advance` wakes this waiter immediately.
        let wake_node = Arc::clone(node);
        let clock_wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
            wake_node.notify();
        });
        clock.on_advance(std::sync::Arc::downgrade(&clock_wake));

        let mut deadlock_check_at = clock.now().saturating_add(self.deadlock_timeout);
        #[cfg(loom)]
        let mut checked_once = false;

        let mut guard = node.state.lock();
        loop {
            if guard.granted {
                return Ok(());
            }
            if guard.closed || self.closed.load(Ordering::Acquire) {
                return Err(Error::Closed);
            }
            stmt.check_cancel()?;

            let now = clock.now();
            if let Some(dl) = deadline
                && now >= dl
            {
                return Err(Error::LockNotAvailable { table: table.raw() });
            }

            // Lazy wait-graph registration & cycle check once `deadlock_timeout` has elapsed.
            #[cfg(loom)]
            let should_check = !checked_once && now >= deadlock_check_at;
            #[cfg(not(loom))]
            let should_check = now >= deadlock_check_at;
            if should_check {
                drop(guard);
                self.register_and_check_deadlock(txn, target, node)?;
                #[cfg(loom)]
                {
                    checked_once = true;
                }
                deadlock_check_at = clock
                    .now()
                    .saturating_add(self.deadlock_timeout.max(WAIT_POLL_SLICE));
                guard = node.state.lock();
                continue;
            }

            let mut slice = WAIT_POLL_SLICE;
            if let Some(dl) = deadline {
                slice = slice.min(dl.saturating_since(now));
            }
            #[cfg(not(loom))]
            {
                slice = slice.min(deadlock_check_at.saturating_since(now));
            }

            // `Clock::before_wait` may advance a `SimClock` synchronously and fire `clock_wake`
            // (`WaiterNode::notify`), which locks `node.state`; release `guard` across the call.
            drop(guard);
            let wait_slice = clock.before_wait(slice);
            guard = node.state.lock();
            if wait_slice.is_zero()
                || guard.granted
                || guard.closed
                || self.closed.load(Ordering::Acquire)
                || deadline.is_some_and(|dl| clock.now() >= dl)
            {
                continue;
            }
            #[cfg(loom)]
            {
                // Under Loom, block cleanly on `wait` (woken by `mark_granted`, `mark_closed`,
                // or `clock_wake`) instead of polling `wait_timeout`.
                guard = guard.wait(&node.cv);
            }
            #[cfg(not(loom))]
            {
                let (next_guard, _) = guard.wait_timeout(&node.cv, wait_slice);
                guard = next_guard;
            }
        }
    }
}

/// Iterative DFS checking whether `target` can reach itself via >= 1 directed edges in `adj`.
fn has_cycle_to(adj: &FxMap<TxnId, Vec<TxnId>>, target: TxnId) -> bool {
    let Some(starts) = adj.get(&target) else {
        return false;
    };
    let mut visited: FxSet<TxnId> = FxSet::new();
    let mut stack: Vec<TxnId> = starts.clone();
    while let Some(cur) = stack.pop() {
        if cur == target {
            return true;
        }
        if !visited.insert(cur) {
            continue;
        }
        if let Some(nexts) = adj.get(&cur) {
            for &n in nexts {
                if n == target {
                    return true;
                }
                if !visited.contains(&n) {
                    stack.push(n);
                }
            }
        }
    }
    false
}

/// Per-transaction row and table lock tracking (`ADR-0082`).
///
/// Allocated lazily only if the transaction acquires at least one lock, keeping read-only and
/// pure-insert transactions zero-cost.
#[derive(Debug)]
pub(crate) struct TxnLocks {
    txn: TxnId,
    lock_table: std::sync::Arc<RowLockTable>,
    /// Row locks held by this transaction: `(table, row) -> mode`.
    rows: FxMap<(CommittedTableId, RowId), LockMode>,
    /// Per-table list of row IDs locked by this transaction (for O(k) escalation cleanup).
    per_table: FxMap<CommittedTableId, Vec<RowId>>,
    /// Per-table histogram of held row locks indexed by `LockMode::index()` so escalation and
    /// rollback recompute the tightest required table intent in O(1).
    row_mode_counts: FxMap<CommittedTableId, [usize; 4]>,
    /// Table-level locks held by this transaction (intent or escalated).
    tables: FxMap<CommittedTableId, TableLockMode>,
    /// Memory reservations charged for row locks against statements' `SharedResources`,
    /// released on escalation or transaction end.
    reserved: Vec<(SharedResources, usize)>,
}

impl Drop for TxnLocks {
    fn drop(&mut self) {
        self.release_all_inner();
    }
}

impl TxnLocks {
    pub(crate) fn new(txn: TxnId, lock_table: std::sync::Arc<RowLockTable>) -> Self {
        Self {
            txn,
            lock_table,
            rows: FxMap::new(),
            per_table: FxMap::new(),
            row_mode_counts: FxMap::new(),
            tables: FxMap::new(),
            reserved: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.tables.is_empty()
    }

    pub(crate) fn table_mode(&self, table: CommittedTableId) -> Option<TableLockMode> {
        self.tables.get(&table).copied()
    }

    pub(crate) fn row_mode(&self, table: CommittedTableId, row: RowId) -> Option<LockMode> {
        self.rows.get(&(table, row)).copied()
    }

    pub(crate) fn table_row_count(&self, table: CommittedTableId) -> usize {
        self.per_table.get(&table).map_or(0, Vec::len)
    }

    /// Strongest individual row lock currently held by this transaction on `table`, if any.
    pub(crate) fn max_row_mode(&self, table: CommittedTableId) -> Option<LockMode> {
        let counts = self.row_mode_counts.get(&table)?;
        LockMode::ALL
            .iter()
            .rev()
            .find(|&&m| counts[m.index()] > 0)
            .copied()
    }

    pub(crate) fn record_row(
        &mut self,
        table: CommittedTableId,
        row: RowId,
        mode: LockMode,
        stmt: &SharedResources,
    ) -> Result<()> {
        let intent = TableLockMode::from_row_intent(mode);
        if let Some(prev) = self.rows.get_mut(&(table, row)) {
            let old = *prev;
            let new = old.max_mode(mode);
            *prev = new;
            if new != old {
                let counts = self.row_mode_counts.entry(table).or_insert([0; 4]);
                counts[old.index()] = counts[old.index()].saturating_sub(1);
                counts[new.index()] += 1;
            }
            self.tables
                .entry(table)
                .and_modify(|m| *m = m.join(intent))
                .or_insert(intent);
            return Ok(());
        }
        stmt.reserve(ROW_LOCK_ENTRY_BYTES)?;
        self.rows.insert((table, row), mode);
        self.per_table.entry(table).or_default().push(row);
        self.row_mode_counts.entry(table).or_insert([0; 4])[mode.index()] += 1;
        self.tables
            .entry(table)
            .and_modify(|m| *m = m.join(intent))
            .or_insert(intent);
        if let Some(last) = self.reserved.last_mut()
            && last.0.same_as(stmt)
        {
            last.1 = last.1.saturating_add(ROW_LOCK_ENTRY_BYTES);
        } else {
            self.reserved.push((stmt.clone(), ROW_LOCK_ENTRY_BYTES));
        }
        Ok(())
    }

    /// Reverts `(table, row)` in local tracking to `prev_mode` (`Some(m)` downgrades a rolled-back
    /// upgrade back to `m`; `None` removes a newly acquired row lock) and returns
    /// `Some(new_table_mode)` if the table's non-escalated intent lock in `RowLockTable` should
    /// be updated/released accordingly.
    pub(crate) fn restore_row(
        &mut self,
        table: CommittedTableId,
        row: RowId,
        prev_mode: Option<LockMode>,
    ) -> Option<Option<TableLockMode>> {
        let cur = *self.rows.get(&(table, row))?;
        if prev_mode == Some(cur) {
            return None;
        }
        if let Some(counts) = self.row_mode_counts.get_mut(&table) {
            counts[cur.index()] = counts[cur.index()].saturating_sub(1);
            if let Some(prev) = prev_mode {
                counts[prev.index()] += 1;
            } else if *counts == [0; 4] {
                self.row_mode_counts.remove(&table);
            }
        }
        match prev_mode {
            Some(prev) => {
                self.rows.insert((table, row), prev);
            }
            None => {
                self.rows.remove(&(table, row));
                if let Some(list) = self.per_table.get_mut(&table) {
                    if let Some(pos) = list.iter().rposition(|&r| r == row) {
                        list.swap_remove(pos);
                    }
                    if list.is_empty() {
                        self.per_table.remove(&table);
                    }
                }
                self.release_reserved_bytes(ROW_LOCK_ENTRY_BYTES);
            }
        }
        // Only adjust non-escalated intent locks; escalated table locks stay intact.
        let cur_table = self.tables.get(&table).copied();
        if let Some(tm) = cur_table
            && !tm.is_escalated()
        {
            let desired = self.max_row_mode(table).map(TableLockMode::from_row_intent);
            if desired != Some(tm) {
                match desired {
                    Some(m) => {
                        self.tables.insert(table, m);
                    }
                    None => {
                        self.tables.remove(&table);
                    }
                }
                return Some(desired);
            }
        }
        None
    }

    /// Updates local table lock tracking after reverting a failed/skipped escalated table acquire
    /// or upgrade back to `prev_table_mode`.
    pub(crate) fn restore_table_mode(
        &mut self,
        table: CommittedTableId,
        prev_table_mode: Option<TableLockMode>,
    ) {
        debug_assert_eq!(self.table_row_count(table), 0);
        match prev_table_mode {
            Some(m) => {
                self.tables.insert(table, m);
            }
            None => {
                self.tables.remove(&table);
            }
        }
    }

    /// Records an escalated table lock and returns the individual row IDs on `table` to release
    /// from the global lock table.
    pub(crate) fn record_table_escalation(
        &mut self,
        table: CommittedTableId,
        mode: TableLockMode,
    ) -> Vec<RowId> {
        debug_assert!(mode.is_escalated());
        self.tables
            .entry(table)
            .and_modify(|m| *m = m.join(mode))
            .or_insert(mode);
        self.row_mode_counts.remove(&table);
        let rows = self.per_table.remove(&table).unwrap_or_default();
        let freed_bytes = rows.len().saturating_mul(ROW_LOCK_ENTRY_BYTES);
        for &r in &rows {
            self.rows.remove(&(table, r));
        }
        if self.rows.is_empty() && self.rows.capacity() > 64 {
            self.rows.shrink_to(0);
        }
        self.release_reserved_bytes(freed_bytes);
        rows
    }

    fn release_reserved_bytes(&mut self, mut bytes: usize) {
        while bytes > 0 {
            let Some((stmt, held)) = self.reserved.last_mut() else {
                break;
            };
            let take = bytes.min(*held);
            stmt.release(take);
            *held -= take;
            bytes -= take;
            if *held == 0 {
                self.reserved.pop();
            }
        }
    }

    /// Releases all locks from `self.lock_table` and returns all memory reservations.
    fn release_all_inner(&mut self) {
        if !self.is_empty() {
            let mut rows: Vec<(CommittedTableId, RowId)> = self.rows.keys().copied().collect();
            rows.sort_unstable();
            let mut tables: Vec<CommittedTableId> = self.tables.keys().copied().collect();
            tables.sort_unstable();
            self.lock_table.release_all(self.txn, &rows, &tables);
            self.rows.clear();
            self.per_table.clear();
            self.row_mode_counts.clear();
            self.tables.clear();
        }
        for (stmt, bytes) in self.reserved.drain(..) {
            if bytes > 0 {
                stmt.release(bytes);
            }
        }
    }
}

#[cfg(all(test, loom))]
#[path = "lock_table_loom.rs"]
mod loom_tests;

#[cfg(all(test, not(loom)))]
mod lock_mode_ops_contract {
    use super::*;

    /// Parameterized algebraic contract for every [`LockModeOps`] lattice (`ADR-0082`, `ADR-0119`).
    fn verify_lock_mode_ops<M: LockModeOps>(all: &[M]) {
        assert!(!all.is_empty(), "mode set must be non-empty");
        for &a in all {
            // Reflexivity of `covers` and idempotence of `join`.
            assert!(a.covers(a), "{a:?} must cover itself");
            assert_eq!(a.join(a), a, "{a:?}.join({a:?}) must be idempotent");

            for &b in all {
                // Symmetry of `compatible`.
                assert_eq!(
                    a.compatible(b),
                    b.compatible(a),
                    "compatible must be symmetric for ({a:?}, {b:?})"
                );

                // Antisymmetry of `covers`.
                if a.covers(b) && b.covers(a) {
                    assert_eq!(a, b, "covers must be antisymmetric for ({a:?}, {b:?})");
                }

                // Commutativity of `join` and upper-bound property.
                let j = a.join(b);
                assert_eq!(j, b.join(a), "join must be commutative for ({a:?}, {b:?})");
                assert!(j.covers(a), "join({a:?}, {b:?}) = {j:?} must cover {a:?}");
                assert!(j.covers(b), "join({a:?}, {b:?}) = {j:?} must cover {b:?}");

                // Order-join coherence: `a.covers(b) <=> a.join(b) == a`.
                assert_eq!(
                    a.covers(b),
                    j == a,
                    "covers/join mismatch for ({a:?}, {b:?}): join = {j:?}"
                );

                for &c in all {
                    // Transitivity of `covers`.
                    if a.covers(b) && b.covers(c) {
                        assert!(
                            a.covers(c),
                            "covers must be transitive: {a:?} >= {b:?} >= {c:?}"
                        );
                    }

                    // Associativity of `join`.
                    assert_eq!(
                        a.join(b).join(c),
                        a.join(b.join(c)),
                        "join must be associative for ({a:?}, {b:?}, {c:?})"
                    );

                    // Minimality (least upper bound): any common upper bound `c` covers `a.join(b)`.
                    if c.covers(a) && c.covers(b) {
                        assert!(
                            c.covers(j),
                            "join({a:?}, {b:?}) = {j:?} must be <= common upper bound {c:?}"
                        );
                    }

                    // Anti-monotonicity of compatibility: stronger lock cannot be more compatible.
                    if a.covers(b) && a.compatible(c) {
                        assert!(
                            b.compatible(c),
                            "compatibility must be anti-monotone: {a:?} covers {b:?} and is compatible with {c:?}"
                        );
                    }
                }
            }
        }

        // Unique top (exclusive) element covering all modes and self-incompatible.
        let tops: Vec<M> = all
            .iter()
            .copied()
            .filter(|&top| all.iter().all(|&m| top.covers(m)))
            .collect();
        assert_eq!(tops.len(), 1, "expected unique top lock mode, got {tops:?}");
        assert!(
            !tops[0].compatible(tops[0]),
            "top lock mode {:?} must be self-incompatible",
            tops[0]
        );
    }

    #[test]
    fn row_lock_mode_satisfies_contract() {
        let all = LockMode::ALL;
        for (idx, &m) in all.iter().enumerate() {
            assert_eq!(m.index(), idx);
            match m {
                LockMode::KeyShare | LockMode::Share | LockMode::NoKeyUpdate | LockMode::Update => {
                }
            }
        }
        verify_lock_mode_ops(&all);
        // Spot-check the exact 4-mode PostgreSQL compatibility matrix.
        assert!(LockMode::KeyShare.compatible(LockMode::NoKeyUpdate));
        assert!(LockMode::NoKeyUpdate.compatible(LockMode::KeyShare));
        assert!(!LockMode::KeyShare.compatible(LockMode::Update));
        assert!(!LockMode::Share.compatible(LockMode::NoKeyUpdate));
        assert!(LockMode::Share.compatible(LockMode::Share));
        assert!(!LockMode::NoKeyUpdate.compatible(LockMode::NoKeyUpdate));
    }

    #[test]
    fn table_lock_mode_satisfies_contract() {
        let all = TableLockMode::ALL;
        for m in all {
            match m {
                TableLockMode::IntentKeyShare
                | TableLockMode::IntentShare
                | TableLockMode::IntentNoKeyUpdate
                | TableLockMode::IntentUpdate
                | TableLockMode::KeyShare
                | TableLockMode::Share
                | TableLockMode::NoKeyUpdate
                | TableLockMode::Update => {}
            }
        }
        verify_lock_mode_ops(&all);

        // Multi-granularity coherence between 8 table lock modes and 4 row lock modes (`ADR-0082`).
        let row_modes = LockMode::ALL;
        for &tm in &all {
            for &rm in &row_modes {
                if tm.covers_row(rm) {
                    assert!(
                        tm.is_escalated(),
                        "only escalated table locks may cover row locks: {tm:?}"
                    );
                    for &stronger in &all {
                        if stronger.covers(tm) {
                            assert!(
                                stronger.covers_row(rm),
                                "{stronger:?} covers {tm:?} so must also cover row {rm:?}"
                            );
                        }
                    }
                    for &other_rm in &row_modes {
                        let intent = TableLockMode::from_row_intent(other_rm);
                        if tm.compatible(intent) {
                            assert!(
                                rm.compatible(other_rm),
                                "table {tm:?} compatible with {intent:?} must imply covered row {rm:?} compatible with {other_rm:?}"
                            );
                        }
                    }
                }
            }
            if tm.is_escalated() {
                let equiv_row = tm.row_mode();
                assert_eq!(TableLockMode::escalated_from_row(equiv_row), tm);
                for &other_rm in &row_modes {
                    let intent = TableLockMode::from_row_intent(other_rm);
                    let other_esc = TableLockMode::escalated_from_row(other_rm);
                    assert_eq!(
                        tm.compatible(intent),
                        equiv_row.compatible(other_rm),
                        "escalated {tm:?} vs intent {intent:?} must match {equiv_row:?} vs {other_rm:?}"
                    );
                    assert_eq!(
                        tm.compatible(other_esc),
                        equiv_row.compatible(other_rm),
                        "escalated {tm:?} vs escalated {other_esc:?} must match {equiv_row:?} vs {other_rm:?}"
                    );
                }
            } else {
                // Every pair of non-escalated intent locks is mutually compatible.
                for &other_tm in &all {
                    if !other_tm.is_escalated() {
                        assert!(
                            tm.compatible(other_tm),
                            "intent locks {tm:?} and {other_tm:?} must be compatible"
                        );
                    }
                }
            }
        }
        // Escalated KeyShare stays compatible with IntentNoKeyUpdate and escalated NoKeyUpdate.
        assert!(TableLockMode::KeyShare.compatible(TableLockMode::IntentNoKeyUpdate));
        assert!(TableLockMode::KeyShare.compatible(TableLockMode::NoKeyUpdate));
        assert!(!TableLockMode::KeyShare.compatible(TableLockMode::IntentUpdate));
        assert!(!TableLockMode::Share.compatible(TableLockMode::IntentNoKeyUpdate));
    }

    #[test]
    fn row_lock_table_ascending_shard_and_wait_graph_order_succeeds() {
        let lt = RowLockTable::with_shards(4, 4);
        let t0 = lt.table_shards[0].lock();
        let t2 = lt.table_shards[2].lock();
        let r1 = lt.row_shards[1].lock();
        let r3 = lt.row_shards[3].lock();
        let wg = lt.wait_graph.lock();
        drop((wg, r3, r1, t2, t0));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "taken while holding rank")]
    fn row_lock_table_wait_graph_before_shard_panics() {
        let lt = RowLockTable::with_shards(2, 2);
        let _wg = lt.wait_graph.lock();
        let _r0 = lt.row_shards[0].lock();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "taken out of order")]
    fn row_lock_table_descending_shard_order_panics() {
        let lt = RowLockTable::with_shards(2, 2);
        let _r1 = lt.row_shards[1].lock();
        let _r0 = lt.row_shards[0].lock();
    }
}
