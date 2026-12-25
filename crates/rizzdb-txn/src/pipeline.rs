//! The commit pipeline (ADR-0023): durability modes, the publish queue's
//! entries, the durability leader and the flat-combining wait loop.
//!
//! The engine's three watermarks (`EngineInner::{assigned_ts, durable_ts, visible_ts}`):
//!
//! - `assigned_ts`: the highest `commit_ts` handed out and appended to the WAL; written in the
//!   commit section only;
//! - `durable_ts`: every commit at or below it is synced (monotonic, `fetch_max`; frozen after
//!   a sync failure, which poisons);
//! - `visible_ts`: every commit at or below it is applied and published (in `commit_ts`
//!   order, by whoever holds the section).
//!
//! `visible_ts ≤ assigned_ts`, `durable_ts ≤ assigned_ts`, and a [`Durability::Sync`] commit
//! is published only once `durable_ts` covers it (invariant 2: an acknowledged `Sync` commit is
//! durable).
//!
//! The leader and the wait loop are generic over the sync point and the publish step, so the
//! loom models (`pipeline_loom`) drive this code with modelled ones.

use std::collections::VecDeque;

use rizzdb_log::Record;
use rizzdb_log::recovery::OwnedPrev;

use rizzdb_sync::locks::{LockClass, LockStats};
use rizzdb_sync::sync::{AtomicBool, AtomicU64, Condvar, Mutex, Ordering};

/// When `commit()` returns (ADR-0023 decision 4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Durability {
    /// `commit()` returns once the commit is durable and visible (the default; invariant 2).
    #[default]
    Sync,
    /// `commit()` returns once the commit is visible (read-your-writes holds), possibly before
    /// it is durable. A crash loses a suffix of the commit order that contains no acknowledged
    /// `Sync` commit; `Async` commits in it are lost, and readers may have seen them.
    /// `Engine::sync()` makes everything assigned durable.
    Async,
}

/// `lowest_pending_sync` when the queue holds no `Sync` commit.
pub(crate) const NO_PENDING_SYNC: u64 = u64::MAX;

/// Streaming payload carried by [`Pending`] for a chunked transaction (`ADR-0081`).
#[derive(Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct PendingChunked {
    pub commit_ts: rizzdb_core::Timestamp,
    pub txn_id: rizzdb_core::TxnId,
    pub catalog_version: rizzdb_core::CatalogVersion,
    pub spilled: Option<Box<crate::txn::spill::SpilledWriteSet>>,
    pub writes:
        std::collections::BTreeMap<(rizzdb_core::TableId, rizzdb_core::RowId), crate::txn::WriteOp>,
    pub indexes: rizzdb_index::ordered::TxnIndexes,
    pub defs: std::collections::BTreeMap<rizzdb_core::TableId, rizzdb_core::TableDef>,
    pub ordered_ixs:
        std::collections::BTreeMap<rizzdb_core::TableId, Vec<rizzdb_index::ordered::OrderedIx>>,
    pub wal_hold: Option<rizzdb_log::checkpoint::WalHold>,
}

/// A sequenced commit waiting in the publish queue (commit section state).
#[derive(Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct Pending {
    /// The record appended to the WAL.
    pub record: Record,
    /// Per mutation, the superseded version (the authorities' `Applied::prev`).
    pub prevs: Vec<Option<OwnedPrev>>,
    /// Per mutation, a patch's after-image (`Applied::row`), built in `prepare`,
    /// outside the section; `None` for a put or a delete (and every mutation of DDL).
    pub images: Vec<Option<rizzdb_core::Row>>,
    /// Per mutation, its ordered-index deltas (`Applied::index`; empty for DDL and
    /// for tables without ordered indexes).
    pub deltas: Vec<Vec<crate::authority::IndexDelta>>,
    /// Precomputed segmented bitmap index deltas prepared outside the commit lock.
    pub bitmap_deltas: crate::bitmap_segments::PreparedBitmapCommit,
    /// Precomputed segmented full-text index deltas prepared outside the commit lock.
    pub fts_deltas: crate::fts::PreparedFtsCommit,
    /// Precomputed segmented JSON path bitmap index deltas prepared outside the commit lock.
    pub jbm_deltas: crate::json_bitmap::PreparedJsonCommit,
    /// The tables the commit mutates, in `TableId` order (ADR-0024 decision 3;
    /// none for DDL): the publish step applies exactly these, without a catalog lookup.
    pub tables: Vec<std::sync::Arc<crate::Table>>,
    /// The transaction's durability.
    pub durability: Durability,
    /// `Some` for a chunked transaction (`ADR-0081`), `None` for a single-record commit.
    pub chunked: Option<Box<PendingChunked>>,
}

/// What the publish queue needs of an entry.
pub(crate) trait Queued {
    /// The entry's `commit_ts`.
    fn ts(&self) -> u64;
    /// The entry's durability.
    fn durability(&self) -> Durability;
}

impl Queued for Pending {
    fn ts(&self) -> u64 {
        self.record.commit_ts().get()
    }

    fn durability(&self) -> Durability {
        self.durability
    }
}

/// Pops the queue's head if it is publishable (decision 2.4): `Async`, or `Sync` and durable.
/// Called in the commit section, in a loop: publication is in `commit_ts` order and stops at
/// the first head that is not publishable.
pub(crate) fn next_publishable<Q: Queued>(
    queue: &mut VecDeque<Q>,
    durable: &AtomicU64,
) -> Option<Q> {
    let head = queue.front()?;
    if head.durability() == Durability::Sync && durable.load(Ordering::Acquire) < head.ts() {
        return None;
    }
    queue.pop_front()
}

/// Stores the queue's oldest `Sync` timestamp (or [`NO_PENDING_SYNC`]) in
/// `lowest_pending_sync`, which committers read outside the section (decision 2.3, review 2
/// finding 6). Called in the commit section after every push and publication.
pub(crate) fn refresh_pending_sync<Q: Queued>(
    queue: &VecDeque<Q>,
    lowest_pending_sync: &AtomicU64,
) {
    let lowest = queue
        .iter()
        .find(|q| q.durability() == Durability::Sync)
        .map_or(NO_PENDING_SYNC, Queued::ts);
    lowest_pending_sync.store(lowest, Ordering::Release);
}

/// The leader state (a [`LockClass::Durability`] leaf): the sync point the sequence step
/// published last, and whether a leader's sync is in progress.
#[derive(Debug)]
struct LeaderState<P> {
    syncing: bool,
    point: Option<P>,
}

/// The durability leader (decision 2.3): a leaf mutex (`LockClass::Durability`, taken with
/// nothing held, or under the commit section by the sequence step and drainers) and a condition
/// variable. No thread waits for another while holding it: the leader syncs with no lock held.
#[derive(Debug)]
pub(crate) struct DurabilityLeader<P> {
    state: Mutex<LeaderState<P>>,
    wake: Condvar,
}

/// Clears the in-progress flag and wakes every waiter when the leader's sync ends; if it unwinds
/// instead, also poisons (review 2 finding 5).
struct LeaderGuard<'a, P> {
    leader: &'a DurabilityLeader<P>,
    locks: &'a LockStats,
    poisoned: &'a AtomicBool,
    finished: bool,
}

impl<P> Drop for LeaderGuard<'_, P> {
    fn drop(&mut self) {
        if !self.finished {
            self.poisoned.store(true, Ordering::Release);
        }
        let mut state = self.locks.lock(&self.leader.state, LockClass::Durability);
        state.syncing = false;
        self.leader.wake.notify_all();
    }
}

impl<P: Clone> DurabilityLeader<P> {
    /// A leader with the sync point `point` (the WAL's at open).
    pub(crate) fn new(point: Option<P>) -> Self {
        Self {
            state: Mutex::new(LeaderState {
                syncing: false,
                point,
            }),
            wake: Condvar::new(),
        }
    }

    /// Publishes the WAL's sync point after an append (the sequence step and DDL, in the
    /// commit section). Must happen before `assigned_ts` (and `lowest_pending_sync`) cover the
    /// appended commit, so a waiter that read them finds a point that covers it.
    pub(crate) fn set_point(&self, locks: &LockStats, point: P) {
        locks.lock(&self.state, LockClass::Durability).point = Some(point);
    }

    /// Wakes every waiter (poisoning, a drainer's sync).
    pub(crate) fn wake_all(&self, locks: &LockStats) {
        let _state = locks.lock(&self.state, LockClass::Durability);
        self.wake.notify_all();
    }

    /// Returns once `durable ≥ target` or the engine is poisoned (ADR-0023 decision 2.3): the
    /// first caller that finds no sync in progress becomes the leader, reads the sync point,
    /// runs `sync` with no lock held (`Some(through)` on success, `None` on failure) and raises
    /// `durable` with `fetch_max` (or poisons on failure), then wakes the waiters; the others
    /// wait on the condition variable until the leader ends. A drop guard on leadership clears
    /// the flag, poisons and wakes all if the leader unwinds. `target` must be at most the
    /// published point's `through` (the point is published before the commit it covers is
    /// assigned).
    pub(crate) fn await_durable(
        &self,
        locks: &LockStats,
        durable: &AtomicU64,
        poisoned: &AtomicBool,
        target: u64,
        sync: impl Fn(&P) -> Option<u64>,
    ) {
        let mut state = locks.lock(&self.state, LockClass::Durability);
        loop {
            if durable.load(Ordering::Acquire) >= target || poisoned.load(Ordering::Acquire) {
                return;
            }
            if state.syncing {
                state = state.wait(&self.wake);
                continue;
            }
            let point = state
                .point
                .clone()
                .expect("engine bug: a commit was assigned before its sync point was published");
            state.syncing = true;
            drop(state);
            let mut guard = LeaderGuard {
                leader: self,
                locks,
                poisoned,
                finished: false,
            };
            match sync(&point) {
                Some(through) => {
                    debug_assert!(through >= target, "the sync point covers the target");
                    durable.fetch_max(through, Ordering::AcqRel);
                }
                None => poisoned.store(true, Ordering::Release),
            }
            guard.finished = true;
            drop(guard);
            state = locks.lock(&self.state, LockClass::Durability);
        }
    }
}

/// The watermarks and flags a committer's wait reads.
pub(crate) struct Watermarks<'a> {
    /// `visible_ts`.
    pub visible: &'a AtomicU64,
    /// `durable_ts`.
    pub durable: &'a AtomicU64,
    /// The queue's oldest `Sync` timestamp ([`refresh_pending_sync`]).
    pub lowest_pending_sync: &'a AtomicU64,
    /// The engine's poison flag.
    pub poisoned: &'a AtomicBool,
}

/// Step 3 of the commit (ADR-0023 decision 2.3 and 2.4): waits until `visible ≥ ts`. Each
/// iteration re-checks poison; if the queue's oldest `Sync` commit is not durable, it runs the
/// durability step ([`DurabilityLeader::await_durable`]); then `publish` takes the section and
/// publishes while the head is publishable (`false`: the section's mutex is poisoned). Returns
/// whether the commit became visible (`false`: poisoned before it did; the caller answers
/// `CommitOutcomeUnknown`, never `Poisoned`, since the record is in the WAL).
pub(crate) fn await_visible<P: Clone>(
    ts: u64,
    marks: &Watermarks<'_>,
    leader: &DurabilityLeader<P>,
    locks: &LockStats,
    sync: impl Fn(&P) -> Option<u64>,
    mut publish: impl FnMut() -> bool,
) -> bool {
    let visible = || marks.visible.load(Ordering::Acquire) >= ts;
    loop {
        if visible() {
            return true;
        }
        if marks.poisoned.load(Ordering::Acquire) {
            return visible();
        }
        // Only a `Sync` commit at or before this one blocks its publication: an `Async` commit
        // ahead of every pending `Sync` one publishes without waiting for a sync.
        let pending = marks.lowest_pending_sync.load(Ordering::Acquire);
        if pending <= ts && pending > marks.durable.load(Ordering::Acquire) {
            leader.await_durable(locks, marks.durable, marks.poisoned, pending, &sync);
            continue;
        }
        if !publish() {
            return visible();
        }
    }
}

#[cfg(all(test, loom))]
#[path = "pipeline_loom.rs"]
mod loom_tests;

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_sync::sync::lock;

    struct Entry(u64, Durability);

    impl Queued for Entry {
        fn ts(&self) -> u64 {
            self.0
        }
        fn durability(&self) -> Durability {
            self.1
        }
    }

    /// An `Async` commit queued ahead of a non-durable `Sync` one publishes without running
    /// the durability step (the sync here would panic); the `Sync` one behind it does run it.
    #[test]
    fn an_async_commit_ahead_of_a_sync_one_does_not_wait_for_its_sync() {
        let queue = Mutex::new(VecDeque::from([
            Entry(1, Durability::Async),
            Entry(2, Durability::Sync),
        ]));
        let (visible, durable) = (AtomicU64::new(0), AtomicU64::new(0));
        let lowest = AtomicU64::new(NO_PENDING_SYNC);
        refresh_pending_sync(&lock(&queue), &lowest);
        assert_eq!(lowest.load(Ordering::Acquire), 2);
        let poisoned = AtomicBool::new(false);
        let marks = Watermarks {
            visible: &visible,
            durable: &durable,
            lowest_pending_sync: &lowest,
            poisoned: &poisoned,
        };
        let leader = DurabilityLeader::new(Some(2u64));
        let locks = LockStats::default();
        let publish = || {
            let mut q = lock(&queue);
            while let Some(e) = next_publishable(&mut q, &durable) {
                visible.store(e.0, Ordering::Release);
            }
            refresh_pending_sync(&q, &lowest);
            true
        };
        let no_sync = |_: &u64| -> Option<u64> { panic!("the Async commit waited for a sync") };
        assert!(await_visible(1, &marks, &leader, &locks, no_sync, publish));
        assert_eq!(
            visible.load(Ordering::Acquire),
            1,
            "the Sync commit stays queued"
        );
        let synced = std::sync::atomic::AtomicUsize::new(0);
        let sync = |p: &u64| {
            synced.fetch_add(1, Ordering::Relaxed);
            Some(*p)
        };
        assert!(await_visible(2, &marks, &leader, &locks, sync, publish));
        assert_eq!(synced.load(Ordering::Relaxed), 1);
        assert_eq!(visible.load(Ordering::Acquire), 2);
    }
}
