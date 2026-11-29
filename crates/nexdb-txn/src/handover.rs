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
pub(crate) fn catch_up(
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
pub(crate) enum Attach {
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
pub(crate) fn try_attach(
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
    fn restart_after_overflow(&self, ctl: &RepControl, epoch: u64) {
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

/// A test-only build of the test writer ([`crate::synchronous::testing::LogWriter`]): its base
/// is the table's rows at `Tb`, read in chunks from the authority.
#[cfg(test)]
#[cfg_attr(loom, allow(dead_code))] // used by the std tests only
pub(crate) mod testing {
    use std::sync::atomic::{AtomicU32, Ordering};

    use nexdb_core::{TableId, Timestamp, Value};

    use super::SyncBuild;
    use crate::EngineInner;
    use crate::repr::RepId;
    use crate::synchronous::SyncWriter;
    use crate::synchronous::testing::{LogShared, LogWriter};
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
                shared: crate::synchronous::testing::shared(),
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
                panic!("{}", crate::synchronous::INJECTED_PANIC);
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

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used, clippy::disallowed_methods)] // ADR 0011: real committer threads
mod tests {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};

    use super::testing::LogBuild;
    use super::*;
    use crate::clock::{Clock, SimClock};
    use crate::synchronous::testing::quiet_injected_panics;
    use crate::{Engine, EngineConfig};
    use nexdb_index::rep::Root;

    const A: TableId = TableId::ZERO;

    fn engine(config: EngineConfig) -> Engine {
        let e = Engine::create(std::sync::Arc::new(nexdb_log::SimVfs::new(1)), config).unwrap();
        e.create_table(TableDefInput {
            name: "a".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        e
    }

    fn rep() -> RepId {
        RepId::Index(nexdb_core::IndexId::new(100))
    }

    fn put(e: &EngineInner, k: i64) -> Timestamp {
        let mut tx = e.begin();
        tx.insert(A, Row::new(vec![Value::Int64(k)])).unwrap();
        tx.commit().unwrap().unwrap()
    }

    /// Steps until attached (at most `limit` steps).
    fn attach(e: &EngineInner, b: &LogBuild, limit: usize) {
        for _ in 0..limit {
            e.handover_step(b);
            if b.shared.lifecycle() == Lifecycle::Attached {
                return;
            }
        }
        panic!("not attached: {:?}", b.shared.lifecycle());
    }

    /// The representation equals the authority at every snapshot from its lower bound to
    /// `visible_ts`.
    fn assert_exact(e: &EngineInner, b: &LogBuild) {
        let visible = e.visible_ts();
        let lower = b.shared.covered(&e.locks, visible).unwrap().lower;
        for t in lower.get()..=visible.get() {
            let ts = Timestamp::new(t);
            let root = b.shared.covered(&e.locks, ts).unwrap();
            let expected: Vec<(u64, i64)> = e
                .read_at(ts)
                .unwrap()
                .scan(A)
                .unwrap()
                .into_iter()
                .map(|(id, row)| match row.values()[0] {
                    Value::Int64(v) => (id.sequence, v),
                    _ => unreachable!(),
                })
                .collect();
            assert_eq!(root.rows(ts), expected, "at {ts}");
        }
    }

    fn stat(s: &std::sync::atomic::AtomicU64) -> u64 {
        s.load(Relaxed)
    }

    /// Commits on 3 threads during a build with `work_batch = 3`: none is lost or applied
    /// twice, the attach applies at most 3 records, and the representation is exact and covers
    /// every fresh snapshot afterwards.
    #[test]
    fn concurrent_commits_during_a_build_are_neither_lost_nor_doubled() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        for k in 0..10 {
            put(&e, k);
        }
        let b = LogBuild::new(rep(), A);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writers: Vec<_> = (0..3)
            .map(|w| {
                let (inner, done) = (e.inner.clone(), done.clone());
                std::thread::spawn(move || {
                    // Distinct keys per writer: 100 + w, 103 + w, ...; at least 50 each.
                    let mut i = 0;
                    while !done.load(Relaxed) || i < 50 {
                        put(&inner, 100 + w + 3 * i);
                        i += 1;
                    }
                })
            })
            .collect();
        // The build waits until the writers committed 20 records past `Tb`.
        *b.during_build.lock().unwrap() = Some(Box::new(|e, tb| {
            while e.visible_ts().get() < tb.get() + 20 {
                std::thread::yield_now();
            }
        }));
        attach(&e, &b, 1_000);
        done.store(true, Relaxed);
        for w in writers {
            w.join().unwrap();
        }
        let s = e.sync_stats();
        assert_eq!(stat(&s.attaches), 1);
        assert!(stat(&s.max_attach_records) <= 3);
        assert_eq!(
            b.shared.applied(),
            e.visible_ts(),
            "synchronous after the attach"
        );
        assert_exact(&e, &b);
        assert_eq!(
            e.subscription_count(),
            0,
            "the handover's subscription is gone"
        );
        put(&e, 1_000_000);
        let fresh = e.begin_read_only().snapshot().read_ts;
        assert!(b.shared.covered(&e.locks, fresh).is_ok());
    }

    /// Deterministic: commits during the build are caught up outside the section; an attach
    /// that finds more than N queued records is retried; the attach tail stays ≤ N.
    #[test]
    fn an_attach_with_a_long_queue_is_retried() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        *b.during_build.lock().unwrap() = Some(Box::new(|e, _| {
            for k in 10..17 {
                put(e, k); // 7 records: caught up outside the section
            }
        }));
        let mut first = true;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                for k in 20..24 {
                    put(e, k); // 4 > N queued: the attach is retried
                }
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Attached);
        let s = e.sync_stats();
        assert_eq!(stat(&s.attach_retries), 1);
        assert!(stat(&s.max_attach_records) <= 3);
        assert_exact(&e, &b);
        assert_eq!(
            b.shared
                .covered(&e.locks, e.visible_ts())
                .unwrap()
                .rows(e.visible_ts())
                .len(),
            12
        );
    }

    /// Commits `rows` single-column rows (keys from `k`) in one transaction.
    fn put_many(e: &EngineInner, k: i64, rows: i64) {
        let mut tx = e.begin();
        for i in 0..rows {
            tx.insert(A, Row::new(vec![Value::Int64(k + i)])).unwrap();
        }
        tx.commit().unwrap();
    }

    /// Code review of item 8, finding 1: three attach attempts each find more than N records
    /// queued (the hook commits before every attempt); the third applies the whole queue under
    /// the section because it holds at most 4 N mutations. The representation is exact.
    #[test]
    fn the_third_attach_attempt_applies_a_queue_within_the_cap() {
        let e = engine(EngineConfig {
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        let mut next = 100;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            for _ in 0..4 {
                put(e, next); // 4 records > N = 3, 4 mutations ≤ 4 N
                next += 1;
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Attached);
        let s = e.sync_stats();
        assert_eq!(stat(&s.attach_retries), 2);
        assert_eq!(stat(&s.forced_attaches), 1);
        assert_eq!(stat(&s.max_forced_attach_records), 4);
        assert_eq!(stat(&s.max_forced_attach_mutations), 4);
        assert_eq!(stat(&s.attach_overflows), 0);
        assert_exact(&e, &b);
    }

    /// Code review of item 8, finding 1: when the third attempt finds more than 4 N mutations
    /// queued, the handover does not force them through the section: it restarts after
    /// `rebuild_backoff` (not counted as a failure), and then attaches exactly.
    #[test]
    fn an_attach_queue_over_the_cap_restarts_the_handover() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        let mut next = 100;
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            for _ in 0..4 {
                put_many(e, next, 4); // 4 records > N, 16 mutations > 4 N = 12
                next += 4;
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        let s = e.sync_stats();
        assert_eq!(stat(&s.attach_retries), 2);
        assert_eq!(stat(&s.attach_overflows), 1);
        assert_eq!(stat(&s.forced_attaches), 0);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(b.shared.rebuilds(), 0, "not a failed attempt");
        assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
        *b.before_attach.lock().unwrap() = None;
        clock.advance(std::time::Duration::from_millis(10));
        attach(&e, &b, 10);
        assert_eq!(stat(&s.attaches), 1);
        assert_exact(&e, &b);
    }

    /// Phase 30a item 17: after an attach overflow (`restart_after_overflow`: `retry_at` set,
    /// no rebuild counted) `wait_for_index` without an executor waits for the backoff (clock
    /// seam) and covers, instead of counting three idle steps and panicking. The real index
    /// build has no `before_attach` hook, so the overflow's restart is called on the index's
    /// control directly.
    #[test]
    fn wait_for_index_waits_out_the_backoff_of_an_attach_overflow() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            rebuild_backoff: Duration::from_secs(10),
            test: crate::TestHooks {
                work_batch: 3,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        for k in 0..5 {
            put(&e, k);
        }
        let (i, _) = e.create_index("by_k", A, ColumnId::ZERO).unwrap();
        let state = e.index_state(i).unwrap();
        let ctl = state.rep.control();
        assert_eq!(ctl.lifecycle(), Lifecycle::Registered);
        e.restart_after_overflow(ctl, ctl.epoch());
        assert_eq!(ctl.rebuilds(), 0, "an overflow is not a failed attempt");
        assert!(clock.now() < ctl.retry_at(), "backing off");
        // The backoff passes on the clock seam while the caller waits (10 000 ticks).
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticker = {
            let (clock, done) = (clock.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Relaxed) {
                    clock.advance(Duration::from_millis(1));
                    std::thread::yield_now();
                }
            })
        };
        // A deadline of 600 s on the clock seam (60 times the backoff): a regression that
        // keeps backing off fails within about 600 000 ticks instead of spinning for a day's.
        let covered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            e.wait_for_index(i, e.visible_ts(), Duration::from_secs(600))
        }));
        done.store(true, Relaxed);
        ticker.join().unwrap();
        assert!(covered.unwrap(), "covered after the backoff");
        assert_eq!(ctl.lifecycle(), Lifecycle::Attached);
    }

    /// Phase 30a item 17 (batch C review, finding 8): `backing_off` is true only while a
    /// registered index's `retry_at` is in the future: not before an overflow (`retry_at` in
    /// the past), not at `retry_at` itself, not for an index in another lifecycle, not for an
    /// unknown index.
    #[test]
    fn backing_off_holds_only_while_a_registered_index_waits() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            rebuild_backoff: Duration::from_secs(10),
            ..EngineConfig::default()
        });
        put(&e, 1);
        let (i, _) = e.create_index("by_k", A, ColumnId::ZERO).unwrap();
        let rep = crate::RepId::Index(i);
        let state = e.index_state(i).unwrap();
        let ctl = state.rep.control();
        assert_eq!(ctl.lifecycle(), Lifecycle::Registered);
        clock.advance(Duration::from_secs(1));
        assert!(clock.now() > ctl.retry_at());
        assert!(!e.backing_off(rep), "retry_at in the past");
        e.restart_after_overflow(ctl, ctl.epoch());
        assert!(e.backing_off(rep), "retry_at in the future");
        clock.advance(Duration::from_secs(10) - Duration::from_nanos(1));
        assert!(e.backing_off(rep), "1 ns before retry_at");
        clock.advance(Duration::from_nanos(1));
        assert_eq!(clock.now(), ctl.retry_at());
        assert!(!e.backing_off(rep), "at retry_at");
        e.restart_after_overflow(ctl, ctl.epoch());
        assert!(e.backing_off(rep));
        for lifecycle in [
            Lifecycle::Failed,
            Lifecycle::Attached,
            Lifecycle::Disconnected,
        ] {
            ctl.set_lifecycle(lifecycle);
            assert!(clock.now() < ctl.retry_at());
            assert!(!e.backing_off(rep), "{lifecycle:?}: not registered");
        }
        ctl.set_lifecycle(Lifecycle::Registered);
        assert!(e.backing_off(rep));
        let unknown = nexdb_core::IndexId::new(i.get() + 1);
        assert!(e.index_state(unknown).is_none());
        assert!(
            !e.backing_off(crate::RepId::Index(unknown)),
            "no such index"
        );
    }

    /// A subscription that overflows during the build restarts it.
    #[test]
    fn a_subscription_overflow_restarts_the_build() {
        let e = engine(EngineConfig {
            stream_capacity: 2,
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        let b = LogBuild::new(rep(), A);
        let mut first = true;
        *b.during_build.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                for k in 0..5 {
                    put(e, k);
                }
            }
        }));
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(stat(&e.sync_stats().build_restarts), 1);
        attach(&e, &b, 2);
        assert_exact(&e, &b);
    }

    /// A rebuild request during the catch-up aborts the attach; the next attempt attaches.
    #[test]
    fn a_rebuild_request_during_catch_up_aborts_the_attach() {
        let e = engine(EngineConfig::default());
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = std::sync::Arc::new(LogBuild::new(rep(), A));
        let mut first = true;
        let shared = b.shared.clone();
        *b.before_attach.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                e.request_sync_rebuild(rep(), &shared).unwrap();
            }
        }));
        assert_eq!(e.handover_step(&*b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(stat(&e.sync_stats().attaches), 0);
        assert_eq!(stat(&e.sync_stats().build_restarts), 1);
        assert_eq!(
            e.subscription_count(),
            0,
            "the aborted subscription is gone"
        );
        attach(&e, &b, 1);
        assert_exact(&e, &b);
        // A request on an attached representation retires its writer: no longer applied.
        e.request_sync_rebuild(rep(), &b.shared).unwrap();
        let before = b.shared.applied();
        put(&e, 2);
        assert_eq!(b.shared.applied(), before);
        assert!(b.shared.covered(&e.locks, before).is_err(), "empty root");
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// A build that panics on every attempt backs off 10, 20, 40 and 80 ms on the clock seam
    /// and is `Failed` after 5 attempts; forced queries on it return at once; a rebuild request
    /// clears it.
    #[test]
    fn failing_builds_back_off_then_fail() {
        quiet_injected_panics();
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        b.panics.store(u32::MAX, Relaxed);
        for k in 1..=4u32 {
            assert_eq!(e.handover_step(&b), Step::Progress);
            assert_eq!(b.shared.rebuilds(), k);
            assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
            let backoff = Duration::from_millis(10 << (k - 1));
            assert_eq!(
                b.shared.retry_at().saturating_since(clock.now()),
                backoff,
                "attempt {k}"
            );
            assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
            clock.advance(backoff - Duration::from_nanos(1));
            assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
            clock.advance(Duration::from_nanos(1));
        }
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Failed);
        assert_eq!(stat(&e.sync_stats().failed), 1);
        assert_eq!(stat(&e.sync_stats().build_failures), 5);
        assert_eq!(e.handover_step(&b), Step::Idle, "terminal");
        // Forced queries on `Failed` do not wait.
        let ts = e.visible_ts();
        let waited =
            b.shared
                .covered_or_wait(&e.locks, ts, &*clock, Duration::from_secs(3_600), &|| false);
        assert!(waited.is_err());
        // A rebuild request clears it.
        b.panics.store(0, Relaxed);
        e.request_sync_rebuild(rep(), &b.shared).unwrap();
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(b.shared.rebuilds(), 0);
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// Forced queries during a rebuild after a disconnect wait for the re-attach up to
    /// `reattach_wait` (clock seam), then return `NotCovered`; a never-attached representation
    /// answers at once.
    #[test]
    fn forced_queries_wait_for_a_reattach_within_the_bound() {
        quiet_injected_panics();
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            test: crate::TestHooks {
                inject_rep_panic: Some((rep(), Timestamp::new(3))),
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        let b = std::sync::Arc::new(LogBuild::new(rep(), A));
        let wait = e.config.reattach_wait;
        assert!(
            b.shared
                .covered_or_wait(&e.locks, e.visible_ts(), &*clock, wait, &|| false)
                .is_err(),
            "never attached: at once"
        );
        put(&e, 1);
        attach(&e, &b, 1);
        let failed = put(&e, 2); // the injected panic disconnects it
        assert_eq!(failed, Timestamp::new(3));
        assert_eq!(b.shared.lifecycle(), Lifecycle::Disconnected);
        // 1. Times out: the clock passes the deadline while nobody rebuilds.
        let (inner, s, c) = (e.inner.clone(), b.shared.clone(), clock.clone());
        let waiter = std::thread::spawn(move || {
            s.covered_or_wait(&inner.locks, failed, &*c, wait, &|| false)
                .err()
        });
        while !waiter.is_finished() {
            clock.advance(Duration::from_millis(10));
            b.shared.notify();
            std::thread::yield_now();
        }
        assert_eq!(
            waiter.join().unwrap(),
            Some(None),
            "NotCovered after the wait"
        );
        // 2. Re-attached within the wait: the waiter gets the rebuilt root.
        let start = clock.now();
        let (inner, s, c) = (e.inner.clone(), b.shared.clone(), clock.clone());
        let waiter = std::thread::spawn(move || {
            s.covered_or_wait(&inner.locks, failed, &*c, wait, &|| false)
                .map(|r| r.rows(failed))
                .ok()
        });
        assert_eq!(e.handover_step(&*b), Step::Progress); // schedules the retry
        clock.advance(e.config.rebuild_backoff);
        attach(&e, &b, 1);
        let rows = waiter.join().unwrap().expect("covered after the re-attach");
        assert_eq!(rows.len(), 2);
        assert!(clock.now().saturating_since(start) < wait);
        assert_exact(&e, &b);
    }

    /// A rebuild request racing a failing build attempt is not lost: the failure is not
    /// counted and the lifecycle stays `Registered` (code review of items 1–5b, finding 2).
    #[test]
    fn a_rebuild_request_during_a_failing_build_is_kept() {
        quiet_injected_panics();
        let e = engine(EngineConfig::default());
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = std::sync::Arc::new(LogBuild::new(rep(), A));
        b.panics.store(1, Relaxed);
        let shared = b.shared.clone();
        let mut first = true;
        *b.during_build.lock().unwrap() = Some(Box::new(move |e, _| {
            if std::mem::take(&mut first) {
                e.request_sync_rebuild(rep(), &shared).unwrap();
            }
        }));
        assert_eq!(e.handover_step(&*b), Step::Progress);
        assert_eq!(b.shared.lifecycle(), Lifecycle::Registered);
        assert_eq!(b.shared.rebuilds(), 0, "not counted as a failure");
        assert_eq!(b.shared.retry_at(), crate::clock::MonoTime(0), "no backoff");
        let s = e.sync_stats();
        assert_eq!(stat(&s.build_failures), 0);
        assert_eq!(stat(&s.build_restarts), 1);
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// A panic in the attach itself (after its root was published) disconnects the
    /// representation instead of poisoning the engine; it is rebuilt after the backoff
    /// (code review of items 1–5b, finding 4).
    #[test]
    fn a_panic_in_the_attach_disconnects_instead_of_poisoning() {
        quiet_injected_panics();
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        put(&e, 1);
        let b = LogBuild::new(rep(), A);
        b.attach_panics.store(true, Relaxed);
        assert_eq!(e.handover_step(&b), Step::Progress);
        assert!(!e.poisoned());
        assert_eq!(b.shared.lifecycle(), Lifecycle::Disconnected);
        assert!(matches!(&*b.shared.root.load(&e.locks), Root::Empty));
        assert!(b.shared.covered(&e.locks, e.visible_ts()).is_err());
        assert_eq!(b.shared.rebuilds(), 1);
        let s = e.sync_stats();
        assert_eq!(stat(&s.build_failures), 1);
        assert_eq!(stat(&s.disconnects), 1);
        put(&e, 2); // commits keep working; the failed writer is not attached
        assert_eq!(e.handover_step(&b), Step::Progress); // schedules the retry
        assert_eq!(e.handover_step(&b), Step::Idle, "backing off");
        clock.advance(e.config.rebuild_backoff);
        attach(&e, &b, 1);
        assert_exact(&e, &b);
    }

    /// Maintenance priority: while an install waits for the commit mutex, a committer waits
    /// for it, at most `maintenance_priority_wait` on the clock seam.
    #[test]
    fn committers_yield_to_a_waiting_install_within_the_bound() {
        let clock = SimClock::new();
        let e = engine(EngineConfig {
            clock: clock.clone(),
            ..EngineConfig::default()
        });
        let _hold = e.begin_read_only(); // keeps every snapshot readable
        // An install signals that it waits (as `maintenance_section` does).
        e.maintenance_waiting.fetch_add(1, Relaxed);
        let inner = e.inner.clone();
        let committer = std::thread::spawn(move || put(&inner, 1));
        while stat(&e.sync_stats().priority_waits) == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert!(!committer.is_finished(), "waits while the install waits");
        clock.advance(e.config.maintenance_priority_wait);
        e.notify_priority_gate();
        committer.join().unwrap();
        // The install got the mutex: committers are woken at once.
        let inner = e.inner.clone();
        let committer = std::thread::spawn(move || put(&inner, 2));
        while stat(&e.sync_stats().priority_waits) < 2 {
            std::thread::yield_now();
        }
        e.maintenance_waiting.fetch_sub(1, Relaxed);
        e.notify_priority_gate();
        committer.join().unwrap();
        assert_eq!(e.visible_ts(), Timestamp::new(3));
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use nexdb_core::{CatalogVersion, RowId, TableId, TxnId};
    use nexdb_log::{CommitRecord, MutationOp, RowMutation};

    use super::*;
    use crate::synchronous::testing::{Log, LogShared, LogWriter, shared};
    use nexdb_base::locks::LockStats;
    use nexdb_base::sync::{Arc, AtomicU64, Mutex, Ordering, lock};
    use nexdb_index::rep::Root;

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
