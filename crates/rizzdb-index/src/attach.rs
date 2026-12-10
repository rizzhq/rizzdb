//! The handover's attach (ADR-0016 amendment 7): the catch-up of a private writer from the
//! commit stream, and the attach under the commit section that applies the queued records,
//! publishes the root and inserts the writer into the synchronous set. The engine's handover
//! state machine calls them.

use std::sync::atomic::Ordering as StdOrdering;

use rizzdb_core::Timestamp;
use rizzdb_log::Record;

use crate::sync_rep::{SyncReps, SyncStats, SyncWriter};
use rizzdb_base::locks::LockStats;
use rizzdb_base::stream::Subscription;

/// Fallible form of [`catch_up`]: applies `records` (the next ones after `applied`, in commit
/// order) to a private writer and advances `applied`, returning `Err` if a representation limit
/// (such as `max_index_codes`) is reached.
pub fn try_catch_up(
    writer: &mut dyn SyncWriter,
    applied: &mut Timestamp,
    records: &[std::sync::Arc<rizzdb_base::stream::Published>],
) -> rizzdb_core::Result<()> {
    for record in records {
        let ts = record.commit_ts();
        assert_eq!(
            ts,
            applied.next(),
            "commit stream gap for {:?}",
            writer.rep()
        );
        if writer.touches(record) {
            writer.try_apply_private(&record.record, &record.images)?;
        }
        *applied = ts;
    }
    Ok(())
}

/// Applies `records` (the next ones after `applied`, in commit order) to a private writer and
/// advances `applied`: the handover's catch-up and attach tail. May unwind.
pub fn catch_up(
    writer: &mut dyn SyncWriter,
    applied: &mut Timestamp,
    records: &[std::sync::Arc<rizzdb_base::stream::Published>],
) {
    try_catch_up(writer, applied, records)
        .unwrap_or_else(|e| panic!("private catch_up failed: {e}"));
}

/// The forced (last) attach applies at most this many times N mutations; more restarts the
/// handover (code review of item 8, finding 1).
const FORCED_ATTACH_FACTOR: usize = 4;

/// The outcome of [`try_attach`].
pub enum Attach {
    /// Attached: the writer is in the commit section.
    Attached,
    /// More than N records, or more than `FORCED_ATTACH_FACTOR × N` mutations, are queued:
    /// catch up outside the section and try again.
    Retry(Box<dyn SyncWriter>, Timestamp),
    /// The last attempt found more than `FORCED_ATTACH_FACTOR × N` mutations queued: start
    /// over after a backoff.
    Overflow,
    /// The epoch changed (rebuild request) or the subscription overflowed: start over.
    Aborted,
    /// The attach tail panicked or hit a representation limit: a failed attempt.
    Failed,
    /// The attach itself panicked (after the tail): the representation was disconnected
    /// (empty root, `rebuilds += 1`), so no root it may have published claims coverage.
    Disconnected,
}

/// Step 5 of the handover, under the commit section (`sync` and `subscriptions` are the
/// section's): if `epoch` is current, at most `bound` records (or all queued records when
/// `last_attempt` is true) and at most `FORCED_ATTACH_FACTOR × bound` mutations are queued,
/// applies them (more than `bound`, N, records only on the handover's last attempt: counted as
/// a forced attach; above the mutation cap a non-final attempt returns [`Attach::Retry`], the
/// last one [`Attach::Overflow`]),
/// publishes the root, stores `Attached`, then `applied` (= `visible`), cancels the
/// subscription and inserts the writer. Removes and cancels `sub` unless it returns
/// [`Attach::Retry`].
#[allow(clippy::too_many_arguments)]
pub fn try_attach(
    sync: &mut SyncReps,
    subscriptions: &mut Vec<std::sync::Arc<Subscription>>,
    mut writer: Box<dyn SyncWriter>,
    mut applied: Timestamp,
    sub: &std::sync::Arc<Subscription>,
    visible: Timestamp,
    epoch: u64,
    bound: usize,
    last_attempt: bool,
    locks: &LockStats,
    stats: &SyncStats,
) -> Attach {
    let current = writer.control().epoch() == epoch;
    if !current || sub.disconnected() {
        drop_subscription(subscriptions, sub);
        sync.retired.push(writer);
        return Attach::Aborted;
    }
    let max = if last_attempt { usize::MAX } else { bound };
    if sub.len() > max {
        return Attach::Retry(writer, applied);
    }
    // The mutation cap holds on every attempt, also with at most N records queued: a non-final
    // attempt catches up outside the section.
    let cap = u64::try_from(bound.saturating_mul(FORCED_ATTACH_FACTOR)).unwrap_or(u64::MAX);
    if sub.queued_mutations() > cap {
        if !last_attempt {
            return Attach::Retry(writer, applied);
        }
        sync.retired.push(writer);
        return Attach::Overflow; // the caller cancels `sub` and restarts after a backoff
    }
    let records = sub.take(max);
    let stats_bound = bound;
    drop_subscription(subscriptions, sub);
    let tail = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        try_catch_up(&mut *writer, &mut applied, &records)
    }));
    if !matches!(tail, Ok(Ok(()))) {
        sync.retired.push(writer);
        return Attach::Failed;
    }
    let n = u64::try_from(records.len()).unwrap_or(u64::MAX);
    let mutations: usize = records
        .iter()
        .map(|r| match &r.record {
            Record::Commit(c) => c.mutations.len(),
            Record::Catalog(_) => 0,
        })
        .sum();
    let mutations = u64::try_from(mutations).unwrap_or(u64::MAX);
    if n > u64::try_from(stats_bound).unwrap_or(u64::MAX) {
        stats.forced_attaches.fetch_add(1, StdOrdering::Relaxed);
        stats
            .max_forced_attach_records
            .fetch_max(n, StdOrdering::Relaxed);
        stats
            .max_forced_attach_mutations
            .fetch_max(mutations, StdOrdering::Relaxed);
    } else {
        stats.max_attach_records.fetch_max(n, StdOrdering::Relaxed);
        stats
            .max_attach_mutations
            .fetch_max(mutations, StdOrdering::Relaxed);
    }
    // A panic here may come after the root was published: disconnect (code review of items
    // 1–5b, finding 4) instead of unwinding into the commit section, which would poison.
    let attached = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_eq!(applied, visible, "the attach tail reaches visible_ts");
        writer.attach(locks, &mut sync.retired, applied);
    }));
    if attached.is_err() {
        writer.disconnect(locks, &mut sync.retired);
        sync.retired.push(writer);
        stats.disconnects.fetch_add(1, StdOrdering::Relaxed);
        return Attach::Disconnected;
    }
    sync.insert(writer);
    stats.attaches.fetch_add(1, StdOrdering::Relaxed);
    Attach::Attached
}

/// Removes `sub` from the section's subscriptions and cancels it.
fn drop_subscription(
    subscriptions: &mut Vec<std::sync::Arc<Subscription>>,
    sub: &std::sync::Arc<Subscription>,
) {
    subscriptions.retain(|s| !std::sync::Arc::ptr_eq(s, sub));
    sub.cancel();
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use rizzdb_core::{CatalogVersion, RowId, TableId, TxnId};
    use rizzdb_log::{CommitRecord, MutationOp, RowMutation};

    use rizzdb_core::Timestamp;
    use rizzdb_log::Record;

    use super::{Attach, catch_up, try_attach};
    use crate::rep::{RepId, Root};
    use crate::sync_rep::{SyncReps, SyncStats, SyncWriter};
    use crate::testing::{Log, LogShared, LogWriter, shared};
    use rizzdb_base::locks::LockStats;
    use rizzdb_base::stream::Subscription;
    use rizzdb_base::sync::{Arc, AtomicU64, Mutex, Ordering, lock};

    const T: TableId = TableId::ZERO;

    fn rep() -> RepId {
        RepId::Index(rizzdb_core::IndexId::new(100))
    }

    /// Commit `ts` puts row `ts` with value `ts`.
    fn record(ts: u64) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(ts),
                op: MutationOp::Put(rizzdb_core::Row::new(vec![rizzdb_core::Value::Int64(
                    i64::try_from(ts).unwrap(),
                )])),
            }],
        })
    }

    /// The modelled commit section: synchronous writers and subscriptions.
    struct Section {
        sync: SyncReps,
        subscriptions: Vec<std::sync::Arc<Subscription>>,
    }

    /// A modelled engine: the commit section (a loom mutex), the authority (the committed
    /// timestamps) and `visible_ts`.
    struct Model {
        section: Mutex<Section>,
        authority: Mutex<Vec<u64>>,
        visible: AtomicU64,
    }

    impl Model {
        /// Txn::publish's order: authority, synchronous apply, subscriptions, `visible_ts`.
        fn commit(&self, ts: u64) {
            let mut section = lock(&self.section);
            let record = record(ts);
            lock(&self.authority).push(ts);
            let section = &mut *section;
            let images = vec![None; 1];
            section.sync.apply(
                &record,
                &images,
                &LockStats::default(),
                &SyncStats::default(),
            );
            rizzdb_base::stream::publish_to(&mut section.subscriptions, &record, &images);
            self.visible.store(ts, Ordering::Release);
        }
    }

    /// Builder ∥ two commits: the builder subscribes at `Tb`, builds from the authority at
    /// `Tb`, catches up outside the section and attaches (retrying while more than N = 1
    /// records are queued). Afterwards the representation equals the authority at `applied`
    /// and a reader at `visible_ts` is covered. Fails if the attach does not drain the queue
    /// under the mutex (checked by hand).
    #[test]
    fn loom_handover_attach_misses_no_commit() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let model = Arc::new(Model {
                section: Mutex::new(Section {
                    sync: SyncReps::new(None),
                    subscriptions: Vec::new(),
                }),
                authority: Mutex::new(vec![1]),
                visible: AtomicU64::new(1),
            });
            let m = model.clone();
            let committer = loom::thread::spawn(move || {
                m.commit(2);
                m.commit(3);
            });
            let shared = shared();
            let locks = LockStats::default();
            let stats = SyncStats::default();
            // 2. Subscribe at Tb under the section.
            let sub = std::sync::Arc::new(Subscription::new(8));
            let tb = {
                let mut section = lock(&model.section);
                section.subscriptions.push(sub.clone());
                Timestamp::new(model.visible.load(Ordering::Acquire))
            };
            // 3. Build from the authority at Tb.
            let mut writer = LogWriter::new(rep(), T, shared.clone(), tb);
            writer.base = std::sync::Arc::new(
                lock(&model.authority)
                    .iter()
                    .filter(|t| **t <= tb.get())
                    .map(|t| (*t, i64::try_from(*t).unwrap()))
                    .collect(),
            );
            let mut writer: Box<dyn SyncWriter> = Box::new(writer);
            let mut applied = tb;
            loop {
                // 4. Catch up outside the section.
                let records = sub.take(1);
                catch_up(&mut *writer, &mut applied, &records);
                // 5. Attach.
                let mut section = lock(&model.section);
                let visible = Timestamp::new(model.visible.load(Ordering::Acquire));
                let section = &mut *section;
                match try_attach(
                    &mut section.sync,
                    &mut section.subscriptions,
                    writer,
                    applied,
                    &sub,
                    visible,
                    0,
                    1,
                    false,
                    &locks,
                    &stats,
                ) {
                    Attach::Attached => break,
                    Attach::Retry(w, a) => (writer, applied) = (w, a),
                    Attach::Aborted | Attach::Failed | Attach::Disconnected | Attach::Overflow => {
                        unreachable!()
                    }
                }
            }
            assert!(
                stats
                    .max_attach_records
                    .load(std::sync::atomic::Ordering::Relaxed)
                    <= 1
            );
            let visible = Timestamp::new(model.visible.load(Ordering::Acquire));
            let root = shared
                .covered(&locks, visible)
                .expect("covered after Attached");
            let expected: Vec<(u64, i64)> = (1..=visible.get())
                .map(|t| (t, i64::try_from(t).unwrap()))
                .collect();
            assert_eq!(root.rows(visible), expected);
            drop(root);
            committer.join().unwrap();
            let root = shared
                .covered(&locks, Timestamp::new(3))
                .expect("synchronous after the attach");
            assert_eq!(
                root.rows(Timestamp::new(3)).len(),
                3,
                "no commit lost or doubled"
            );
        });
    }

    /// Writes a root holding commits `1..=last` (lower 0).
    fn live(last: u64) -> Arc<Root<Log>> {
        let mut w = LogWriter::new(rep(), T, shared(), Timestamp::ZERO);
        let mut applied = Timestamp::ZERO;
        let records: Vec<_> = (1..=last)
            .map(|t| {
                std::sync::Arc::new(rizzdb_base::stream::Published::without_patches(record(t)))
            })
            .collect();
        catch_up(&mut w, &mut applied, &records);
        Arc::new(Root::Live(Log {
            base: w.base.clone(),
            entries: std::sync::Arc::new(w.entries.clone()),
            lower: Timestamp::ZERO,
        }))
    }

    /// Checks one reader: an exact answer from one `Live` root, or `NotCovered`.
    fn read(shared: &LogShared, ts: u64) {
        let ts = Timestamp::new(ts);
        if let Ok(root) = shared.covered(&LockStats::default(), ts) {
            let expected: Vec<(u64, i64)> = (1..=ts.get())
                .map(|t| (t, i64::try_from(t).unwrap()))
                .collect();
            assert_eq!(root.rows(ts), expected, "inexact answer at {ts}");
        }
    }

    /// The root rebuilt at `Tb = 2` after commit 3 was caught up: the rows at 2 as its base,
    /// lower 2. Asked at 1 it would answer the rows at 2, which differ from the old root.
    fn rebuilt() -> Arc<Root<Log>> {
        let mut w = LogWriter::new(rep(), T, shared(), Timestamp::new(2));
        w.base = std::sync::Arc::new([(1, 1), (2, 2)].into_iter().collect());
        let mut applied = Timestamp::new(2);
        catch_up(
            &mut w,
            &mut applied,
            &[std::sync::Arc::new(
                rizzdb_base::stream::Published::without_patches(record(3)),
            )],
        );
        Arc::new(Root::Live(Log {
            base: w.base.clone(),
            entries: std::sync::Arc::new(w.entries.clone()),
            lower: Timestamp::new(2),
        }))
    }

    /// Disconnect (`Disconnected`, `Empty`) → rebuild request → commit 3 (without the
    /// representation) → re-attach of a root rebuilt at `Tb = 2` (lower 2, catching up commit
    /// 3) with the reused `applied` atomic, against readers (`visible_ts`, root, `lifecycle`)
    /// at 1, 2 and 3 at or below the `visible_ts` they loaded, before, between and after each
    /// store: every answer is exact from one `Live` root, or `NotCovered` (the rebuilt root
    /// would answer ts 1 wrongly if asked). Checked by hand: fails when `covered()` ignores the
    /// root's lower bound, or with `applied` stored before the root at attach once the disconnect
    /// and the reset leave the old root in place; with the empty root, the attach's store order
    /// alone cannot be observed (a reader pairing the new `applied` with an earlier root sees
    /// `Empty`).
    #[test]
    fn loom_reattach_never_mixes_roots() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let locks = LockStats::default();
            let shared = shared();
            let visible = Arc::new(AtomicU64::new(1));
            // Attached with commit 1.
            drop(shared.attach(&locks, live(1), Timestamp::new(1)));
            let (s, v) = (shared.clone(), visible.clone());
            let rebuilder = loom::thread::spawn(move || {
                let locks = LockStats::default();
                // Commit 2's apply fails: disconnect (in its publish step); `applied` stays 1.
                drop(s.disconnect(&locks));
                v.store(2, Ordering::Release);
                drop(s.reset(&locks)); // rebuild request
                // Commit 3, without the representation.
                v.store(3, Ordering::Release);
                // Rebuilt at 2; commit 3 caught up; re-attached at 3.
                drop(s.attach(&locks, rebuilt(), Timestamp::new(3)));
            });
            // A reader asks only at or below a `visible_ts` it loaded.
            for ts in [1, 3, 2, 1] {
                if ts <= visible.load(Ordering::Acquire) {
                    read(&shared, ts);
                }
            }
            rebuilder.join().unwrap();
            let root = shared.covered(&locks, Timestamp::new(3)).unwrap();
            assert_eq!(root.rows(Timestamp::new(3)).len(), 3);
            assert!(
                shared.covered(&locks, Timestamp::new(1)).is_err(),
                "below Tb"
            );
        });
    }
}
