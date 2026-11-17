//! Maintenance (Phase 19 split of `lib.rs`): maintenance steps, the per-representation and
//! storage tasks, rebuilds and compaction requests, and the coverage waits.

use nexdb_core::{IndexId, ProjectionId, TableId, Timestamp};

use crate::sync::Ordering;
use crate::{EngineInner, Lifecycle, RepId, Step, StorageTask, locks, projection, root};

impl EngineInner {
    /// One maintenance round without an executor: advances every projection (Phase 4) and
    /// index (Phase 5), each under its own maintenance mutex; a representation another caller
    /// (or its task) is maintaining is skipped. The only code that changes a projection's
    /// structure or sets index bits.
    pub fn maintain(&self) -> Step {
        let mut progress = false;
        for rep in self.rep_ids() {
            progress |= self.maintain_one(rep) == Step::Progress;
        }
        // Phase 13b: one step of each storage task and of the checkpoint task.
        let lsm = self.storage_tables();
        for table in &lsm {
            progress |= self.storage_step(&**table) == Step::Progress;
        }
        if !lsm.is_empty() {
            progress |= self.checkpoint_step() == Step::Progress;
        }
        // Phase 23: one step of each ordered-index build.
        for i in self.build_ids() {
            progress |= self.build_step(i) == Step::Progress;
        }
        if progress { Step::Progress } else { Step::Idle }
    }

    /// One maintenance step of one representation (a task step, Phase 10 spec F4): `Idle` if
    /// another caller holds its maintenance mutex or nothing was to be done.
    pub fn maintain_one(&self, rep: RepId) -> Step {
        let Some(mutex) = self.rep_mutex(rep) else {
            return Step::Done; // unknown representation
        };
        let _rank = locks::ranked(locks::rank::MAINTENANCE);
        let _guard = match mutex.try_lock() {
            Ok(guard) => guard,
            // A panicked step leaves every state consistent under its own lock; keep going.
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Step::Idle,
        };
        self.maintain_locked(rep)
    }

    /// Like [`EngineInner::maintain_one`], but waits for a concurrent caller instead of
    /// returning `Idle`, so `Idle` always means a genuine step without progress.
    fn maintain_blocking(&self, rep: RepId) -> Step {
        let Some(mutex) = self.rep_mutex(rep) else {
            return Step::Done;
        };
        let _rank = locks::ranked(locks::rank::MAINTENANCE);
        let _guard = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.maintain_locked(rep)
    }

    /// One step of `rep`; the caller holds its maintenance mutex.
    fn maintain_locked(&self, rep: RepId) -> Step {
        let progress = match rep {
            RepId::Projection(p) => self
                .projection_state(p)
                .is_some_and(|state| self.maintain_projection(&state)),
            RepId::Index(i) => self
                .index_state(i)
                .is_some_and(|state| self.maintain_index(&state)),
        };
        if progress { Step::Progress } else { Step::Idle }
    }

    /// The maintenance mutex of `rep` (map lock: a leaf).
    pub(crate) fn rep_mutex(&self, rep: RepId) -> Option<std::sync::Arc<std::sync::Mutex<()>>> {
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&rep)
            .cloned()
    }

    /// Every representation, projections first (map lock: a leaf).
    pub(crate) fn rep_ids(&self) -> Vec<RepId> {
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Registers a new representation's maintenance mutex (before it is published).
    pub(crate) fn add_rep(&self, rep: RepId) {
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(rep, std::sync::Arc::default());
    }

    /// Phase 23 (drops): stops `rep`'s task and removes its maintenance mutex.
    pub(crate) fn remove_rep(&self, rep: RepId) {
        let task = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .and_then(|t| t.remove(&rep));
        if let Some(mut task) = task {
            task.stop();
        }
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&rep);
    }

    /// Spawns the maintenance task of `rep` if there is an executor and the engine is not
    /// being dropped. A task step is `weak.upgrade().map_or(Done, |e| e.maintain_one(rep))`.
    pub(crate) fn spawn_task(&self, rep: RepId) {
        let Some(executor) = &self.executor else {
            return;
        };
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return; // stopped
        };
        let weak = self.weak.clone();
        let handle = executor.spawn(Box::new(move || {
            weak.upgrade().map_or(Step::Done, |e| e.maintain_one(rep))
        }));
        tasks.insert(rep, handle);
    }

    /// Spawns the storage task of LSM table `table` (and the checkpoint task with the first
    /// LSM table) if there is an executor and the engine is not being dropped (Phase 13b).
    pub(crate) fn spawn_storage_task(&self, table: TableId) {
        let Some(executor) = &self.executor else {
            return;
        };
        let mut tasks = self
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return; // stopped
        };
        tasks.entry(StorageTask::Checkpoint).or_insert_with(|| {
            let weak = self.weak.clone();
            executor.spawn(Box::new(move || {
                weak.upgrade().map_or(Step::Done, |e| {
                    // A panicking checkpoint step ends the task: it is marked dead, and the
                    // storage tasks run the checkpoints it would have (agent code review of
                    // item 7).
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        e.checkpoint_step()
                    })) {
                        Ok(step) => step,
                        Err(panic) => {
                            e.lsm_env
                                .counters
                                .checkpoint_task_dead
                                .store(true, std::sync::atomic::Ordering::Release);
                            e.lsm_env.progress.bump();
                            std::panic::resume_unwind(panic)
                        }
                    }
                })
            }))
        });
        let weak = self.weak.clone();
        let handle = executor.spawn(Box::new(move || {
            weak.upgrade().map_or(Step::Done, |e| {
                e.storage_of(table).map_or(Step::Done, |lsm| {
                    // A panicking step ends the task (the executor reports it); the table is
                    // marked so stalled committers help instead of waiting for a task that
                    // never runs again (agent code review of item 6).
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        e.storage_step(&*lsm)
                    })) {
                        Ok(step) => step,
                        Err(panic) => {
                            lsm.mark_task_dead();
                            e.lsm_env.progress.bump();
                            std::panic::resume_unwind(panic)
                        }
                    }
                })
            })
        }));
        tasks.insert(StorageTask::Table(table), handle);
    }

    /// Stops and drains every maintenance and storage task (`Engine::drop`); no task is
    /// spawned after it.
    pub(crate) fn stop_tasks(&self) {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        for (_, mut task) in tasks.into_iter().flatten() {
            task.stop();
        }
        let storage = self
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        for (_, mut task) in storage.into_iter().flatten() {
            task.stop();
        }
    }

    /// Number of running maintenance tasks (tests).
    #[doc(hidden)]
    pub fn task_count(&self) -> usize {
        let storage = self
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, std::collections::BTreeMap::len);
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, std::collections::BTreeMap::len)
            + storage
    }

    /// Requests a rebuild of a projection (also clears `Failed`); its task rebuilds it through
    /// the handover. Not DDL.
    pub fn rebuild_projection(&self, p: ProjectionId) {
        if let Some(shared) = self.projection_state(p) {
            // Poisoned: nothing to rebuild for.
            let _ = self.request_sync_rebuild(RepId::Projection(p), &shared.rep);
        }
    }

    /// **Measurement only:** rewrites projection `p` now at the version horizon GC last pruned
    /// the authorities at (a generation swap, Phase 11 spec), whatever the rewrite rule says;
    /// waits for its task's maintenance mutex. Returns whether the swap installed. The heavy
    /// latency run forces one every second.
    #[doc(hidden)]
    pub fn rewrite_projection(&self, p: ProjectionId) -> bool {
        let Some(shared) = self.projection_state(p) else {
            return false;
        };
        let Some(mutex) = self.rep_mutex(RepId::Projection(p)) else {
            return false;
        };
        let _rank = locks::ranked(locks::rank::MAINTENANCE);
        let _guard = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let horizon = Timestamp::new(self.version_horizon.load(Ordering::Acquire));
        shared.rep.lifecycle() == Lifecycle::Attached
            && self.swap_projection(&shared, projection::SwapRequest::Rewrite(horizon))
    }

    /// Resets an index (its writer leaves the commit section); maintenance rebuilds it through
    /// the handover; clears `Failed`. Not DDL.
    pub fn rebuild_index(&self, i: IndexId) {
        self.request_rebuild(i);
    }

    /// Requests a compaction of a projection; its task performs it at its next step
    /// (a generation swap at `max(version horizon, T0)`, Phase 11).
    pub fn compact(&self, p: ProjectionId) {
        self.request_compaction(p);
    }

    /// Waits until `ts` is covered by projection `p`. Returns `false` at once when `ts` is below
    /// the coverage lower bound (permanent), above `visible_ts`, or the engine is poisoned.
    /// Without an executor it runs maintenance itself, waiting for a concurrent caller.
    ///
    /// # Panics
    ///
    /// Without an executor, if maintenance stops making progress while `ts` is coverable: an
    /// engine bug.
    pub fn wait_for_coverage(
        &self,
        p: ProjectionId,
        ts: Timestamp,
        timeout: std::time::Duration,
    ) -> bool {
        self.wait_until_covered(
            RepId::Projection(p),
            || {
                // A `Failed` projection is not rebuilt until requested: not coverable (code
                // review of items 6 and 7, finding 4).
                self.projection_state(p)
                    .filter(|s| s.rep.lifecycle() != Lifecycle::Failed)
                    .map(|s| s.rep.coverage(&self.locks, self.visible_ts()))
            },
            ts,
            timeout,
        )
    }

    /// [`EngineInner::wait_for_coverage`] for index `i`.
    ///
    /// # Panics
    ///
    /// As [`EngineInner::wait_for_coverage`].
    pub fn wait_for_index(&self, i: IndexId, ts: Timestamp, timeout: std::time::Duration) -> bool {
        self.wait_until_covered(
            RepId::Index(i),
            || {
                // A `Failed` index is not rebuilt until requested: not coverable.
                self.index_state(i)
                    .filter(|s| s.rep.lifecycle() != Lifecycle::Failed)
                    .map(|s| s.coverage(&self.locks, self.visible_ts()))
            },
            ts,
            timeout,
        )
    }

    /// `coverage` returns `None` for an unknown representation, else its coverage.
    fn wait_until_covered(
        &self,
        rep: RepId,
        coverage: impl Fn() -> Option<Option<nexdb_core::SnapshotInterval>>,
        ts: Timestamp,
        timeout: std::time::Duration,
    ) -> bool {
        let deadline = self.clock().now().saturating_add(timeout);
        let mut idle = 0;
        loop {
            if self.poisoned() || ts > self.visible_ts() {
                return false; // a future snapshot cannot be covered
            }
            let Some(coverage) = coverage() else {
                return false;
            };
            match coverage {
                Some(c) if c.contains(ts) => return true,
                Some(c) if ts < c.lower => return false,
                _ => {}
            }
            if self.background.load(Ordering::Acquire) {
                if self.clock().now() >= deadline {
                    return false;
                }
                std::thread::yield_now();
                continue;
            }
            match self.maintain_blocking(rep) {
                Step::Idle if self.backing_off(rep) => {
                    // A rebuild waits for its backoff (clock seam): idle until then.
                    if self.clock().now() >= deadline {
                        return false;
                    }
                    std::thread::yield_now();
                }
                Step::Idle => {
                    idle += 1;
                    assert!(
                        idle < 3,
                        "{rep:?} cannot cover {ts} although maintenance is idle"
                    );
                }
                _ => idle = 0,
            }
        }
    }

    /// Whether `rep`'s next rebuild attempt waits for its backoff deadline.
    fn backing_off(&self, rep: RepId) -> bool {
        let backoff = |ctl: &root::RepControl| {
            ctl.lifecycle() == Lifecycle::Registered
                && ctl.rebuilds() > 0
                && self.clock().now() < ctl.retry_at()
        };
        match rep {
            RepId::Projection(p) => self
                .projection_state(p)
                .is_some_and(|s| backoff(s.rep.control())),
            RepId::Index(i) => self
                .index_state(i)
                .is_some_and(|s| backoff(s.rep.control())),
        }
    }
}
