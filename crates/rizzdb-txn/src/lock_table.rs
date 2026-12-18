//! In-memory sharded row-lock table with FIFO waiters, wait-for deadlock detection,
//! `lock_timeout` on the [`Clock`] seam, and per-table escalation (`ADR-0082`).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::ctx::SharedResources;
use rizzdb_core::{Error, LockMode, LockWait, Result, RowId, TableId, TxnId};
use rizzdb_sync::sync::{AtomicBool, AtomicU64, EngineCondvar, EngineMutex, Ordering, engine_lock};

use crate::Clock;

/// Number of row-lock shards (power of two).
const SHARDS: usize = 64;

/// Approximate memory charged to the transaction's memory account per held row lock (`ADR-0082`).
pub(crate) const ROW_LOCK_ENTRY_BYTES: usize = 64;

/// Polling slice while waiting for a lock so cancellation and `statement_timeout` are observed
/// promptly without busy-spinning.
const WAIT_POLL_SLICE: Duration = Duration::from_millis(10);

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

#[derive(Debug)]
struct WaiterState {
    granted: bool,
    closed: bool,
}

#[derive(Debug)]
struct WaiterNode {
    state: EngineMutex<WaiterState>,
    cv: EngineCondvar,
}

impl WaiterNode {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: EngineMutex::new(WaiterState {
                granted: false,
                closed: false,
            }),
            cv: EngineCondvar::new(),
        })
    }

    fn mark_granted(&self) {
        let mut s = engine_lock(&self.state);
        s.granted = true;
        self.cv.notify_one();
    }

    fn mark_closed(&self) {
        let mut s = engine_lock(&self.state);
        s.closed = true;
        self.cv.notify_one();
    }

    fn notify(&self) {
        let _g = engine_lock(&self.state);
        self.cv.notify_one();
    }
}

#[derive(Debug)]
struct Waiter {
    txn: TxnId,
    mode: LockMode,
    /// `true` when `txn` already holds `Shared` on this entry and is upgrading to `Exclusive`.
    upgrade: bool,
    /// `true` for a row-level requester waiting behind a table-level lock on the same table
    /// (woken without being added to `table_locks` holders so it retries its row lock).
    row_waiter: bool,
    node: Arc<WaiterNode>,
}

#[derive(Debug, Default)]
struct LockEntry {
    holders: HashMap<TxnId, LockMode>,
    waiters: VecDeque<Waiter>,
}

impl LockEntry {
    fn is_empty(&self) -> bool {
        self.holders.is_empty() && self.waiters.is_empty()
    }

    /// Whether `txn` requesting `mode` conflicts with any OTHER holder on this entry.
    fn conflicts_with_holders(&self, txn: TxnId, mode: LockMode) -> bool {
        self.holders
            .iter()
            .any(|(&h, &m)| h != txn && !m.compatible(mode))
    }

    /// Whether `txn` requesting `mode` must wait behind an existing queued waiter (FIFO).
    /// An existing holder upgrading does not queue behind non-upgrade waiters, and a `Shared`
    /// requester queues behind any waiting `Exclusive` (or upgrade) waiter to prevent starvation.
    fn blocked_by_waiters(&self, txn: TxnId, mode: LockMode) -> bool {
        if self.holders.contains_key(&txn) {
            return false;
        }
        match mode {
            LockMode::Exclusive => !self.waiters.is_empty(),
            LockMode::Shared => self
                .waiters
                .iter()
                .any(|w| w.mode == LockMode::Exclusive || w.upgrade),
        }
    }

    /// Collects all distinct transactions that `txn` would wait on (conflicting holders plus
    /// blocking waiters ahead in the queue).
    fn blockers(&self, txn: TxnId, mode: LockMode) -> Vec<TxnId> {
        let mut out = Vec::new();
        for (&h, &m) in &self.holders {
            if h != txn && !m.compatible(mode) && !out.contains(&h) {
                out.push(h);
            }
        }
        if !self.holders.contains_key(&txn) {
            for w in &self.waiters {
                if w.txn != txn
                    && (mode == LockMode::Exclusive || w.mode == LockMode::Exclusive || w.upgrade)
                    && !out.contains(&w.txn)
                {
                    out.push(w.txn);
                }
            }
        }
        out
    }

    /// Grants compatible waiters from the front of `self.waiters` (FIFO), returning the granted
    /// waiter transaction IDs and their wake nodes.
    fn grant_ready(&mut self, wait_graph: &WaitGraph) -> Vec<Arc<WaiterNode>> {
        let mut woken = Vec::new();
        // First check if an upgrade waiter can be granted (sole holder is that waiter).
        if self.holders.len() == 1
            && let Some(pos) = self
                .waiters
                .iter()
                .position(|w| w.upgrade && self.holders.contains_key(&w.txn))
        {
            let w = self.waiters.remove(pos).expect("position valid");
            self.holders.insert(w.txn, w.mode);
            wait_graph.clear_waiter(w.txn);
            w.node.mark_granted();
            woken.push(w.node);
            return woken;
        }

        while let Some(front) = self.waiters.front() {
            if front.upgrade {
                if !self.conflicts_with_holders(front.txn, front.mode) {
                    let w = self.waiters.pop_front().expect("front exists");
                    self.holders.insert(w.txn, w.mode);
                    wait_graph.clear_waiter(w.txn);
                    w.node.mark_granted();
                    woken.push(w.node);
                    // Exclusive upgrade granted: no further waiter can be compatible.
                    break;
                }
                break;
            }
            if self.conflicts_with_holders(front.txn, front.mode) {
                break;
            }
            let w = self.waiters.pop_front().expect("front exists");
            if !w.row_waiter {
                self.holders
                    .entry(w.txn)
                    .and_modify(|m| *m = m.max_mode(w.mode))
                    .or_insert(w.mode);
            }
            wait_graph.clear_waiter(w.txn);
            w.node.mark_granted();
            woken.push(w.node);
            if !w.row_waiter && w.mode == LockMode::Exclusive {
                break;
            }
        }
        woken
    }
}

/// Wait-for graph for immediate cycle detection (`ADR-0082`).
///
/// Lock rank: strictly below `table_locks` and `shards[0..SHARDS]`.
#[derive(Debug, Default)]
struct WaitGraph {
    edges: EngineMutex<HashMap<TxnId, Vec<TxnId>>>,
}

impl WaitGraph {
    /// Checks whether adding `waiter -> blockers` closes a cycle back to `waiter`.
    /// If acyclic, records the edges and returns `Ok(())`; otherwise returns
    /// `Err(Error::DeadlockDetected)` without modifying the graph.
    fn try_add_wait(&self, waiter: TxnId, blockers: Vec<TxnId>) -> Result<()> {
        let mut edges = engine_lock(&self.edges);
        if Self::reaches(&edges, &blockers, waiter) {
            return Err(Error::DeadlockDetected);
        }
        edges.insert(waiter, blockers);
        Ok(())
    }

    fn clear_waiter(&self, waiter: TxnId) {
        let mut edges = engine_lock(&self.edges);
        edges.remove(&waiter);
    }

    fn reaches(edges: &HashMap<TxnId, Vec<TxnId>>, starts: &[TxnId], target: TxnId) -> bool {
        let mut visited: HashSet<TxnId> = HashSet::new();
        let mut stack: Vec<TxnId> = starts.to_vec();
        while let Some(cur) = stack.pop() {
            if cur == target {
                return true;
            }
            if !visited.insert(cur) {
                continue;
            }
            if let Some(nexts) = edges.get(&cur) {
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
}

#[inline]
fn shard_index(table: TableId, row: RowId) -> usize {
    // Mix table and row bits (SplitMix64 finalizer).
    let mut x = ((table.get() as u64) << 32) ^ row.sequence;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x as usize) & (SHARDS - 1)
}

type ShardMap = HashMap<(TableId, RowId), LockEntry>;

/// Engine-wide sharded row-lock table (`ADR-0082`).
#[derive(Debug)]
pub(crate) struct RowLockTable {
    /// Number of currently active table-level lock entries (holders or waiters).
    /// When `0`, row-lock acquire/release skips `table_locks` with a single `Acquire` load.
    active_table_locks: AtomicU64,
    /// Table-level locks (created by escalation past `max_row_locks_per_transaction`).
    table_locks: EngineMutex<HashMap<TableId, LockEntry>>,
    /// Sharded row-level locks keyed by `(TableId, RowId)`.
    shards: Box<[EngineMutex<ShardMap>]>,
    /// Wait-for graph for immediate deadlock detection.
    wait_graph: WaitGraph,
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
        let mut shards = Vec::with_capacity(SHARDS);
        for _ in 0..SHARDS {
            shards.push(EngineMutex::new(HashMap::new()));
        }
        Self {
            active_table_locks: AtomicU64::new(0),
            table_locks: EngineMutex::new(HashMap::new()),
            shards: shards.into_boxed_slice(),
            wait_graph: WaitGraph::default(),
            closed: AtomicBool::new(false),
        }
    }

    /// Marks the lock table closed and wakes every blocked waiter so they fail with `Error::Closed`.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        {
            let tl = engine_lock(&self.table_locks);
            let mut keys: Vec<TableId> = tl.keys().copied().collect();
            keys.sort_unstable();
            for k in keys {
                if let Some(entry) = tl.get(&k) {
                    for w in &entry.waiters {
                        w.node.mark_closed();
                    }
                }
            }
        }
        for shard in self.shards.iter() {
            let map = engine_lock(shard);
            let mut keys: Vec<(TableId, RowId)> = map.keys().copied().collect();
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

    /// Acquires a row lock on `(table, row)` for `txn` in `mode`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn acquire_row(
        &self,
        txn: TxnId,
        table: TableId,
        row: RowId,
        mode: LockMode,
        wait: LockWait,
        timeout: Option<Duration>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<AcquireResult> {
        let deadline = timeout.map(|d| clock.now().saturating_add(d));
        let mut waited = false;

        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(Error::Closed);
            }
            stmt.check_cancel()?;

            // 1. If any table-level lock is active, check `table_locks[table]` first.
            if self.active_table_locks.load(Ordering::Acquire) > 0 {
                let table_wait_node: Option<Arc<WaiterNode>> = {
                    let mut tl = engine_lock(&self.table_locks);
                    if let Some(entry) = tl.get_mut(&table) {
                        if entry.holders.get(&txn).is_some_and(|&m| m >= mode) {
                            // Already hold table-level lock at >= mode.
                            return Ok(if waited {
                                AcquireResult::AfterWait
                            } else {
                                AcquireResult::Immediate
                            });
                        }
                        if entry.conflicts_with_holders(txn, mode)
                            || entry.blocked_by_waiters(txn, mode)
                        {
                            match wait {
                                LockWait::NoWait => {
                                    return Err(Error::LockNotAvailable { table });
                                }
                                LockWait::SkipLocked => {
                                    return Ok(AcquireResult::Skipped);
                                }
                                LockWait::Wait => {
                                    let blockers = entry.blockers(txn, mode);
                                    self.wait_graph.try_add_wait(txn, blockers)?;
                                    let node = WaiterNode::new();
                                    entry.waiters.push_back(Waiter {
                                        txn,
                                        mode,
                                        upgrade: false,
                                        row_waiter: true,
                                        node: Arc::clone(&node),
                                    });
                                    Some(node)
                                }
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some(node) = table_wait_node {
                    waited = true;
                    match self.wait_on_node(&node, table, deadline, stmt, clock) {
                        Ok(()) => {
                            // Re-check from the top (another table lock may have arrived or we can
                            // now acquire the row lock).
                            continue;
                        }
                        Err(e) => {
                            self.cancel_table_waiter(table, txn, &node);
                            return Err(e);
                        }
                    }
                }
            }

            // 2. Acquire the row lock in its shard.
            let shard = &self.shards[shard_index(table, row)];
            let row_wait_node: Option<Arc<WaiterNode>> = {
                let mut map = engine_lock(shard);
                let entry = map.entry((table, row)).or_default();
                let existing = entry.holders.get(&txn).copied();
                if let Some(held) = existing
                    && held >= mode
                {
                    return Ok(if waited {
                        AcquireResult::AfterWait
                    } else {
                        AcquireResult::Immediate
                    });
                }

                let conflict =
                    entry.conflicts_with_holders(txn, mode) || entry.blocked_by_waiters(txn, mode);
                if !conflict {
                    entry.holders.insert(txn, mode);
                    return Ok(if waited {
                        AcquireResult::AfterWait
                    } else {
                        AcquireResult::Immediate
                    });
                }

                match wait {
                    LockWait::NoWait => return Err(Error::LockNotAvailable { table }),
                    LockWait::SkipLocked => return Ok(AcquireResult::Skipped),
                    LockWait::Wait => {
                        let blockers = entry.blockers(txn, mode);
                        self.wait_graph.try_add_wait(txn, blockers)?;
                        let node = WaiterNode::new();
                        let upgrade = existing.is_some();
                        let waiter = Waiter {
                            txn,
                            mode,
                            upgrade,
                            row_waiter: false,
                            node: Arc::clone(&node),
                        };
                        if upgrade {
                            entry.waiters.push_front(waiter);
                        } else {
                            entry.waiters.push_back(waiter);
                        }
                        Some(node)
                    }
                }
            };

            if let Some(node) = row_wait_node {
                match self.wait_on_node(&node, table, deadline, stmt, clock) {
                    Ok(()) => {
                        // Granted! The releaser already moved `txn` into `entry.holders`.
                        return Ok(AcquireResult::AfterWait);
                    }
                    Err(e) => {
                        // Remove waiter if not yet granted; if it WAS granted concurrently,
                        // release it cleanly before returning the timeout/cancel error.
                        self.cancel_row_waiter(table, row, txn, &node);
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Acquires a table-level lock on `table` in `mode` (used when escalating past
    /// `max_row_locks_per_transaction`, `ADR-0082`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn acquire_table(
        &self,
        txn: TxnId,
        table: TableId,
        mode: LockMode,
        wait: LockWait,
        timeout: Option<Duration>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<AcquireResult> {
        let deadline = timeout.map(|d| clock.now().saturating_add(d));
        let mut waited = false;

        // Ensure concurrent row-lock requests observe this table lock / waiter.
        self.active_table_locks.fetch_add(1, Ordering::AcqRel);
        let result = loop {
            if self.closed.load(Ordering::Acquire) {
                break Err(Error::Closed);
            }
            if let Err(e) = stmt.check_cancel() {
                break Err(e);
            }

            let wait_node: Option<Arc<WaiterNode>> = {
                let mut tl = engine_lock(&self.table_locks);
                let entry = tl.entry(table).or_default();
                let existing = entry.holders.get(&txn).copied();
                if let Some(held) = existing
                    && held >= mode
                {
                    break Ok(if waited {
                        AcquireResult::AfterWait
                    } else {
                        AcquireResult::Immediate
                    });
                }

                // Check conflicting table holders/waiters AND conflicting row holders across shards.
                let mut blockers = entry.blockers(txn, mode);
                let mut row_conflict = false;
                for shard in self.shards.iter() {
                    let map = engine_lock(shard);
                    for (&(t, _), row_entry) in map.iter() {
                        if t != table {
                            continue;
                        }
                        for (&h, &m) in &row_entry.holders {
                            if h != txn && !m.compatible(mode) {
                                row_conflict = true;
                                if !blockers.contains(&h) {
                                    blockers.push(h);
                                }
                            }
                        }
                    }
                }

                let table_conflict =
                    entry.conflicts_with_holders(txn, mode) || entry.blocked_by_waiters(txn, mode);
                if !table_conflict && !row_conflict {
                    entry.holders.insert(txn, mode);
                    break Ok(if waited {
                        AcquireResult::AfterWait
                    } else {
                        AcquireResult::Immediate
                    });
                }

                match wait {
                    LockWait::NoWait => break Err(Error::LockNotAvailable { table }),
                    LockWait::SkipLocked => break Ok(AcquireResult::Skipped),
                    LockWait::Wait => {
                        if let Err(e) = self.wait_graph.try_add_wait(txn, blockers) {
                            break Err(e);
                        }
                        let node = WaiterNode::new();
                        let upgrade = existing.is_some();
                        let waiter = Waiter {
                            txn,
                            mode,
                            upgrade,
                            // If blocked by row holders, wake as a retryable waiter when row
                            // holders release so we re-verify across shards.
                            row_waiter: row_conflict,
                            node: Arc::clone(&node),
                        };
                        if upgrade {
                            entry.waiters.push_front(waiter);
                        } else {
                            entry.waiters.push_back(waiter);
                        }
                        Some(node)
                    }
                }
            };

            if let Some(node) = wait_node {
                waited = true;
                match self.wait_on_node(&node, table, deadline, stmt, clock) {
                    Ok(()) => {
                        // Re-check whether we were granted into `holders` or woken to re-verify
                        // row holders.
                        let tl = engine_lock(&self.table_locks);
                        if tl
                            .get(&table)
                            .and_then(|e| e.holders.get(&txn))
                            .is_some_and(|&m| m >= mode)
                        {
                            break Ok(AcquireResult::AfterWait);
                        }
                        continue;
                    }
                    Err(e) => {
                        self.cancel_table_waiter(table, txn, &node);
                        break Err(e);
                    }
                }
            }
        };

        if !matches!(
            result,
            Ok(AcquireResult::Immediate | AcquireResult::AfterWait)
        ) {
            self.active_table_locks.fetch_sub(1, Ordering::AcqRel);
        }
        result
    }

    /// Releases a single row lock held by `txn` (used when `SKIP LOCKED` detects a newer version
    /// after acquiring a lock, or when releasing individual row locks after table escalation).
    pub(crate) fn release_row(&self, txn: TxnId, table: TableId, row: RowId) {
        {
            let shard = &self.shards[shard_index(table, row)];
            let mut map = engine_lock(shard);
            if let Some(entry) = map.get_mut(&(table, row)) {
                entry.holders.remove(&txn);
                entry.grant_ready(&self.wait_graph);
                if entry.is_empty() {
                    map.remove(&(table, row));
                }
            }
        }
        if self.active_table_locks.load(Ordering::Acquire) > 0 {
            self.wake_table_row_waiters(table);
        }
    }

    /// Releases all row locks on `table` held by `txn` (used right after `txn` escalates to a
    /// table-level lock on `table`).
    pub(crate) fn release_rows(&self, txn: TxnId, table: TableId, rows: &[RowId]) {
        for &row in rows {
            let shard = &self.shards[shard_index(table, row)];
            let mut map = engine_lock(shard);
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
        if self.active_table_locks.load(Ordering::Acquire) > 0 {
            self.wake_table_row_waiters(table);
        }
    }

    /// Releases all row locks and table locks held by `txn` at transaction end (after publish or
    /// rollback; `ADR-0082`).
    pub(crate) fn release_all(&self, txn: TxnId, rows: &[(TableId, RowId)], tables: &[TableId]) {
        self.wait_graph.clear_waiter(txn);

        let mut touched_tables: BTreeSet<TableId> = BTreeSet::new();
        for &(table, row) in rows {
            let shard = &self.shards[shard_index(table, row)];
            let mut map = engine_lock(shard);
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
            if self.active_table_locks.load(Ordering::Acquire) > 0 {
                touched_tables.insert(table);
            }
        }

        if !tables.is_empty() {
            let mut tl = engine_lock(&self.table_locks);
            for &table in tables {
                if let Some(entry) = tl.get_mut(&table) {
                    if entry.holders.remove(&txn).is_some() {
                        self.active_table_locks.fetch_sub(1, Ordering::AcqRel);
                    }
                    entry.grant_ready(&self.wait_graph);
                    if entry.is_empty() {
                        tl.remove(&table);
                    }
                }
            }
        }

        for table in touched_tables {
            self.wake_table_row_waiters(table);
        }
    }

    fn wake_table_row_waiters(&self, table: TableId) {
        let mut tl = engine_lock(&self.table_locks);
        if let Some(entry) = tl.get_mut(&table) {
            // Wake any table-escalation waiter that was blocked on row holders so it can re-check.
            let mut i = 0;
            while i < entry.waiters.len() {
                if entry.waiters[i].row_waiter {
                    let w = entry.waiters.remove(i).expect("index valid");
                    self.wait_graph.clear_waiter(w.txn);
                    w.node.mark_granted();
                } else {
                    i += 1;
                }
            }
            if entry.is_empty() {
                tl.remove(&table);
            }
        }
    }

    fn cancel_row_waiter(&self, table: TableId, row: RowId, txn: TxnId, node: &Arc<WaiterNode>) {
        let shard = &self.shards[shard_index(table, row)];
        let mut map = engine_lock(shard);
        self.wait_graph.clear_waiter(txn);
        if let Some(entry) = map.get_mut(&(table, row)) {
            let was_queued = if let Some(pos) = entry
                .waiters
                .iter()
                .position(|w| Arc::ptr_eq(&w.node, node))
            {
                entry.waiters.remove(pos);
                true
            } else {
                false
            };
            if !was_queued {
                // Concurrently granted just as we timed out / cancelled: release the lock we got.
                // (If it was an upgrade, downgrade back to Shared? Only if it was an upgrade;
                // for simplicity, if caller fails the statement, the transaction either aborts or
                // releases on rollback — removing only if not previously held.)
                let granted = engine_lock(&node.state).granted;
                if granted {
                    entry.holders.remove(&txn);
                }
            }
            entry.grant_ready(&self.wait_graph);
            if entry.is_empty() {
                map.remove(&(table, row));
            }
        }
    }

    fn cancel_table_waiter(&self, table: TableId, txn: TxnId, node: &Arc<WaiterNode>) {
        let mut tl = engine_lock(&self.table_locks);
        self.wait_graph.clear_waiter(txn);
        if let Some(entry) = tl.get_mut(&table) {
            let was_queued = if let Some(pos) = entry
                .waiters
                .iter()
                .position(|w| Arc::ptr_eq(&w.node, node))
            {
                entry.waiters.remove(pos);
                true
            } else {
                false
            };
            if !was_queued && engine_lock(&node.state).granted {
                entry.holders.remove(&txn);
            }
            entry.grant_ready(&self.wait_graph);
            if entry.is_empty() {
                tl.remove(&table);
            }
        }
    }

    /// Blocks on `node` until granted, closed, cancelled, or `deadline` passes on `clock`.
    fn wait_on_node(
        &self,
        node: &Arc<WaiterNode>,
        table: TableId,
        deadline: Option<crate::MonoTime>,
        stmt: &SharedResources,
        clock: &dyn Clock,
    ) -> Result<()> {
        // Register a wake hook on the clock so `SimClock::advance` wakes this waiter immediately.
        let wake_node = Arc::clone(node);
        let clock_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_node.notify();
        });
        clock.on_advance(Arc::downgrade(&clock_wake));

        let mut guard = engine_lock(&node.state);
        loop {
            if guard.granted {
                return Ok(());
            }
            if guard.closed || self.closed.load(Ordering::Acquire) {
                return Err(Error::Closed);
            }
            stmt.check_cancel()?;
            let slice = if let Some(dl) = deadline {
                let now = clock.now();
                if now >= dl {
                    return Err(Error::LockNotAvailable { table });
                }
                dl.saturating_since(now).min(WAIT_POLL_SLICE)
            } else {
                WAIT_POLL_SLICE
            };
            // `Clock::before_wait` may advance a `SimClock` synchronously and fire `clock_wake`
            // (`WaiterNode::notify`), which locks `node.state`; release `guard` across the call.
            drop(guard);
            let wait_slice = clock.before_wait(slice);
            guard = engine_lock(&node.state);
            if wait_slice.is_zero()
                || guard.granted
                || guard.closed
                || self.closed.load(Ordering::Acquire)
                || deadline.is_some_and(|dl| clock.now() >= dl)
            {
                continue;
            }
            let (next_guard, _) = node
                .cv
                .wait_timeout(guard, wait_slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

/// Per-transaction row and table lock tracking (`ADR-0082`).
///
/// Allocated lazily only if the transaction acquires at least one lock, keeping read-only and
/// pure-insert transactions zero-cost.
#[derive(Debug)]
pub(crate) struct TxnLocks {
    txn: TxnId,
    lock_table: Arc<RowLockTable>,
    /// Row locks held by this transaction: `(table, row) -> mode`.
    rows: HashMap<(TableId, RowId), LockMode>,
    /// Per-table list of row IDs locked by this transaction (for O(k) escalation cleanup).
    per_table: HashMap<TableId, Vec<RowId>>,
    /// Escalated table-level locks held by this transaction.
    tables: HashMap<TableId, LockMode>,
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
    pub(crate) fn new(txn: TxnId, lock_table: Arc<RowLockTable>) -> Self {
        Self {
            txn,
            lock_table,
            rows: HashMap::new(),
            per_table: HashMap::new(),
            tables: HashMap::new(),
            reserved: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.tables.is_empty()
    }

    pub(crate) fn table_mode(&self, table: TableId) -> Option<LockMode> {
        self.tables.get(&table).copied()
    }

    pub(crate) fn row_mode(&self, table: TableId, row: RowId) -> Option<LockMode> {
        self.rows.get(&(table, row)).copied()
    }

    pub(crate) fn table_row_count(&self, table: TableId) -> usize {
        self.per_table.get(&table).map_or(0, Vec::len)
    }

    pub(crate) fn record_row(
        &mut self,
        table: TableId,
        row: RowId,
        mode: LockMode,
        stmt: &SharedResources,
    ) -> Result<()> {
        if let Some(prev) = self.rows.get_mut(&(table, row)) {
            *prev = prev.max_mode(mode);
            return Ok(());
        }
        stmt.reserve(ROW_LOCK_ENTRY_BYTES)?;
        self.rows.insert((table, row), mode);
        self.per_table.entry(table).or_default().push(row);
        if let Some(last) = self.reserved.last_mut()
            && last.0.same_as(stmt)
        {
            last.1 = last.1.saturating_add(ROW_LOCK_ENTRY_BYTES);
        } else {
            self.reserved.push((stmt.clone(), ROW_LOCK_ENTRY_BYTES));
        }
        Ok(())
    }

    pub(crate) fn remove_row(&mut self, table: TableId, row: RowId) {
        if self.rows.remove(&(table, row)).is_some() {
            if let Some(list) = self.per_table.get_mut(&table)
                && let Some(pos) = list.iter().rposition(|&r| r == row)
            {
                list.swap_remove(pos);
            }
            if let Some(last) = self.reserved.last_mut()
                && last.1 >= ROW_LOCK_ENTRY_BYTES
            {
                last.0.release(ROW_LOCK_ENTRY_BYTES);
                last.1 -= ROW_LOCK_ENTRY_BYTES;
            }
        }
    }

    /// Records an escalated table lock and returns the individual row IDs on `table` to release
    /// from the global lock table.
    pub(crate) fn record_table_escalation(&mut self, table: TableId, mode: LockMode) -> Vec<RowId> {
        self.tables
            .entry(table)
            .and_modify(|m| *m = m.max_mode(mode))
            .or_insert(mode);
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
            let mut rows: Vec<(TableId, RowId)> = self.rows.keys().copied().collect();
            rows.sort_unstable();
            let mut tables: Vec<TableId> = self.tables.keys().copied().collect();
            tables.sort_unstable();
            self.lock_table.release_all(self.txn, &rows, &tables);
            self.rows.clear();
            self.per_table.clear();
            self.tables.clear();
        }
        for (stmt, bytes) in self.reserved.drain(..) {
            if bytes > 0 {
                stmt.release(bytes);
            }
        }
    }
}
