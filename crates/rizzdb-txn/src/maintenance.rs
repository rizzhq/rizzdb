//! Maintenance: maintenance steps, the per-representation and
//! storage tasks, rebuilds and compaction requests, and the coverage waits.

use rizzdb_core::{IndexId, TableId, Timestamp};

use crate::{EngineInner, RepId, Step, StorageTask, TaskName, locks};
use rizzdb_sync::locks::ranked;

impl EngineInner {
    /// One maintenance round without an executor: advances every index, each under
    /// its own maintenance mutex; an index another caller (or its task) is maintaining is
    /// skipped. The only code that sets index bits. A maintenance entry point
    /// (`crate::close`): `Done` after the close.
    pub fn maintain(&self) -> Step {
        let mut progress = false;
        let build_ids = {
            let Ok(_gate) = self.close.enter() else {
                return Step::Done;
            };
            for rep in self.rep_ids() {
                progress |= self.maintain_one(rep) == Step::Progress;
            }
            // One step of each storage task and of the checkpoint task.
            let lsm = self.storage_tables();
            for table in &lsm {
                progress |= self.storage_step(table) == Step::Progress;
            }
            if !lsm.is_empty() {
                progress |= self.checkpoint_step() == Step::Progress;
            }
            self.build_ids()
        };
        // One step of each ordered-index build (outside `_gate` so follow-up DDL such as
        // `drop_index_with_failure` -> `TaskHandle::stop` never runs while `CloseState::gate`
        // is held).
        for i in build_ids {
            progress |= self.build_step(i) == Step::Progress;
        }
        if progress { Step::Progress } else { Step::Idle }
    }

    /// One maintenance step of one representation (a task step): `Idle` if
    /// another caller holds its maintenance mutex or nothing was to be done. A maintenance
    /// entry point (`crate::close`): `Done` after the close.
    pub fn maintain_one(&self, rep: RepId) -> Step {
        self.maintain_one_result(rep).unwrap_or(Step::Idle)
    }

    /// One maintenance step of one representation, returning any underlying I/O or storage error
    /// after recording its failure event and scheduling exponential backoff retry.
    pub(crate) fn maintain_one_result(&self, rep: RepId) -> rizzdb_core::Result<Step> {
        let Ok(_gate) = self.close.enter() else {
            return Ok(Step::Done);
        };
        let Some(mutex) = self.rep_mutex(rep) else {
            return Ok(Step::Done); // unknown representation
        };
        let RepId::Index(i) = rep;
        if self
            .task_retry_at(TaskName::Index(i))
            .is_some_and(|at| self.clock().now() < at)
        {
            return Ok(Step::Idle);
        }
        let (res, event, retry_at) = {
            let _rank = ranked(locks::rank::MAINTENANCE);
            let _guard = match mutex.try_lock() {
                Ok(guard) => guard,
                // A panicked step leaves every state consistent under its own lock; keep going.
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return Ok(Step::Idle),
            };
            self.maintain_locked(rep)
        };
        if let Some(ev) = event {
            self.send_event(&ev);
        }
        if let Some(at) = retry_at {
            self.wake_rep(rep, Some(at));
        }
        res
    }

    /// Like [`EngineInner::maintain_one`], but waits for a concurrent caller instead of
    /// returning `Idle`, so `Idle` always means a genuine step without progress.
    pub(crate) fn maintain_blocking(&self, rep: RepId) -> Step {
        let Ok(_gate) = self.close.enter() else {
            return Step::Done;
        };
        let Some(mutex) = self.rep_mutex(rep) else {
            return Step::Done;
        };
        let (res, event, retry_at) = {
            let _rank = ranked(locks::rank::MAINTENANCE);
            let _guard = mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.maintain_locked(rep)
        };
        if let Some(ev) = event {
            self.send_event(&ev);
        }
        if let Some(at) = retry_at {
            self.wake_rep(rep, Some(at));
        }
        res.unwrap_or(Step::Idle)
    }

    /// One step of `rep`; the caller holds its maintenance mutex.
    fn maintain_locked(
        &self,
        rep: RepId,
    ) -> (
        rizzdb_core::Result<Step>,
        Option<crate::Event>,
        Option<crate::MonoTime>,
    ) {
        rizzdb_sync::locks::assert_held(locks::rank::MAINTENANCE, "maintain_locked");
        let RepId::Index(i) = rep;
        let finish = |res: rizzdb_core::Result<bool>| match res {
            Ok(true) => {
                self.reconcile_memory_budget();
                self.lsm_env.progress.bump();
                (
                    Ok(Step::Progress),
                    self.note_success(TaskName::Index(i)),
                    None,
                )
            }
            Ok(false) => (Ok(Step::Idle), None, None),
            Err(e) => {
                let (ev, at) = self.note_failure_with_backoff(
                    TaskName::Index(i),
                    e.clone(),
                    self.config.rebuild_backoff,
                );
                (Err(e), Some(ev), Some(at))
            }
        };
        if let Some(live) = self.bitmap_segments.get(i) {
            let version_horizon = Timestamp::new(
                self.snapshots
                    .version_horizon
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            return finish(self.bitmap_segments.maintain_one(
                &live,
                self.vfs.as_ref(),
                &self.checkpoint.manifest,
                &self.lsm_env,
                version_horizon,
            ));
        }
        if let Some(live) = self.json_bitmaps.get(i) {
            let version_horizon = Timestamp::new(
                self.snapshots
                    .version_horizon
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            return finish(self.json_bitmaps.maintain_one(
                &live,
                self.vfs.as_ref(),
                &self.checkpoint.manifest,
                &self.lsm_env,
                version_horizon,
            ));
        }
        if let Some(live) = self.fts.get(i) {
            let version_horizon = Timestamp::new(
                self.snapshots
                    .version_horizon
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            return finish(self.fts.maintain_one(
                &live,
                self.vfs.as_ref(),
                &self.checkpoint.manifest,
                &self.lsm_env,
                version_horizon,
            ));
        }
        (Ok(Step::Idle), None, None)
    }

    /// The maintenance mutex of `rep` (map lock: a leaf).
    pub(crate) fn rep_mutex(
        &self,
        rep: RepId,
    ) -> Option<std::sync::Arc<rizzdb_sync::sync::EngineMutex<()>>> {
        self.reps
            .maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&rep)
            .cloned()
    }

    /// Every representation, in id order (map lock: a leaf).
    pub(crate) fn rep_ids(&self) -> Vec<RepId> {
        self.reps
            .maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Registers a new representation's maintenance mutex (before it is published).
    pub(crate) fn add_rep(&self, rep: RepId) {
        self.reps
            .maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(rep, std::sync::Arc::default());
    }

    /// Stops `rep`'s task and removes its maintenance mutex (on drop).
    pub(crate) fn remove_rep(&self, rep: RepId) {
        let task = self
            .tasks
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .and_then(|t| t.remove(&rep));
        if let Some(mut task) = task {
            self.close.assert_not_held();
            task.stop();
        }
        self.reps
            .maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&rep);
    }

    /// Spawns the maintenance task of `rep` if there is an executor and the engine is not
    /// being dropped. A task step is `weak.upgrade().map_or(Done, |e| e.maintain_one(rep))`.
    pub(crate) fn spawn_task(&self, rep: RepId) {
        let Some(executor) = &self.tasks.executor else {
            return;
        };
        let RepId::Index(i) = rep;
        let weak = self.tasks.weak.clone();
        crate::spawn_into(&self.tasks.tasks, rep, false, || {
            executor.spawn(
                TaskName::Index(i),
                Box::new(move || {
                    weak.upgrade().map_or(Step::Done, |e| {
                        e.guarded_step(TaskName::Index(i), |seen| {
                            let step = e.maintain_one(rep);
                            e.note_step(TaskName::Index(i), step, false, seen);
                            step
                        })
                    })
                }),
            )
        });
    }

    /// Spawns the storage task of LSM table `table` (and the checkpoint task with the first
    /// LSM table) if there is an executor and the engine is not being dropped.
    pub(crate) fn spawn_storage_task(&self, table: TableId) {
        let Some(executor) = &self.tasks.executor else {
            return;
        };
        let weak = self.tasks.weak.clone();
        crate::spawn_into(
            &self.tasks.storage_tasks,
            StorageTask::Checkpoint,
            true,
            || {
                executor.spawn(
                    TaskName::Checkpoint,
                    Box::new(move || {
                        weak.upgrade().map_or(Step::Done, |e| {
                            e.guarded_step(TaskName::Checkpoint, |seen| {
                                let step = e.checkpoint_task_step();
                                e.note_step(TaskName::Checkpoint, step, false, seen);
                                step
                            })
                        })
                    }),
                )
            },
        );
        let weak = self.tasks.weak.clone();
        crate::spawn_into(
            &self.tasks.storage_tasks,
            StorageTask::Table(table),
            false,
            || {
                executor.spawn(
                    TaskName::Storage(table),
                    Box::new(move || {
                        weak.upgrade().map_or(Step::Done, |e| {
                            e.guarded_step(TaskName::Storage(table), |seen| {
                                e.storage_task_step(table, seen)
                            })
                        })
                    }),
                    // (`storage_task_step` notes its step for `Engine::settle`.)
                )
            },
        );
    }

    /// Stops and removes the storage task of a reaped dropped table.
    pub(crate) fn remove_storage_task(&self, table: TableId) {
        let task = self
            .tasks
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .and_then(|t| t.remove(&StorageTask::Table(table)));
        if let Some(mut task) = task {
            self.close.assert_not_held();
            task.stop();
        }
    }

    /// One step of the checkpoint task.
    fn checkpoint_task_step(&self) -> Step {
        // From here on a commit crossing the WAL volume wakes the task again.
        self.tasks
            .checkpoint_woken
            .store(false, std::sync::atomic::Ordering::Release);
        // A panicking checkpoint step ends the task: it is marked dead, and the storage tasks
        // run the checkpoints it would have (agent code review of item 7).
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.checkpoint_step())) {
            Ok(step) => {
                // A checkpoint freezes and flushes outside the storage tasks; a failed one
                // retries at its backoff's end.
                self.wake_storage_news();
                if step == Step::Idle {
                    self.wake_task_at(StorageTask::Checkpoint, self.checkpoint_retry_at());
                }
                step
            }
            Err(panic) => {
                self.lsm_env
                    .counters
                    .checkpoint_task_dead
                    .store(true, std::sync::atomic::Ordering::Release);
                self.lsm_env.progress.bump();
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// One step of `table`'s storage task (`Done` once the table is gone); `seen` is the work
    /// generation it began at.
    fn storage_task_step(&self, table: TableId, seen: u64) -> Step {
        let Some(lsm) = self.storage_of(table) else {
            self.note_step(TaskName::Storage(table), Step::Done, false, seen);
            return Step::Done;
        };
        // A panicking step ends the task (the executor reports it); the table is marked so
        // stalled committers help instead of waiting for a task that never runs again (agent
        // code review of item 6).
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.storage_step_outcome(&lsm)
        })) {
            Ok((step, busy)) => {
                // A failed flush or compaction retries at its backoff's end.
                if step == Step::Idle {
                    self.wake_task_at(StorageTask::Table(table), self.storage_retry_at(&lsm));
                }
                self.note_step(TaskName::Storage(table), step, busy, seen);
                step
            }
            Err(panic) => {
                lsm.mark_task_dead();
                self.lsm_env.progress.bump();
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// Stops and drains every maintenance and storage task (`Engine::drop`); no task is
    /// spawned after it.
    pub(crate) fn stop_tasks(&self) {
        let tasks = self
            .tasks
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        for (_, mut task) in tasks.into_iter().flatten() {
            task.stop();
        }
        let storage = self
            .tasks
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
    #[cfg(feature = "testing")]
    pub fn task_count(&self) -> usize {
        let storage = self
            .tasks
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, std::collections::BTreeMap::len);
        self.tasks
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, std::collections::BTreeMap::len)
            + storage
    }

    /// Wakes the maintenance task for index `i`.
    pub fn rebuild_index(&self, i: IndexId) {
        self.wake_rep(RepId::Index(i), None);
    }

    /// Waits until `ts` is covered by index `i`. Returns `false` at once when `ts` is below the
    /// coverage lower bound (permanent), above `visible_ts`, or the engine is poisoned or closed.
    pub fn wait_for_index(&self, i: IndexId, ts: Timestamp, _timeout: std::time::Duration) -> bool {
        if self.poisoned() || self.close.is_closed() || ts > self.visible_ts() {
            return false;
        }
        let closed = || self.poisoned() || self.close.is_closed();
        if let Some(live) = self.bitmap_segments.get(i) {
            let Some(snap) = live.wait_ready(&closed) else {
                return false;
            };
            return snap.lower <= ts && ts <= self.visible_ts();
        }
        false
    }
}
