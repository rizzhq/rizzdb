//! The lifecycle handover of synchronous representations (Phase 11 spec, "Lifecycle
//! handover"; ADR 0016 amendment 7).
//!
//! A new, recovered, disconnected or rebuild-requested representation is built privately from
//! a pinned snapshot at `Tb`, catches up from the commit stream outside the commit section, and
//! attaches under it once at most N records (`work_batch`) are queued: the attach applies them,
//! publishes the root, stores `Attached`, then `applied`, and inserts the writer into the
//! commit section, from where every commit applies synchronously. Failed attempts (a disconnect,
//! a panic in the build, its catch-up or its attach tail) back off `rebuild_backoff ×
//! 2^(k−1)` on the clock seam; after `max_rebuilds` consecutive failures the representation is
//! `Failed` until a rebuild request or a reopen.

use std::sync::atomic::Ordering as StdOrdering;

use nexdb_core::Timestamp;
use nexdb_log::Record;

use crate::EngineInner;
use crate::executor::Step;
use crate::repr::RepId;
use crate::synchronous::{SyncReps, SyncStats, SyncWriter};
use nexdb_base::locks::LockStats;
use nexdb_base::stream::Subscription;
use nexdb_index::rep::{HasLower, Lifecycle, RepControl, RepShared};

/// How a synchronous representation is built for the handover (Phase 11 spec, item 5b).
pub(crate) trait SyncBuild: Send + Sync {
    /// The representation.
    fn rep(&self) -> RepId;
    /// Its shared control state.
    fn control(&self) -> &RepControl;
    /// Builds a private writer from the authority at `tb` (the caller holds a maintenance pin
    /// at `tb`; outside every lock, reading in chunks); may unwind (a failed attempt).
    ///
    /// # Errors
    ///
    /// An authority read error (Phase 13b: `Io`, `StorageCorrupted`): a failed attempt,
    /// retried after the backoff like a panic; nothing is poisoned.
    fn build(&self, engine: &EngineInner, tb: Timestamp)
    -> nexdb_core::Result<Box<dyn SyncWriter>>;
    /// **Test hook:** runs before every attach attempt takes the commit section.
    fn before_attach(&self, _engine: &EngineInner) {}
}

/// Applies `records` (the next ones after `applied`, in commit order) to a private writer and
/// advances `applied`: the handover's catch-up and attach tail. May unwind.
pub fn catch_up(
    writer: &mut dyn SyncWriter,
    applied: &mut Timestamp,
    records: &[std::sync::Arc<nexdb_base::stream::Published>],
) {
    for record in records {
        let ts = record.commit_ts();
        assert_eq!(
            ts,
            applied.next(),
            "commit stream gap for {:?}",
            writer.rep()
        );
        if writer.touches(record) {
            writer.apply_private(&record.record, &record.images);
        }
        *applied = ts;
    }
}

/// Attach attempts of one handover attempt; the last applies the whole queue (code review of
/// items 6 and 7, finding 2).
const ATTACH_ATTEMPTS: u32 = 3;

/// Catch-up rounds of one attach attempt (a round applies what was queued when it started).
const CATCH_UP_ROUNDS: u32 = 8;

/// The forced (last) attach applies at most this many times N mutations; more restarts the
/// handover (code review of item 8, finding 1).
const FORCED_ATTACH_FACTOR: usize = 4;

/// The outcome of [`try_attach`].
pub enum Attach {
    /// Attached: the writer is in the commit section.
    Attached,
    /// More than N records are queued: catch up outside the section and try again.
    Retry(Box<dyn SyncWriter>, Timestamp),
    /// The last attempt found more than `FORCED_ATTACH_FACTOR × N` mutations queued: start
    /// over after a backoff.
    Overflow,
    /// The epoch changed (rebuild request) or the subscription overflowed: start over.
    Aborted,
    /// The attach tail panicked: a failed attempt.
    Failed,
    /// The attach itself panicked (after the tail): the representation was disconnected
    /// (empty root, `rebuilds += 1`), so no root it may have published claims coverage.
    Disconnected,
}

/// Step 5 of the handover, under the commit section (`sync` and `subscriptions` are the
/// section's): if `epoch` is current and at most `max` records are queued, applies them
/// (more than `bound`, N, only on a handover's last attempt: counted as a forced attach,
/// and refused with [`Attach::Overflow`] above `FORCED_ATTACH_FACTOR × bound` mutations),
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
    max: usize,
    bound: usize,
    locks: &LockStats,
    stats: &SyncStats,
) -> Attach {
    let current = writer.control().epoch() == epoch;
    if !current || sub.disconnected() {
        drop_subscription(subscriptions, sub);
        sync.retired.push(writer);
        return Attach::Aborted;
    }
    if sub.len() > max {
        return Attach::Retry(writer, applied);
    }
    let cap = u64::try_from(bound.saturating_mul(FORCED_ATTACH_FACTOR)).unwrap_or(u64::MAX);
    if sub.len() > bound && sub.queued_mutations() > cap {
        sync.retired.push(writer);
        return Attach::Overflow; // the caller cancels `sub` and restarts after a backoff
    }
    let records = sub.take(max);
    let stats_bound = bound;
    drop_subscription(subscriptions, sub);
    let tail = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        catch_up(&mut *writer, &mut applied, &records);
    }));
    if tail.is_err() {
        sync.retired.push(writer);
        return Attach::Failed;
    }
    let n = u64::try_from(records.len()).unwrap_or(u64::MAX);
    if n > u64::try_from(stats_bound).unwrap_or(u64::MAX) {
        stats.forced_attaches.fetch_add(1, StdOrdering::Relaxed);
        stats
            .max_forced_attach_records
            .fetch_max(n, StdOrdering::Relaxed);
        let mutations: usize = records
            .iter()
            .map(|r| match &r.record {
                Record::Commit(c) => c.mutations.len(),
                Record::Catalog(_) => 0,
            })
            .sum();
        stats.max_forced_attach_mutations.fetch_max(
            u64::try_from(mutations).unwrap_or(u64::MAX),
            StdOrdering::Relaxed,
        );
    } else {
        stats.max_attach_records.fetch_max(n, StdOrdering::Relaxed);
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

impl EngineInner {
    /// One handover step of a synchronous representation (its task; the caller holds its
    /// maintenance mutex). `Idle` while attached, failed, or backing off.
    pub(crate) fn handover_step(&self, build: &dyn SyncBuild) -> Step {
        let ctl = build.control();
        match ctl.lifecycle() {
            Lifecycle::Attached | Lifecycle::Failed => return Step::Idle,
            Lifecycle::Disconnected => {
                // The disconnect counted the failure; schedule the next attempt, unless a
                // rebuild request moved the lifecycle meanwhile (checked under the commit
                // section, where requests and disconnects run).
                let Some(_section) = self.commit_section() else {
                    return Step::Idle; // poisoned
                };
                if ctl.lifecycle() == Lifecycle::Disconnected {
                    self.schedule_retry(ctl);
                }
                return Step::Progress;
            }
            Lifecycle::Registered | Lifecycle::Building | Lifecycle::CatchingUp => {}
        }
        if self.clock().now() < ctl.retry_at() {
            return Step::Idle;
        }
        self.handover_attempt(build);
        Step::Progress
    }

    /// After a failure counted in `rebuilds`: `Failed` once `max_rebuilds` is reached, else
    /// the next attempt after `rebuild_backoff × 2^(k−1)` (lifecycle `Registered`).
    fn schedule_retry(&self, ctl: &RepControl) {
        let k = ctl.rebuilds();
        if k >= self.config.max_rebuilds {
            ctl.set_lifecycle(Lifecycle::Failed);
            self.sync_stats.failed.fetch_add(1, StdOrdering::Relaxed);
            return;
        }
        let backoff = self
            .config
            .rebuild_backoff
            .saturating_mul(1u32 << k.saturating_sub(1).min(20));
        let at = self.clock().now().saturating_add(backoff);
        ctl.retry_at
            .store(at.0, nexdb_base::sync::Ordering::Release);
        ctl.set_lifecycle(Lifecycle::Registered);
    }

    /// A failed attempt (build, catch-up or attach-tail panic) that began at `epoch`. If a
    /// rebuild request changed the epoch meanwhile, it is a restart instead: not counted, and
    /// the request's lifecycle stays (code review of items 1–5b, finding 2). Checked and
    /// stored under the commit section, where rebuild requests run.
    fn fail_attempt(&self, ctl: &RepControl, epoch: u64) {
        let Some(_section) = self.commit_section() else {
            return; // poisoned
        };
        if ctl.epoch() != epoch {
            self.sync_stats
                .build_restarts
                .fetch_add(1, StdOrdering::Relaxed);
            return;
        }
        ctl.rebuilds
            .fetch_add(1, nexdb_base::sync::Ordering::AcqRel);
        self.sync_stats
            .build_failures
            .fetch_add(1, StdOrdering::Relaxed);
        self.schedule_retry(ctl);
    }

    /// A restart from step 1 (overflow or epoch change); the lifecycle goes back to
    /// `Registered` unless a rebuild request already moved it (checked under the commit
    /// section).
    /// The last attach attempt found more than `FORCED_ATTACH_FACTOR × N` mutations queued:
    /// start over after `rebuild_backoff` (not a failed attempt: it does not count towards
    /// `Failed`), counted in `SyncStats::attach_overflows`.
    pub(crate) fn restart_after_overflow(&self, ctl: &RepControl, epoch: u64) {
        self.sync_stats
            .attach_overflows
            .fetch_add(1, StdOrdering::Relaxed);
        let Some(_section) = self.commit_section() else {
            return; // poisoned
        };
        if ctl.epoch() == epoch {
            let at = self
                .clock()
                .now()
                .saturating_add(self.config.rebuild_backoff);
            ctl.retry_at
                .store(at.0, nexdb_base::sync::Ordering::Release);
            ctl.set_lifecycle(Lifecycle::Registered);
        }
    }

    fn restart(&self, ctl: &RepControl, epoch: u64) {
        self.sync_stats
            .build_restarts
            .fetch_add(1, StdOrdering::Relaxed);
        let Some(_section) = self.commit_section() else {
            return; // poisoned
        };
        if ctl.epoch() == epoch {
            ctl.set_lifecycle(Lifecycle::Registered);
        }
    }

    /// Steps 1–5 of the handover.
    fn handover_attempt(&self, build: &dyn SyncBuild) {
        let ctl = build.control();
        // 1.–2. Building; a maintenance pin and a subscription at `Tb`.
        let epoch = ctl.epoch();
        ctl.set_lifecycle(Lifecycle::Building);
        let Ok((tb, pin, sub)) = self.subscribe_at_current() else {
            return; // poisoned
        };
        // 3. The private writer at `Tb`, built outside every lock.
        let built =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build.build(self, tb)));
        drop(pin);
        // A panic and a read error are both a failed attempt (Phase 13b spec, "Fallible reads
        // and errors": builds count an error as a failed attempt, Phase 11 backoff).
        let Ok(Ok(mut writer)) = built else {
            sub.cancel();
            self.fail_attempt(ctl, epoch);
            return;
        };
        debug_assert_eq!(writer.rep(), build.rep(), "a build makes its own writer");
        if ctl.epoch() != epoch {
            sub.cancel();
            self.restart(ctl, epoch);
            return;
        }
        ctl.set_lifecycle(Lifecycle::CatchingUp);
        let max = self.work_batch();
        let mut applied = tb;
        let mut attempts = 0u32;
        loop {
            // 4. Catch up outside the section until at most N records are behind, in rounds
            // (a round applies what was queued when it started), at most `CATCH_UP_ROUNDS`
            // per attempt: when commits arrive as fast as the catch-up applies them the gap
            // never falls to N, and the attach takes what is left (code review of item 8,
            // finding 2: a fixed cap, not "until the backlog stops shrinking").
            for _ in 0..CATCH_UP_ROUNDS {
                let mut round = sub.len().max(1);
                while round > 0 {
                    if sub.disconnected() || ctl.epoch() != epoch {
                        sub.cancel();
                        self.restart(ctl, epoch);
                        return;
                    }
                    let records = sub.take(max.min(round));
                    if records.is_empty() {
                        break;
                    }
                    round -= records.len();
                    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        catch_up(&mut *writer, &mut applied, &records);
                    }));
                    if caught.is_err() {
                        sub.cancel();
                        self.fail_attempt(ctl, epoch);
                        return;
                    }
                }
                let behind = self.visible_ts().get().saturating_sub(applied.get());
                if behind <= u64::try_from(max).unwrap_or(u64::MAX) {
                    break;
                }
            }
            attempts += 1;
            // The last attempt applies the whole queue under the section, if it holds at most
            // `FORCED_ATTACH_FACTOR × N` mutations; otherwise the handover restarts after a
            // backoff (code review of items 6 and 7, finding 2; of item 8, finding 1), so the
            // commit section never applies more than 4 N mutations for an attach.
            let limit = if attempts >= ATTACH_ATTEMPTS {
                usize::MAX
            } else {
                max
            };
            // 5. Attach under the commit section, with maintenance priority.
            build.before_attach(self);
            let Some(mut section) = self.maintenance_section() else {
                sub.cancel();
                return; // poisoned
            };
            let visible = self.visible_ts();
            let attach = {
                let section = &mut *section;
                try_attach(
                    &mut section.sync,
                    &mut section.subscriptions,
                    writer,
                    applied,
                    &sub,
                    visible,
                    epoch,
                    limit,
                    max,
                    &self.locks,
                    &self.sync_stats,
                )
            };
            drop(section);
            match attach {
                Attach::Attached => return,
                Attach::Retry(w, a) => {
                    (writer, applied) = (w, a);
                    self.sync_stats
                        .attach_retries
                        .fetch_add(1, StdOrdering::Relaxed);
                }
                Attach::Overflow => {
                    sub.cancel();
                    self.restart_after_overflow(ctl, epoch);
                    return;
                }
                Attach::Aborted => {
                    self.restart(ctl, epoch);
                    return;
                }
                Attach::Failed => {
                    self.fail_attempt(ctl, epoch);
                    return;
                }
                Attach::Disconnected => {
                    // Counted by the disconnect; the next step schedules the retry.
                    self.sync_stats
                        .build_failures
                        .fetch_add(1, StdOrdering::Relaxed);
                    return;
                }
            }
        }
    }

    /// A rebuild request (commit section): retires `rep`'s writer, then `Registered`, the
    /// empty root and `epoch += 1`; its task rebuilds it through the handover. Clears `Failed`.
    pub(crate) fn request_sync_rebuild<T: HasLower + Send + Sync + 'static>(
        &self,
        rep: RepId,
        shared: &RepShared<T>,
    ) -> nexdb_core::Result<()> {
        let Some(mut section) = self.commit_section() else {
            return Err(nexdb_core::Error::Poisoned);
        };
        let section = &mut *section;
        section.sync.retire(rep);
        section.sync.retired.push(shared.reset(&self.locks));
        Ok(())
    }
}

/// A test-only build of the test writer (the framework's `testing::LogWriter`): its base
/// is the table's rows at `Tb`, read in chunks from the authority.
#[cfg(test)]
#[cfg_attr(loom, allow(dead_code))] // used by the std tests only
pub(crate) mod testing {
    use std::sync::atomic::{AtomicU32, Ordering};

    use nexdb_core::{TableId, Timestamp, Value};

    use super::SyncBuild;
    use crate::EngineInner;
    use crate::repr::RepId;
    use crate::synchronous::testing::{LogShared, LogWriter, shared};
    use crate::synchronous::{INJECTED_PANIC, SyncWriter};
    use nexdb_index::rep::RepControl;

    /// A hook run with the engine (and, for builds, `Tb`).
    pub(crate) type Hook = Box<dyn FnMut(&EngineInner, Timestamp) + Send>;

    pub(crate) struct LogBuild {
        pub rep: RepId,
        pub table: TableId,
        pub shared: nexdb_base::sync::Arc<LogShared>,
        /// Builds that panic before the next one succeeds (`u32::MAX`: every one).
        pub panics: AtomicU32,
        /// Runs inside every build, after the pin and the subscription exist.
        pub during_build: std::sync::Mutex<Option<Hook>>,
        /// Runs before every attach attempt.
        pub before_attach: std::sync::Mutex<Option<Hook>>,
        /// The next built writer panics in its attach, after publishing its root.
        pub attach_panics: std::sync::atomic::AtomicBool,
    }

    impl LogBuild {
        pub fn new(rep: RepId, table: TableId) -> Self {
            Self {
                rep,
                table,
                shared: shared(),
                panics: AtomicU32::new(0),
                during_build: std::sync::Mutex::new(None),
                before_attach: std::sync::Mutex::new(None),
                attach_panics: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn run(hook: &std::sync::Mutex<Option<Hook>>, engine: &EngineInner, ts: Timestamp) {
            if let Some(hook) = hook.lock().unwrap().as_mut() {
                hook(engine, ts);
            }
        }
    }

    impl SyncBuild for LogBuild {
        fn rep(&self) -> RepId {
            self.rep
        }

        fn control(&self) -> &RepControl {
            self.shared.control()
        }

        fn build(
            &self,
            engine: &EngineInner,
            tb: Timestamp,
        ) -> nexdb_core::Result<Box<dyn SyncWriter>> {
            Self::run(&self.during_build, engine, tb);
            let panics = self.panics.load(Ordering::Acquire);
            if panics > 0 {
                if panics != u32::MAX {
                    self.panics.store(panics - 1, Ordering::Release);
                }
                panic!("{INJECTED_PANIC}");
            }
            let table = engine.table(self.table).expect("table exists");
            engine.debug_assert_readable(tb);
            let base = crate::table::read_all(&*table.reader, tb, engine.work_batch())?
                .into_iter()
                .map(|(id, row)| match row.values()[0] {
                    Value::Int64(v) => (id.sequence, v),
                    _ => (id.sequence, 0),
                })
                .collect();
            let mut writer = LogWriter::new(self.rep, self.table, self.shared.clone(), tb);
            writer.base = std::sync::Arc::new(base);
            writer.attach_panic = self.attach_panics.swap(false, Ordering::AcqRel);
            Ok(Box::new(writer))
        }

        fn before_attach(&self, engine: &EngineInner) {
            Self::run(&self.before_attach, engine, engine.visible_ts());
        }
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use nexdb_core::{CatalogVersion, RowId, TableId, TxnId};
    use nexdb_log::{CommitRecord, MutationOp, RowMutation};

    use nexdb_core::Timestamp;
    use nexdb_log::Record;

    use super::{Attach, catch_up, try_attach};
    use crate::synchronous::testing::{Log, LogShared, LogWriter, shared};
    use crate::synchronous::{SyncReps, SyncStats, SyncWriter};
    use nexdb_base::locks::LockStats;
    use nexdb_base::stream::Subscription;
    use nexdb_base::sync::{Arc, AtomicU64, Mutex, Ordering, lock};
    use nexdb_index::rep::{RepId, Root};

    const T: TableId = TableId::ZERO;

    fn rep() -> RepId {
        RepId::Index(nexdb_core::IndexId::new(100))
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
                op: MutationOp::Put(nexdb_core::Row::new(vec![nexdb_core::Value::Int64(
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
            nexdb_base::stream::publish_to(&mut section.subscriptions, &record, &images);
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
                    1,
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
            .map(|t| std::sync::Arc::new(nexdb_base::stream::Published::without_patches(record(t))))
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
                nexdb_base::stream::Published::without_patches(record(3)),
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
    /// 3) with the reused `applied` atomic, against readers (`visible_ts`, root, `lifecycle`;
    /// Phase 21 P1a) at 1, 2 and 3 at or below the `visible_ts` they loaded, before, between
    /// and after each store: every answer is exact from one `Live`
    /// root, or `NotCovered` (code review of items 1–5b, finding 5: the rebuilt root answers
    /// ts 1 wrongly if asked). Checked by hand: fails when `covered()` ignores the root's lower
    /// bound, or with `applied` stored before the root at attach once the disconnect and the
    /// reset leave the old root in place; with the empty root, the attach's store order alone
    /// cannot be observed (a reader pairing the new `applied` with an earlier root sees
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
            // Phase 21 P1a: a reader asks only at or below a `visible_ts` it loaded.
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
