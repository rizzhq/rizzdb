//! The seeded executor (feature `testing`; docs/internals/storage-and-wal.md which narrows ADR-0011's
//! deterministic executor to background tasks): it holds the spawned tasks and runs their steps
//! only in [`SeededExecutor::run_until_idle`], on the calling thread, picking each step's task
//! among the ready ones with an RNG seeded by the test (from `RIZZDB_SEED` through the
//! `rizzdb-seed` crate), so an interleaving of maintenance tasks is reproducible from its seed.
//! Transaction drivers stay on OS threads and loom.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use rizzdb_sync::clock::{Clock, MonoTime};

use super::{Executor, Step, TaskHandle, TaskName, panic_message};

type Task = Box<dyn FnMut() -> Step + Send>;

/// `run_until_idle` gives up (panics) after this many steps: a task that never goes idle.
const STEP_LIMIT: u64 = 10_000_000;

/// One live task.
struct Entry {
    name: TaskName,
    /// `None` while its step runs.
    task: Option<Task>,
    /// Runs in the next `run_until_idle` round (spawned, woken, `Progress`, its timer passed).
    ready: bool,
    /// A wake arrived during its step.
    woken: bool,
    /// Stopped during its step: removed when it returns.
    stopped: bool,
    /// The earliest pending `wake_at`.
    timer: Option<MonoTime>,
}

struct State {
    tasks: BTreeMap<u64, Entry>,
    next_id: u64,
    /// SplitMix64 state.
    rng: u64,
    steps: u64,
    panics: Vec<String>,
    shutdown: bool,
}

impl State {
    /// The next pseudo-random number (SplitMix64).
    fn next(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

struct Shared {
    state: Mutex<State>,
    clock: Arc<dyn Clock>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An executor for deterministic tests (feature `testing`): spawned tasks run only in
/// [`SeededExecutor::run_until_idle`], on the calling thread, in an order drawn from its seed.
pub struct SeededExecutor {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for SeededExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeededExecutor")
            .field("tasks", &self.tasks())
            .finish_non_exhaustive()
    }
}

impl SeededExecutor {
    /// An executor whose order of steps is drawn from `seed` (a test passes the seed of
    /// `rizzdb_seed::history_seeds`, so `RIZZDB_SEED` reproduces it), and whose `wake_at` timers
    /// read `clock` (the engine's).
    pub fn new(seed: u64, clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(Shared {
                // lock: leaf (seeded executor state)
                state: Mutex::new(State {
                    tasks: BTreeMap::new(),
                    next_id: 0,
                    rng: seed,
                    steps: 0,
                    panics: Vec::new(),
                    shutdown: false,
                }),
                clock,
            }),
        })
    }

    /// Makes every task ready (as the pool's tick does), then steps a ready task picked at
    /// random until none is ready: a `Progress` step keeps its task ready, an `Idle` one parks
    /// it unless it was woken during the step (or its timer has passed), a `Done` one or a
    /// panic removes it. Returns the number of steps run.
    ///
    /// # Panics
    ///
    /// If the tasks are still ready after ten million steps (a task that never goes idle), or
    /// if called from inside one of its own steps.
    pub fn run_until_idle(&self) -> u64 {
        {
            let mut state = self.shared.lock();
            assert!(
                state.tasks.values().all(|e| e.task.is_some()),
                "run_until_idle called from inside a step"
            );
            for e in state.tasks.values_mut() {
                e.ready = true;
            }
        }
        let mut steps = 0;
        while self.step_one() {
            steps += 1;
            assert!(
                steps < STEP_LIMIT,
                "the tasks are still ready after {STEP_LIMIT} steps"
            );
        }
        steps
    }

    /// Runs at most `max_steps` steps of tasks that are currently ready (newly spawned, woken,
    /// returning `Step::Progress`, or whose `wake_at` timer has passed on the executor's clock),
    /// picking each step in seeded pseudo-random order without forcing parked `Idle` tasks ready
    /// (`ADR-0011`, `docs/internals/storage-and-wal.md`). Allows deterministic histories and crash tests to interleave
    /// bounded background work mid-compaction, mid-build, or mid-handover between foreground
    /// operations. Returns the number of steps actually run (`<= max_steps`).
    ///
    /// # Panics
    ///
    /// If called from inside one of its own steps.
    pub fn run_steps(&self, max_steps: u64) -> u64 {
        {
            let state = self.shared.lock();
            assert!(
                state.tasks.values().all(|e| e.task.is_some()),
                "run_steps called from inside a step"
            );
        }
        let mut steps = 0;
        while steps < max_steps && self.step_one() {
            steps += 1;
        }
        steps
    }

    fn step_one(&self) -> bool {
        let (id, mut task) = {
            let mut state = self.shared.lock();
            let now = self.shared.clock.now();
            for e in state.tasks.values_mut() {
                if e.timer.is_some_and(|t| t <= now) {
                    e.timer = None;
                    e.ready = true;
                }
            }
            let ready: Vec<u64> = state
                .tasks
                .iter()
                .filter(|(_, e)| e.ready)
                .map(|(id, _)| *id)
                .collect();
            if ready.is_empty() {
                return false;
            }
            let pick = usize::try_from(state.next() % ready.len() as u64).unwrap_or(0);
            let id = ready[pick];
            let e = state
                .tasks
                .get_mut(&id)
                .expect("picked among the live tasks");
            e.ready = false;
            e.woken = false;
            let task = e.task.take().expect("a ready task has its step");
            (id, task)
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut task));
        let mut state = self.shared.lock();
        state.steps += 1;
        let step = match result {
            Ok(step) => step,
            Err(panic) => {
                state.panics.push(panic_message(&*panic));
                Step::Done
            }
        };
        if let Some(e) = state.tasks.get_mut(&id) {
            if e.stopped || step == Step::Done {
                state.tasks.remove(&id);
                drop(state);
                drop(task);
            } else {
                e.task = Some(task);
                e.ready = step == Step::Progress || e.woken;
            }
        }
        true
    }

    /// Live tasks (a finished or stopped one has left).
    pub fn tasks(&self) -> usize {
        self.shared.lock().tasks.len()
    }

    /// The names of the live tasks, in spawn order.
    pub fn task_names(&self) -> Vec<TaskName> {
        self.shared.lock().tasks.values().map(|e| e.name).collect()
    }

    /// Steps run so far.
    pub fn steps(&self) -> u64 {
        self.shared.lock().steps
    }

    /// Panic messages of tasks that panicked (each such task was removed).
    pub fn panics(&self) -> Vec<String> {
        self.shared.lock().panics.clone()
    }
}

impl Executor for SeededExecutor {
    fn spawn(&self, name: TaskName, task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
        let id = {
            let mut state = self.shared.lock();
            if state.shutdown {
                drop(state);
                drop(task);
                return TaskHandle::new(|| {});
            }
            let id = state.next_id;
            state.next_id += 1;
            state.tasks.insert(
                id,
                Entry {
                    name,
                    task: Some(task),
                    ready: true,
                    woken: false,
                    stopped: false,
                    timer: None,
                },
            );
            id
        };
        let (stop, wake) = (Arc::downgrade(&self.shared), Arc::downgrade(&self.shared));
        TaskHandle::with_wake(
            move || {
                let Some(shared) = stop.upgrade() else {
                    return;
                };
                let mut state = shared.lock();
                let Some(e) = state.tasks.get_mut(&id) else {
                    return;
                };
                if e.task.is_some() {
                    let removed = state.tasks.remove(&id);
                    drop(state);
                    drop(removed);
                } else {
                    // Its step runs (on this thread): removed when it returns.
                    e.stopped = true;
                }
            },
            move |at| {
                let Some(shared) = wake.upgrade() else {
                    return;
                };
                let now = shared.clock.now();
                let mut state = shared.lock();
                let Some(e) = state.tasks.get_mut(&id) else {
                    return;
                };
                match at {
                    Some(t) if t > now => {
                        if e.timer.is_none_or(|cur| t < cur) {
                            e.timer = Some(t);
                        }
                    }
                    _ if e.task.is_none() => e.woken = true,
                    _ => e.ready = true,
                }
            },
        )
    }

    /// Drops every task and latches shutdown so subsequent `spawn` calls drop their task immediately.
    fn shutdown(&self) {
        let tasks = {
            let mut state = self.shared.lock();
            state.shutdown = true;
            std::mem::take(&mut state.tasks)
        };
        drop(tasks);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use rizzdb_sync::clock::SimClock;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A task that makes `n` steps of progress, then idles; it logs its tag at every step.
    fn counter(log: &Arc<Mutex<Vec<u8>>>, tag: u8, n: u32) -> Box<dyn FnMut() -> Step + Send> {
        let (log, left) = (log.clone(), AtomicU32::new(n));
        Box::new(move || {
            log.lock().unwrap().push(tag);
            if left.load(Ordering::Relaxed) == 0 {
                return Step::Idle;
            }
            left.fetch_sub(1, Ordering::Relaxed);
            Step::Progress
        })
    }

    fn order(seed: u64) -> Vec<u8> {
        let x = SeededExecutor::new(seed, SimClock::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        let _a = x.spawn(TaskName::Checkpoint, counter(&log, 0, 5));
        let _b = x.spawn(TaskName::WalSpare, counter(&log, 1, 5));
        assert_eq!(
            x.run_until_idle(),
            12,
            "5 progress steps and one idle step each"
        );
        log.lock().unwrap().clone()
    }

    /// The order of steps is the seed's: equal for equal seeds; some seed interleaves
    /// differently from another.
    #[test]
    fn the_seed_decides_the_order() {
        assert_eq!(order(7), order(7));
        assert!((0..16).any(|s| order(s) != order(7)), "the seed matters");
    }

    /// Idle tasks run again only when woken, at their timer, or at the next `run_until_idle`;
    /// a stopped or finished task leaves; a panic is recorded and removes the task.
    #[test]
    fn wakes_timers_stops_and_panics() {
        let clock = SimClock::new();
        let x = SeededExecutor::new(1, clock.clone());
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut a = x.spawn(TaskName::Checkpoint, counter(&log, 0, 0));
        let b = x.spawn(TaskName::WalSpare, counter(&log, 1, 0));
        let _c = x.spawn(TaskName::Checkpoint, Box::new(|| panic!("boom")));
        let _d = x.spawn(TaskName::Checkpoint, Box::new(|| Step::Done));
        assert_eq!(x.run_until_idle(), 4);
        assert_eq!((x.tasks(), x.panics()), (2, vec!["boom".to_owned()]));
        b.wake_at(MonoTime(10));
        a.stop();
        assert_eq!(x.tasks(), 1, "a stopped task leaves");
        clock.set(MonoTime(10));
        // The timer passed: b is ready (and every task is made ready anyway).
        assert_eq!(x.run_until_idle(), 1);
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 3, "{log:?}");
        assert_eq!(log[2], 1, "only b ran in the second round: {log:?}");
        assert_eq!(x.task_names(), vec![TaskName::WalSpare]);
    }

    /// `run_steps` advances at most `max_steps` ready steps, leaves in-progress tasks paused for
    /// foreground interleaving, and does not force parked `Idle` tasks ready until woken or
    /// their timer passes.
    #[test]
    fn run_steps_interleaves_bounded_steps_without_forcing_idle_tasks() {
        let clock = SimClock::new();
        let x = SeededExecutor::new(42, clock.clone());
        let log = Arc::new(Mutex::new(Vec::new()));
        let a = x.spawn(TaskName::Checkpoint, counter(&log, 10, 3));
        let _b = x.spawn(TaskName::WalSpare, counter(&log, 20, 0));
        assert_eq!(x.run_steps(2), 2);
        // Drain remaining ready steps without ticking parked idle tasks.
        let rest = x.run_steps(10);
        assert_eq!(2 + rest, 5, "3 progress + 1 idle for a, plus 1 idle for b");
        assert_eq!(x.run_steps(3), 0, "both tasks are now parked Idle");
        a.wake_at(MonoTime(50));
        assert_eq!(x.run_steps(1), 0, "timer has not passed yet");
        clock.set(MonoTime(50));
        assert_eq!(x.run_steps(1), 1, "due timer wakes only task a");
        assert_eq!(*log.lock().unwrap().last().unwrap(), 10);
    }
}
