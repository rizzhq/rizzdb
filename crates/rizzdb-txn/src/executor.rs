//! Background execution (ADR-0011, ADR-0042). Engine code never spawns threads itself; it hands
//! named tasks to an [`Executor`]. The engine's own executor is the [`WorkerPool`] (ADR-0042
//! decision 2): a fixed set of threads that run ready tasks, park idle ones until a
//! [`TaskHandle::wake`], a [`TaskHandle::wake_at`] timer or the fallback tick. Deterministic
//! tests use no executor and call `Engine::maintain` directly, or (feature `testing`) the
//! `SeededExecutor`, which steps the ready tasks on the calling thread in a seeded order.

use rizzdb_core::{IndexId, TableId};

use crate::clock::MonoTime;

mod pool;
#[cfg(feature = "testing")]
mod seeded;
#[cfg(all(shuttle, not(loom), feature = "testing"))]
mod sim;

pub use pool::{DEFAULT_TICK, PoolStats, WorkerPool};
#[cfg(feature = "testing")]
pub use seeded::SeededExecutor;
#[cfg(all(shuttle, not(loom), feature = "testing"))]
pub use sim::{SimConfig, SimExecutor, SimReport, SimTime};

/// Result of one task step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Work was done; step again soon.
    Progress,
    /// Nothing to do right now: the task waits for a wake, a timer or the fallback tick.
    Idle,
    /// The task is finished.
    Done,
}

/// The name of a background task (ADR-0042): which of the engine's tasks it is. Several
/// engines on one executor give their tasks the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum TaskName {
    /// The maintenance task of a bitmap index.
    Index(IndexId),
    /// The storage task of an LSM table: flushes, merges, freezes, compactions.
    Storage(TableId),
    /// The engine's checkpoint task.
    Checkpoint,
    /// The task preparing preallocated WAL segments.
    WalSpare,
    /// The online build of an ordered index.
    Build(IndexId),
    /// Version garbage collection (ADR-0042 decision 3).
    Gc,
}

impl std::fmt::Display for TaskName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskName::Index(i) => write!(f, "index {i}"),
            TaskName::Storage(t) => write!(f, "storage of table {t}"),
            TaskName::Checkpoint => f.write_str("checkpoint"),
            TaskName::WalSpare => f.write_str("WAL spare"),
            TaskName::Build(i) => write!(f, "build of index {i}"),
            TaskName::Gc => f.write_str("GC"),
        }
    }
}

/// Runs tasks in the background.
pub trait Executor: Send + Sync {
    /// Runs `task` (named `name`) step by step until it returns [`Step::Done`], its handle is
    /// stopped, or the executor shuts down. A step that returns [`Step::Idle`] runs again
    /// after a wake of its handle (or the executor's own schedule).
    fn spawn(&self, name: TaskName, task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle;
    /// Stops all tasks and waits for them, except when called from one of its own threads.
    fn shutdown(&self);
    /// Number of background worker threads that can run concurrently with the calling thread
    /// (`0` for single-threaded / deterministic executors or calls from inside a worker thread).
    /// Callers must never block waiting on a spawned task when this returns `0`.
    fn concurrent_workers(&self) -> usize {
        0
    }
}

/// What a wake asks for: run the task now (`None`) or at a time of the executor's clock.
type WakeFn = dyn Fn(Option<MonoTime>) + Send + Sync;

/// A spawned task's handle: wakes it, or stops it (and waits for it). Stopping one task leaves
/// the executor's other tasks running, so one executor can serve several engines one after
/// another or at once. Dropping the handle neither stops nor wakes the task.
pub struct TaskHandle {
    stop: Option<Box<dyn FnOnce() + Send + Sync>>,
    wake: TaskWaker,
}

impl TaskHandle {
    /// A handle whose `stop` runs `stop` once and whose wakes do nothing (an executor that
    /// schedules its tasks itself).
    pub fn new(stop: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            stop: Some(Box::new(stop)),
            wake: TaskWaker(None),
        }
    }

    /// A handle whose `stop` runs `stop` once and whose wakes call `wake`: with `None` for
    /// [`TaskHandle::wake`], with the time for [`TaskHandle::wake_at`].
    pub fn with_wake(
        stop: impl FnOnce() + Send + Sync + 'static,
        wake: impl Fn(Option<MonoTime>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            stop: Some(Box::new(stop)),
            wake: TaskWaker(Some(std::sync::Arc::new(wake))),
        }
    }

    /// Makes the task run again soon: a parked task becomes ready; a running one runs once
    /// more after its step (ADR-0042 decision 2, I1). Nothing after `stop`.
    pub fn wake(&self) {
        self.wake.wake();
    }

    /// Makes the task run again once the executor's clock reaches `t` (at once if it has).
    pub fn wake_at(&self, t: MonoTime) {
        self.wake.wake_at(t);
    }

    /// Stops the task and waits for its step in progress (unless called from that step).
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }

    /// A waker of this task, to wake it with no map lock held (the pool's lock is a leaf).
    pub(crate) fn waker(&self) -> TaskWaker {
        self.wake.clone()
    }
}

impl std::fmt::Debug for TaskHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHandle")
            .field("running", &self.stop.is_some())
            .finish()
    }
}

/// The wake side of a [`TaskHandle`], cloned out of the engine's task maps.
#[derive(Clone, Default)]
pub(crate) struct TaskWaker(Option<std::sync::Arc<WakeFn>>);

impl TaskWaker {
    /// [`TaskHandle::wake`].
    pub(crate) fn wake(&self) {
        if let Some(w) = &self.0 {
            w(None);
        }
    }

    /// [`TaskHandle::wake_at`].
    pub(crate) fn wake_at(&self, t: MonoTime) {
        if let Some(w) = &self.0 {
            w(Some(t));
        }
    }
}

/// The message of a caught panic.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "task panicked".to_owned())
}

/// The state of a [`one_shot`] slot.
enum Slot<T> {
    Empty,
    Full(T),
    /// The sender left without sending.
    Closed,
}

/// The shared slot of a [`one_shot`] pair: engine locks (std normally, shuttle's under
/// `--cfg shuttle`), so a simulated receiver yields to the schedule instead of parking an OS
/// thread (ADR-0011).
struct OneShot<T> {
    // lock: leaf (one-shot result slot)
    slot: rizzdb_sync::sync::EngineMutex<Slot<T>>,
    filled: rizzdb_sync::sync::EngineCondvar,
}

/// The sending half of a [`one_shot`]; dropped without [`OneShotSender::send`], it closes the
/// slot.
pub(crate) struct OneShotSender<T>(std::sync::Arc<OneShot<T>>);

/// The receiving half of a [`one_shot`].
pub(crate) struct OneShotReceiver<T>(std::sync::Arc<OneShot<T>>);

/// Why [`OneShotReceiver::try_recv`] has no value.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TryRecv {
    /// Not sent yet.
    Empty,
    /// The sender left without sending.
    Closed,
}

/// A slot for one value from a spawned task to its waiter.
pub(crate) fn one_shot<T>() -> (OneShotSender<T>, OneShotReceiver<T>) {
    let shared = std::sync::Arc::new(OneShot {
        slot: rizzdb_sync::sync::EngineMutex::new(Slot::Empty),
        filled: rizzdb_sync::sync::EngineCondvar::new(),
    });
    (
        OneShotSender(std::sync::Arc::clone(&shared)),
        OneShotReceiver(shared),
    )
}

impl<T> OneShotSender<T> {
    /// Fills the slot and wakes the receiver.
    pub(crate) fn send(&self, value: T) {
        *rizzdb_sync::sync::engine_lock(&self.0.slot) = Slot::Full(value);
        self.0.filled.notify_all();
    }
}

impl<T> Drop for OneShotSender<T> {
    fn drop(&mut self) {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        if matches!(*slot, Slot::Empty) {
            *slot = Slot::Closed;
            drop(slot);
            self.0.filled.notify_all();
        }
    }
}

impl<T> OneShotReceiver<T> {
    /// The value once sent; `None` if the sender left without sending.
    pub(crate) fn recv(&self) -> Option<T> {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        loop {
            match std::mem::replace(&mut *slot, Slot::Closed) {
                Slot::Full(value) => return Some(value),
                Slot::Closed => return None,
                Slot::Empty => {
                    *slot = Slot::Empty;
                    slot = self
                        .0
                        .filled
                        .wait(slot)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }

    /// The value if already sent.
    pub(crate) fn try_recv(&self) -> Result<T, TryRecv> {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        match std::mem::replace(&mut *slot, Slot::Closed) {
            Slot::Full(value) => Ok(value),
            Slot::Closed => Err(TryRecv::Closed),
            Slot::Empty => {
                *slot = Slot::Empty;
                Err(TryRecv::Empty)
            }
        }
    }
}

/// Runs `tasks` concurrently across the calling thread and `executor`'s background workers
/// (ADR-0011), returning results in the exact input order.
///
/// Falls back to sequential inline execution when `executor` is `None`, reports `0` concurrent
/// workers (deterministic test executors, loom, or calls from inside a worker thread), or has
/// at most one task. If a spawned task is dropped without executing (e.g. concurrent shutdown),
/// its closure is executed inline on the calling thread.
pub(crate) fn run_parallel<T, F>(
    executor: Option<&dyn Executor>,
    name: TaskName,
    tasks: Vec<F>,
) -> rizzdb_core::Result<Vec<T>>
where
    T: Send + 'static,
    F: FnOnce() -> rizzdb_core::Result<T> + Send + 'static,
{
    let workers = executor.map_or(0, Executor::concurrent_workers);
    if workers == 0 || tasks.len() <= 1 {
        return tasks.into_iter().map(|f| f()).collect();
    }
    let executor = executor.expect("workers > 0 implies an executor");
    let mut iter = tasks.into_iter();
    let first = iter.next().expect("tasks.len() > 1");
    let mut pending = Vec::with_capacity(iter.len());
    for f in iter {
        let (tx, rx) = one_shot();
        // lock: leaf (one-shot task closure slot)
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(f)));
        let worker_slot = std::sync::Arc::clone(&slot);
        let _handle = executor.spawn(
            name,
            Box::new(move || {
                let task = worker_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(work) = task {
                    tx.send(work());
                }
                Step::Done
            }),
        );
        pending.push((rx, slot));
    }
    let mut out = Vec::with_capacity(pending.len() + 1);
    let mut first_err: Option<rizzdb_core::Error> = None;
    match first() {
        Ok(val) => out.push(val),
        Err(e) => first_err = Some(e),
    }
    for (rx, slot) in pending {
        // Work-stealing: if background workers are busy with other engine tasks and have not
        // started this shard yet, claim and execute it immediately on the calling thread instead
        // of blocking behind unrelated background work.
        let stolen = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let res = match stolen {
            Some(work) => work(),
            None => rx.recv().unwrap_or(Err(rizzdb_core::Error::Poisoned)),
        };
        match res {
            Ok(val) if first_err.is_none() => out.push(val),
            Ok(_) => {}
            Err(e) if first_err.is_none() => first_err = Some(e),
            Err(_) => {}
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(out)
}
