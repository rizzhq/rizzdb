//! The lifecycle handover of synchronous representations (ADR-0016 amendment 7).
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

use rizzdb_core::Timestamp;

use crate::EngineInner;
use crate::executor::Step;
use crate::repr::RepId;
use rizzdb_index::attach::{Attach, try_attach, try_catch_up};
use rizzdb_index::rep::{HasLower, Lifecycle, RepControl, RepShared};
use rizzdb_index::sync_rep::SyncWriter;

/// How a synchronous representation is built for the handover.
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
    /// An authority read error (`Io`, `StorageCorrupted`): a failed attempt, retried after the
    /// backoff like a panic; nothing is poisoned.
    fn build(
        &self,
        engine: &EngineInner,
        tb: Timestamp,
    ) -> rizzdb_core::Result<Box<dyn SyncWriter>>;
    /// **Test hook:** runs before every attach attempt takes the commit section.
    fn before_attach(&self, _engine: &EngineInner) {}
    /// **Test hook:** runs after every batch the catch-up applied outside the section.
    fn after_catch_up(&self, _engine: &EngineInner) {}
}

/// Attach attempts of one handover attempt; the last applies the whole queue.
const ATTACH_ATTEMPTS: u32 = 3;

/// Committers slowed while a handover's catch-up is behind them: the maintenance priority gate
/// held raised, so every commit waits up to `maintenance_priority_wait` before its section.
/// Dropped at the end of the handover attempt.
struct Slowdown<'a>(&'a EngineInner);

impl Drop for Slowdown<'_> {
    fn drop(&mut self) {
        self.0
            .commit
            .maintenance_waiting
            .fetch_sub(1, StdOrdering::AcqRel);
        self.0.notify_priority_gate();
    }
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
            self.reps
                .sync_stats
                .failed
                .fetch_add(1, StdOrdering::Relaxed);
            return;
        }
        let backoff = self
            .config
            .rebuild_backoff
            .saturating_mul(1u32 << k.saturating_sub(1).min(20));
        let at = self.clock().now().saturating_add(backoff);
        ctl.retry_at
            .store(at.0, rizzdb_base::sync::Ordering::Release);
        ctl.set_lifecycle(Lifecycle::Registered);
    }

    /// A failed attempt (build, catch-up or attach-tail panic) that began at `epoch`. If a
    /// rebuild request changed the epoch meanwhile, it is a restart instead: not counted, and
    /// the request's lifecycle stays. Checked and stored under the commit section, where
    /// rebuild requests run.
    fn fail_attempt(&self, ctl: &RepControl, epoch: u64) {
        let Some(_section) = self.commit_section() else {
            return; // poisoned
        };
        if ctl.epoch() != epoch {
            self.reps
                .sync_stats
                .build_restarts
                .fetch_add(1, StdOrdering::Relaxed);
            return;
        }
        ctl.rebuilds
            .fetch_add(1, rizzdb_base::sync::Ordering::AcqRel);
        self.reps
            .sync_stats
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
        self.reps
            .sync_stats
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
                .store(at.0, rizzdb_base::sync::Ordering::Release);
            ctl.set_lifecycle(Lifecycle::Registered);
        }
    }

    /// Raises the priority gate until the guard drops (counted in
    /// `SyncStats::catch_up_slowdowns`).
    fn slow_committers(&self) -> Slowdown<'_> {
        self.reps
            .sync_stats
            .catch_up_slowdowns
            .fetch_add(1, StdOrdering::Relaxed);
        self.commit
            .maintenance_waiting
            .fetch_add(1, StdOrdering::AcqRel);
        Slowdown(self)
    }

    fn restart(&self, ctl: &RepControl, epoch: u64) {
        self.reps
            .sync_stats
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
        // A panic and a read error are both counted as a failed attempt and retried with
        // backoff.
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
        // The records queued when a round starts (the build's backlog; after an attach
        // retry, what the attach found) are applied at full speed.
        let mut round = sub.len().max(1);
        // Set once commits arrive faster than the catch-up applies them: committers wait at
        // the priority gate until the attempt ends, and the catch-up ends at the deadline.
        let mut slowdown: Option<(Slowdown<'_>, rizzdb_base::clock::MonoTime)> = None;
        loop {
            // 4. Catch up outside the section until at most N records are behind. Bounded by
            // work and time, not by rounds: a round applies what was queued when it started;
            // if more than N arrived meanwhile, the rest of the attempt runs with committers
            // slowed (each waits up to `maintenance_priority_wait` per commit) for at most
            // `catch_up_slowdown`, and the attach takes what is left.
            loop {
                if sub.disconnected() || ctl.epoch() != epoch {
                    sub.cancel();
                    self.restart(ctl, epoch);
                    return;
                }
                if round == 0 {
                    let behind = self.visible_ts().get().saturating_sub(applied.get());
                    if behind <= u64::try_from(max).unwrap_or(u64::MAX) {
                        break;
                    }
                    match &slowdown {
                        None => {
                            let deadline = self
                                .clock()
                                .now()
                                .saturating_add(self.config.catch_up_slowdown);
                            slowdown = Some((self.slow_committers(), deadline));
                        }
                        Some((_, deadline)) => {
                            if self.clock().now() >= *deadline {
                                self.reps
                                    .sync_stats
                                    .catch_up_timeouts
                                    .fetch_add(1, StdOrdering::Relaxed);
                                break;
                            }
                        }
                    }
                }
                let records = sub.take(if round == 0 { max } else { max.min(round) });
                if records.is_empty() {
                    break;
                }
                round = round.saturating_sub(records.len());
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    try_catch_up(&mut *writer, &mut applied, &records)
                }));
                if !matches!(caught, Ok(Ok(()))) {
                    sub.cancel();
                    self.fail_attempt(ctl, epoch);
                    return;
                }
                build.after_catch_up(self);
            }
            attempts += 1;
            // The last attempt applies the whole queue under the section, if it holds at most
            // `FORCED_ATTACH_FACTOR × N` mutations; otherwise the handover restarts after a
            // backoff, so the commit section never applies more than 4 N mutations for an
            // attach.
            let last_attempt = attempts >= ATTACH_ATTEMPTS;
            // 5. Attach under the commit section, with maintenance priority.
            build.before_attach(self);
            #[cfg(feature = "testing")]
            if let Some(hook) = &self.config.test.before_attach {
                hook.run(build.rep(), attempts);
            }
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
                    max,
                    last_attempt,
                    &self.locks,
                    &self.reps.sync_stats,
                )
            };
            drop(section);
            match attach {
                Attach::Attached => {
                    self.reconcile_memory_budget();
                    return;
                }
                Attach::Retry(w, a) => {
                    (writer, applied) = (w, a);
                    round = sub.len().max(1);
                    self.reps
                        .sync_stats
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
                    self.reps
                        .sync_stats
                        .build_failures
                        .fetch_add(1, StdOrdering::Relaxed);
                    self.reconcile_memory_budget();
                    return;
                }
            }
        }
    }

    /// A rebuild request (commit section): retires `rep`'s writer, then `Registered`, the
    /// empty root and `epoch += 1`; its task rebuilds it through the handover. Clears `Failed`.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn request_sync_rebuild<T: HasLower + Send + Sync + 'static>(
        &self,
        rep: RepId,
        shared: &RepShared<T>,
    ) -> rizzdb_core::Result<()> {
        self.request_sync_rebuild_with(rep, shared, || {})
    }

    /// [`Self::request_sync_rebuild`] with `on_reset` executed inside `CommitSection` before
    /// incrementing `shared`'s epoch.
    pub(crate) fn request_sync_rebuild_with<T: HasLower + Send + Sync + 'static>(
        &self,
        rep: RepId,
        shared: &RepShared<T>,
        on_reset: impl FnOnce(),
    ) -> rizzdb_core::Result<()> {
        let Some(mut guard) = self.commit_section() else {
            return Err(rizzdb_core::Error::Poisoned);
        };
        let section = &mut *guard;
        section.sync.retire(rep);
        on_reset();
        section.sync.retired.push(shared.reset(&self.locks));
        drop(guard);
        self.reconcile_memory_budget();
        Ok(())
    }
}

/// A test-only build of the test writer (the framework's `testing::LogWriter`): its base
/// is the table's rows at `Tb`, read in chunks from the authority.
#[cfg(test)]
#[cfg_attr(loom, allow(dead_code))] // used by the std tests only
pub(crate) mod testing {
    use std::sync::atomic::{AtomicU32, Ordering};

    use rizzdb_core::{TableId, Timestamp, Value};

    use super::SyncBuild;
    use crate::EngineInner;
    use crate::repr::RepId;
    use rizzdb_index::rep::RepControl;
    use rizzdb_index::sync_rep::{INJECTED_PANIC, SyncWriter};
    use rizzdb_index::testing::{LogShared, LogWriter, shared};

    /// A hook run with the engine (and, for builds, `Tb`).
    pub(crate) type Hook = Box<dyn FnMut(&EngineInner, Timestamp) + Send>;

    pub(crate) struct LogBuild {
        pub rep: RepId,
        pub table: TableId,
        pub shared: rizzdb_base::sync::Arc<LogShared>,
        /// Builds that panic before the next one succeeds (`u32::MAX`: every one).
        pub panics: AtomicU32,
        /// Runs inside every build, after the pin and the subscription exist.
        pub during_build: std::sync::Mutex<Option<Hook>>,
        /// Runs before every attach attempt.
        pub before_attach: std::sync::Mutex<Option<Hook>>,
        /// Runs after every batch the catch-up applied outside the section.
        pub after_catch_up: std::sync::Mutex<Option<Hook>>,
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
                after_catch_up: std::sync::Mutex::new(None),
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
        ) -> rizzdb_core::Result<Box<dyn SyncWriter>> {
            Self::run(&self.during_build, engine, tb);
            let panics = self.panics.load(Ordering::Acquire);
            if panics > 0 {
                if panics != u32::MAX {
                    self.panics.store(panics - 1, Ordering::Release);
                }
                panic!("{INJECTED_PANIC}");
            }
            let table = engine
                .table(self.table)
                .ok_or(rizzdb_core::Error::UnknownTable { table: self.table })?;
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

        fn after_catch_up(&self, engine: &EngineInner) {
            Self::run(&self.after_catch_up, engine, engine.visible_ts());
        }
    }
}
