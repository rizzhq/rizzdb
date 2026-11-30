//! `Engine::settle` (Phase 30b, ADR 0042 decision 6; spec "Settle"): runs until no task has
//! work. Without an executor the caller steps every task itself; with one, every task step
//! reports what it found ([`EngineInner::note_step`]) and settle waits until each live task's
//! last step found nothing to do after the last step that did work anywhere (a "work
//! generation"), waking the tasks that have not looked since.

use std::collections::BTreeMap;
use std::time::Duration;

use rizzdb_base::sync::{Condvar, Mutex, lock};
use rizzdb_core::{Error, Result};

use crate::clock::MonoTime;
use crate::{EngineInner, RepId, Step, StorageTask, TaskName};

/// How long a settle waits before it re-reads the clock and re-wakes tasks that found the
/// tree busy (real time; the deadline is the engine's clock).
const SLICE: Duration = Duration::from_millis(10);

/// What the tasks' last steps found (a leaf lock: taken after a step, with no lock held).
pub(crate) struct SettleState {
    state: Mutex<Steps>,
    /// Notified after every noted step.
    changed: Condvar,
}

impl Default for SettleState {
    fn default() -> Self {
        Self {
            state: Mutex::new(Steps::default()),
            changed: Condvar::new(),
        }
    }
}

#[derive(Default)]
struct Steps {
    /// Bumped by every step that did work (`Progress`).
    generation: u64,
    /// Steps noted (a settle waits for the next).
    steps: u64,
    /// Per task, the generation at which its last step found nothing to do; a task whose last
    /// step did work, or found its tree busy, has none.
    idle_at: BTreeMap<TaskName, u64>,
    /// Tasks whose step panicked (review of 30b, D2): the executor removed them, their
    /// handles stay in the engine's maps, and settle no longer waits for them.
    dead: std::collections::BTreeSet<TaskName>,
}

impl EngineInner {
    /// Phase 30b: notes what a step of background task `task` found (`busy`: another holder
    /// had its tree). Called by the task after its step, with no lock held.
    pub(crate) fn note_step(&self, task: TaskName, step: Step, busy: bool) {
        {
            let mut s = lock(&self.tasks.settle.state);
            s.steps += 1;
            match step {
                Step::Progress => {
                    s.generation += 1;
                    s.idle_at.remove(&task);
                }
                Step::Idle if !busy => {
                    let generation = s.generation;
                    s.idle_at.insert(task, generation);
                }
                Step::Idle | Step::Done => {
                    s.idle_at.remove(&task);
                }
            }
        }
        self.tasks.settle.changed.notify_all();
    }

    /// Runs a step of background task `task` (`step`, which notes itself); a panic is
    /// recorded as the task's background error ([`Error::TaskPanicked`], kept by later
    /// successes), the task is noted dead for `Engine::settle`, and the panic unwinds on to
    /// the executor, which ends the task (review of 30b, D2).
    pub(crate) fn guarded_step(&self, task: TaskName, step: impl FnOnce() -> Step) -> Step {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)) {
            Ok(step) => step,
            Err(panic) => {
                let message = crate::executor::panic_message(&*panic);
                self.record_failure(task, Error::TaskPanicked { message }, 0);
                {
                    let mut s = lock(&self.tasks.settle.state);
                    s.steps += 1;
                    s.idle_at.remove(&task);
                    s.dead.insert(task);
                }
                self.tasks.settle.changed.notify_all();
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// Runs until no background task has work (ADR 0042 decision 6): `Ok(true)` once every
    /// task's step finds nothing to do and none finds its tree busy, `Ok(false)` if `timeout`
    /// (the engine's clock) passes first. Without an executor it steps the tasks on the
    /// caller (index maintenance, storage, checkpoint, builds, WAL spares; GC stays the
    /// caller's); with one it wakes them and waits for them. The caller stops committing first,
    /// else new work keeps it busy until the timeout.
    ///
    /// # Errors
    ///
    /// `Closed` after the close, `Poisoned` for a poisoned engine; once settled, the first
    /// unresolved background failure ([`EngineInner::background_errors`]): a failing task
    /// that backs off has no work it can do now, but the engine is not settled.
    pub fn settle(&self, timeout: Duration) -> Result<bool> {
        let deadline = self.clock().now().saturating_add(timeout);
        if self.tasks.executor.is_none() {
            return self.settle_stepping(deadline);
        }
        let mut woken_at = None;
        loop {
            self.close.check()?;
            if self.poisoned() {
                return Err(Error::Poisoned);
            }
            let live = self.live_tasks();
            let (pending, generation, seen) = {
                let s = lock(&self.tasks.settle.state);
                let pending: Vec<TaskName> = live
                    .into_iter()
                    .filter(|t| !s.dead.contains(t) && s.idle_at.get(t) != Some(&s.generation))
                    .collect();
                (pending, s.generation, s.steps)
            };
            if pending.is_empty() {
                return self.settled();
            }
            if self.clock().now() >= deadline {
                return Ok(false);
            }
            // Wake the tasks that have not looked since the last work (again after a quiet
            // slice: a busy tree, or a wake the task consumed before this one arrived).
            if woken_at != Some((generation, seen)) {
                for task in &pending {
                    self.wake_task_named(*task);
                }
                woken_at = Some((generation, seen));
            }
            let s = lock(&self.tasks.settle.state);
            if s.steps == seen {
                let (s, timed_out) = self
                    .tasks
                    .settle
                    .changed
                    .wait_timeout(s, SLICE)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if timed_out.timed_out() && s.steps == seen {
                    woken_at = None;
                }
            }
        }
    }

    /// [`EngineInner::settle`] without an executor: rounds of every task's step on the
    /// caller until a round does no work and finds no tree busy.
    fn settle_stepping(&self, deadline: MonoTime) -> Result<bool> {
        loop {
            self.close.check()?;
            if self.poisoned() {
                return Err(Error::Poisoned);
            }
            let seen = self.lsm_env.progress.generation();
            let mut progress = self.wal_spare_step();
            let mut busy = false;
            for rep in self.rep_ids() {
                progress |= self.maintain_blocking(rep) == Step::Progress;
            }
            for lsm in self.storage_tables() {
                loop {
                    let (step, b) = self.storage_step_outcome(&lsm);
                    busy |= b;
                    if step != Step::Progress {
                        break;
                    }
                    progress = true;
                }
            }
            if self.has_storage_tables() {
                progress |= self.checkpoint_step() == Step::Progress;
            }
            for i in self.build_ids() {
                progress |= self.build_step(i) == Step::Progress;
            }
            if !progress && !busy {
                return self.settled();
            }
            if self.clock().now() >= deadline {
                return Ok(false);
            }
            if !progress {
                // Another holder runs a tree's work: wait for its progress.
                self.lsm_env.progress.wait_unchanged(seen, SLICE);
            }
        }
    }

    /// A settled engine's answer: the first unresolved background failure, else `true`.
    fn settled(&self) -> Result<bool> {
        match lock(&self.tasks.errors).first_error() {
            Some(e) => Err(e),
            None => Ok(true),
        }
    }

    /// The names of the tasks in the engine's maps (map locks: leaves, released on return).
    fn live_tasks(&self) -> Vec<TaskName> {
        let mut names: Vec<TaskName> = self
            .tasks
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|m| {
                m.keys()
                    .map(|RepId::Index(i)| TaskName::Index(*i))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(m) = self
            .tasks
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            names.extend(m.keys().map(|k| match *k {
                StorageTask::Table(t) => TaskName::Storage(t),
                StorageTask::Checkpoint => TaskName::Checkpoint,
                StorageTask::WalSpare => TaskName::WalSpare,
                StorageTask::Build(i) => TaskName::Build(i),
                StorageTask::Gc => TaskName::Gc,
            }));
        }
        names
    }

    /// Wakes the task named `task` (no lock held).
    fn wake_task_named(&self, task: TaskName) {
        let key = match task {
            TaskName::Index(i) => return self.wake_rep(RepId::Index(i), None),
            TaskName::Storage(t) => StorageTask::Table(t),
            TaskName::Checkpoint => StorageTask::Checkpoint,
            TaskName::WalSpare => StorageTask::WalSpare,
            TaskName::Build(i) => StorageTask::Build(i),
            TaskName::Gc => StorageTask::Gc,
        };
        self.wake_task(key);
    }
}
