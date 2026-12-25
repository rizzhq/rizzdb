//! The worker pool (ADR-0042 decision 2): a fixed number of threads take ready tasks from one
//! queue. One mutex-protected state holds the ready queue, the parked tasks, a timer heap of
//! `(MonoTime, task)` and the tick's next time; workers wait on a condition variable.
//!
//! - A worker takes the queue's head, runs one step **outside the lock**, then re-queues the
//!   task at the tail (`Progress`: round robin, so one busy task delays another by at most
//!   `workers − 1` steps), parks it (`Idle`) or removes it (`Done`, a panic, or a stop).
//! - [`TaskHandle::wake`] makes a parked task ready; on a running task it sets a flag that turns
//!   the step's `Idle` into a re-queue (I1). [`TaskHandle::wake_at`] keeps the task's earliest
//!   timer; when the clock passes it, the task is woken.
//! - **The fallback tick** (`maintenance_tick`, [`DEFAULT_TICK`]) makes every parked task
//!   ready, so a missing wake costs latency, not liveness.
//! - A worker with an empty queue waits until the earliest of the timer heap's head and the
//!   next tick (or a notification). Time is the [`Clock`]'s: the pool registers with
//!   [`Clock::on_advance`], so a move of a test clock wakes the workers at once and timer
//!   tests are deterministic. Under a test clock the real-time wait only bounds a re-read.
//! - A task is in the ready queue at most once, and its step is taken out of the table while it
//!   runs, so at most one step of a task runs at a time (I2).
//! - The lock is a leaf: no step runs and nothing else is locked under it, and the engine takes
//!   it with none of its own locks held.
//!
//! The pool's mutex and condition variables go through the loom switch (`rizzdb_sync::sync`):
//! the loom model (`pool_loom.rs`) runs this code with two workers.

// The pool is the only engine code that spawns threads (ADR-0011 as amended by ADR-0042).
#![allow(clippy::disallowed_methods)]

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::time::Duration;

use rizzdb_sync::clock::{Clock, MonoTime, SystemClock};
use rizzdb_sync::sync::{Condvar, Mutex, MutexGuard, lock};

use super::{Executor, Step, TaskHandle, TaskName, panic_message};

/// The fallback tick of a pool built with [`WorkerPool::new`] (ADR-0042 decision 2; the
/// engine's `maintenance_tick` default).
pub const DEFAULT_TICK: Duration = Duration::from_millis(100);

type Task = Box<dyn FnMut() -> Step + Send>;
type TaskId = u64;

#[cfg(not(loom))]
type ThreadId = std::thread::ThreadId;
#[cfg(not(loom))]
fn current_thread() -> ThreadId {
    std::thread::current().id()
}
#[cfg(loom)]
type ThreadId = loom::thread::ThreadId;
#[cfg(loom)]
fn current_thread() -> ThreadId {
    loom::thread::current().id()
}

/// Where a task is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    /// In the ready queue (exactly once).
    Ready,
    /// A worker runs its step (the step is out of the table).
    Running(ThreadId),
    /// Waiting for a wake, a timer or the tick.
    Parked,
}

/// One live task.
struct Entry {
    /// `None` while it runs.
    task: Option<Task>,
    status: Status,
    /// A wake arrived while the step ran: an `Idle` step re-queues.
    woken: bool,
    /// Stopped while it ran: removed when the step returns.
    stopped: bool,
    /// The earliest pending `wake_at` (later requests are dropped: the step that runs at the
    /// earlier one asks again if it still has to wait).
    timer: Option<MonoTime>,
}

/// The pool's state (one mutex).
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
struct State {
    tasks: BTreeMap<TaskId, Entry>,
    ready: VecDeque<TaskId>,
    timers: BinaryHeap<Reverse<(MonoTime, TaskId)>>,
    next_id: TaskId,
    /// The tick's next time (set by the first worker that looks).
    next_tick: Option<MonoTime>,
    shutdown: bool,
    /// Steps run (statistics; criterion 3's count).
    steps: u64,
    /// Threads waiting on `Shared::done` (stoppers, idle waiters): notified only when some wait.
    done_waiters: usize,
    panics: Vec<String>,
    /// **Loom must-fail twin only:** a wake of a running task is dropped (the flag is not set).
    #[cfg(loom)]
    lose_wakes_while_running: bool,
}

/// What the workers and the handles share.
pub(super) struct Shared {
    state: Mutex<State>,
    /// Workers wait here for ready work, a timer, the tick or a clock move.
    work: Condvar,
    /// Stoppers and idle waiters wait here for a step to end or a task to leave.
    done: Condvar,
    clock: std::sync::Arc<dyn Clock>,
    /// `None`: no tick (the loom model, which shows that no wake is lost without it).
    tick: Option<Duration>,
}

impl Shared {
    pub(super) fn new(clock: std::sync::Arc<dyn Clock>, tick: Option<Duration>) -> Self {
        Self {
            state: Mutex::new(State {
                tasks: BTreeMap::new(),
                ready: VecDeque::new(),
                timers: BinaryHeap::new(),
                next_id: 0,
                next_tick: None,
                shutdown: false,
                steps: 0,
                done_waiters: 0,
                panics: Vec::new(),
                #[cfg(loom)]
                lose_wakes_while_running: false,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
            clock,
            tick,
        }
    }

    /// **Loom must-fail twin only:** drops every wake of a running task from now on.
    #[cfg(all(test, loom))]
    pub(super) fn lose_wakes_while_running(&self) {
        lock(&self.state).lose_wakes_while_running = true;
    }

    /// Adds a ready task; `None` after the shutdown (the task is dropped, with no lock held).
    pub(super) fn add(&self, _name: TaskName, task: Task) -> Option<TaskId> {
        let mut state = lock(&self.state);
        if state.shutdown {
            drop(state);
            drop(task);
            return None;
        }
        let id = state.next_id;
        state.next_id += 1;
        state.tasks.insert(
            id,
            Entry {
                task: Some(task),
                status: Status::Ready,
                woken: false,
                stopped: false,
                timer: None,
            },
        );
        state.ready.push_back(id);
        self.work.notify_one();
        Some(id)
    }

    /// Wakes task `id` now (`None`) or at `at`.
    pub(super) fn wake(&self, id: TaskId, at: Option<MonoTime>) {
        let mut state = lock(&self.state);
        if state.shutdown {
            return;
        }
        match at {
            Some(t) if t > self.clock.now() => {
                let Some(e) = state.tasks.get_mut(&id) else {
                    return;
                };
                if e.stopped || e.timer.is_some_and(|cur| cur <= t) {
                    return;
                }
                e.timer = Some(t);
                state.timers.push(Reverse((t, id)));
                // A waiting worker recomputes its deadline.
                self.work.notify_all();
            }
            _ => {
                if wake_entry(&mut state, id) {
                    self.work.notify_one();
                }
            }
        }
    }

    /// Stops task `id`: removes it at once unless it runs; a running step is waited for,
    /// unless it is the caller's own (the task stops itself, or a step stops it on its thread).
    pub(super) fn stop(&self, id: TaskId) {
        let me = current_thread();
        let mut state = lock(&self.state);
        let Some(e) = state.tasks.get_mut(&id) else {
            return;
        };
        e.stopped = true;
        match e.status {
            Status::Running(on) if on == me => {}
            Status::Running(_) => {
                state.done_waiters += 1;
                while state.tasks.contains_key(&id) {
                    state = self
                        .done
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                state.done_waiters -= 1;
            }
            Status::Ready | Status::Parked => {
                let task = remove(&mut state, id);
                drop(state);
                drop(task);
            }
        }
    }

    /// The worker loop: runs steps until the shutdown.
    pub(super) fn run_worker(&self) {
        let me = current_thread();
        let mut state = lock(&self.state);
        loop {
            if state.shutdown {
                return;
            }
            self.fire_due(&mut state);
            let Some(id) = state.ready.pop_front() else {
                state = self.wait_for_work(state);
                continue;
            };
            let Some(e) = state.tasks.get_mut(&id) else {
                debug_assert!(false, "engine bug: a ready task is not in the table");
                continue;
            };
            debug_assert_eq!(e.status, Status::Ready, "a queued task is ready");
            e.status = Status::Running(me);
            e.woken = false;
            let Some(mut task) = e.task.take() else {
                debug_assert!(false, "engine bug: a ready task without its step");
                continue;
            };
            drop(state);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut task));
            state = lock(&self.state);
            state.steps += 1;
            let dropped = self.finish_step(&mut state, id, task, result);
            if state.done_waiters > 0 {
                self.done.notify_all();
            }
            if dropped.is_some() {
                // A finished task's step (and what it captured) drops with no lock held.
                drop(state);
                drop(dropped);
                state = lock(&self.state);
            }
        }
    }

    /// After a step of `id`: re-queue, park or remove it. Returns the step if it is removed.
    fn finish_step(
        &self,
        state: &mut State,
        id: TaskId,
        task: Task,
        result: std::thread::Result<Step>,
    ) -> Option<Task> {
        let step = match result {
            Ok(step) => step,
            Err(panic) => {
                state.panics.push(panic_message(&*panic));
                Step::Done
            }
        };
        let Some(e) = state.tasks.get_mut(&id) else {
            debug_assert!(false, "engine bug: a running task left the table");
            return Some(task);
        };
        if e.stopped || step == Step::Done {
            drop(remove(state, id));
            return Some(task);
        }
        e.task = Some(task);
        if step == Step::Progress || e.woken {
            e.status = Status::Ready;
            e.woken = false;
            state.ready.push_back(id);
        } else {
            e.status = Status::Parked;
        }
        None
    }

    /// Wakes the tasks whose timer is due and, at the tick, every parked task.
    fn fire_due(&self, state: &mut State) {
        if state.timers.is_empty() && self.tick.is_none() {
            return;
        }
        let now = self.clock.now();
        let mut woke = false;
        while let Some(&Reverse((t, id))) = state.timers.peek() {
            if t > now {
                break;
            }
            state.timers.pop();
            // Only the task's current timer wakes it (an earlier request superseded a later).
            if let Some(e) = state.tasks.get_mut(&id)
                && e.timer == Some(t)
            {
                e.timer = None;
                woke |= wake_entry(state, id);
            }
        }
        if let Some(tick) = self.tick {
            let next = *state.next_tick.get_or_insert(now.saturating_add(tick));
            if now >= next {
                let parked: Vec<TaskId> = state
                    .tasks
                    .iter()
                    .filter(|(_, e)| e.status == Status::Parked)
                    .map(|(id, _)| *id)
                    .collect();
                for id in parked {
                    woke |= wake_entry(state, id);
                }
                state.next_tick = Some(now.saturating_add(tick));
            }
        }
        if woke {
            // The other workers take their share (they run when this one releases the lock).
            self.work.notify_all();
        }
    }

    /// Waits until the earliest of the next timer and the next tick, or a notification.
    fn wait_for_work<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let timer = state.timers.peek().map(|r| r.0.0);
        let deadline = match (timer, state.next_tick) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(deadline) = deadline else {
            return self
                .work
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        };
        let now = self.clock.now();
        if deadline <= now {
            return state;
        }
        self.work
            .wait_timeout(state, deadline.saturating_since(now))
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }

    /// Stops the workers (they finish their step) and takes every task that is not running,
    /// for the caller to drop with no lock held.
    pub(super) fn shutdown(&self) -> Vec<Task> {
        let mut state = lock(&self.state);
        state.shutdown = true;
        self.work.notify_all();
        let ids: Vec<TaskId> = state
            .tasks
            .iter()
            .filter(|(_, e)| !matches!(e.status, Status::Running(_)))
            .map(|(id, _)| *id)
            .collect();
        let tasks = ids
            .into_iter()
            .filter_map(|id| remove(&mut state, id))
            .collect();
        if state.done_waiters > 0 {
            self.done.notify_all();
        }
        tasks
    }

    /// Clock moves (a test clock): every worker re-reads the clock.
    fn clock_moved(&self) {
        let _state = lock(&self.state);
        self.work.notify_all();
    }

    fn stats(&self) -> PoolStats {
        let state = lock(&self.state);
        let count = |f: fn(&Status) -> bool| state.tasks.values().filter(|e| f(&e.status)).count();
        PoolStats {
            tasks: state.tasks.len(),
            ready: count(|s| *s == Status::Ready),
            parked: count(|s| *s == Status::Parked),
            running: count(|s| matches!(s, Status::Running(_))),
            timers: state.timers.len(),
            steps: state.steps,
        }
    }

    /// Whether nothing is ready or running and no timer or tick is due at the clock's time.
    #[cfg(all(feature = "testing", not(loom)))]
    fn idle(&self, state: &State) -> bool {
        let now = self.clock.now();
        state.ready.is_empty()
            && state
                .tasks
                .values()
                .all(|e| !matches!(e.status, Status::Running(_)))
            && state.timers.peek().is_none_or(|r| r.0.0 > now)
            && (self.tick.is_none() || state.next_tick.is_some_and(|t| t > now))
    }

    /// Waits (in real time, at most `timeout`) until the pool is idle at the clock's time.
    #[cfg(all(feature = "testing", not(loom)))]
    fn wait_idle(&self, timeout: Duration) -> bool {
        #[allow(clippy::disallowed_methods)] // a real-time bound of a test wait
        let deadline = std::time::Instant::now() + timeout;
        let mut state = lock(&self.state);
        state.done_waiters += 1;
        let idle = loop {
            // What a worker would fire now, so the wait cannot pass before the workers looked.
            self.fire_due(&mut state);
            if !state.ready.is_empty() {
                self.work.notify_all();
            }
            if self.idle(&state) {
                break true;
            }
            #[allow(clippy::disallowed_methods)] // a real-time bound of a test wait
            let now = std::time::Instant::now();
            if now >= deadline || state.shutdown {
                break self.idle(&state);
            }
            let slice = (deadline - now).min(Duration::from_millis(10));
            state = self
                .done
                .wait_timeout(state, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        };
        state.done_waiters -= 1;
        idle
    }
}

/// Makes a parked task ready (`true`: it joined the queue); marks a running one woken; nothing
/// for a ready, stopped or unknown one.
fn wake_entry(state: &mut State, id: TaskId) -> bool {
    #[cfg(loom)]
    let lose = state.lose_wakes_while_running;
    let Some(e) = state.tasks.get_mut(&id) else {
        return false;
    };
    if e.stopped {
        return false;
    }
    match e.status {
        Status::Parked => {
            e.status = Status::Ready;
            state.ready.push_back(id);
            true
        }
        Status::Running(_) => {
            #[cfg(loom)]
            if lose {
                return false;
            }
            e.woken = true;
            false
        }
        Status::Ready => false,
    }
}

/// Removes task `id` from the table, the queue and the timer heap ("the pool holds no finished
/// task"); returns its step if it was not running.
fn remove(state: &mut State, id: TaskId) -> Option<Task> {
    let e = state.tasks.remove(&id)?;
    if e.status == Status::Ready {
        state.ready.retain(|x| *x != id);
    }
    if e.timer.is_some() || !state.timers.is_empty() {
        state.timers.retain(|r| r.0.1 != id);
    }
    e.task
}

/// What a [`WorkerPool`] holds (statistics; ADR-0042 criterion 3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Live tasks (a finished or stopped one has left).
    pub tasks: usize,
    /// Of them, in the ready queue.
    pub ready: usize,
    /// Of them, parked (waiting for a wake, a timer or the tick).
    pub parked: usize,
    /// Of them, running a step.
    pub running: usize,
    /// Pending timers.
    pub timers: usize,
    /// Steps run since the pool started.
    pub steps: u64,
}

/// The engine's executor (ADR-0042 decision 2): `workers` threads take ready tasks from one
/// queue; an idle task parks until it is woken, its timer passes or the fallback tick. Keeps a
/// task's panic message instead of losing it; stops and joins its threads on shutdown or drop.
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub struct WorkerPool {
    shared: std::sync::Arc<Shared>,
    workers: usize,
    threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Registered with the clock (`Clock::on_advance`): a test clock's move wakes the workers.
    _clock_wake: std::sync::Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for WorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerPool")
            .field("workers", &self.workers)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

#[cfg(not(loom))]
// thread-local: whether this thread is a pool worker (a property of the thread).
thread_local! {
    static IN_WORKER_POOL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl WorkerPool {
    /// A pool of `workers` threads (at least one) on the system clock, with the
    /// [`DEFAULT_TICK`].
    pub fn new(workers: usize) -> std::sync::Arc<Self> {
        Self::with_clock(
            workers,
            std::sync::Arc::new(SystemClock::new()),
            DEFAULT_TICK,
        )
    }

    /// A pool of `workers` threads (at least one) whose timers and tick read `clock`; the tick
    /// wakes every parked task each `tick`.
    ///
    /// # Panics
    ///
    /// If the operating system refuses to start a thread.
    pub fn with_clock(
        workers: usize,
        clock: std::sync::Arc<dyn Clock>,
        tick: Duration,
    ) -> std::sync::Arc<Self> {
        let shared = std::sync::Arc::new(Shared::new(clock.clone(), Some(tick)));
        let weak = std::sync::Arc::downgrade(&shared);
        let clock_wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.clock_moved();
            }
        });
        clock.on_advance(std::sync::Arc::downgrade(&clock_wake));
        let workers = workers.max(1);
        let threads = (0..workers)
            .map(|i| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("rizzdb-maintenance-{i}"))
                    .spawn(move || {
                        #[cfg(not(loom))]
                        IN_WORKER_POOL.with(|f| f.set(true));
                        shared.run_worker();
                        #[cfg(not(loom))]
                        IN_WORKER_POOL.with(|f| f.set(false));
                    })
                    .expect("the operating system starts a maintenance worker")
            })
            .collect();
        std::sync::Arc::new(Self {
            shared,
            workers,
            // lock: leaf (pool thread join handles)
            threads: std::sync::Mutex::new(threads),
            _clock_wake: clock_wake,
        })
    }

    /// The number of worker threads.
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// Panic messages of tasks that panicked (each such task was removed).
    pub fn panics(&self) -> Vec<String> {
        lock(&self.shared.state).panics.clone()
    }

    /// What the pool holds now, and the steps run so far.
    pub fn stats(&self) -> PoolStats {
        self.shared.stats()
    }

    /// **Test support:** waits (at most `timeout` of real time) until no task is ready or
    /// running and no timer or tick is due at the clock's current time; returns whether that
    /// was reached. With a test clock the result does not depend on real time.
    #[cfg(all(feature = "testing", not(loom)))]
    #[doc(hidden)]
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        self.shared.wait_idle(timeout)
    }
}

impl Executor for WorkerPool {
    fn spawn(&self, name: TaskName, task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
        let Some(id) = self.shared.add(name, task) else {
            return TaskHandle::new(|| {});
        };
        let (stop, wake) = (
            std::sync::Arc::downgrade(&self.shared),
            std::sync::Arc::downgrade(&self.shared),
        );
        TaskHandle::with_wake(
            move || {
                if let Some(shared) = stop.upgrade() {
                    shared.stop(id);
                }
            },
            move |at| {
                if let Some(shared) = wake.upgrade() {
                    shared.wake(id, at);
                }
            },
        )
    }

    fn shutdown(&self) {
        let tasks = self.shared.shutdown();
        drop(tasks);
        let me = std::thread::current().id();
        let threads: Vec<_> = self
            .threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for t in threads {
            if t.thread().id() != me {
                let _ = t.join();
            }
        }
        // Steps that were running at the shutdown have ended: their tasks leave too.
        let rest = self.shared.shutdown();
        drop(rest);
    }

    fn concurrent_workers(&self) -> usize {
        #[cfg(loom)]
        {
            0
        }
        #[cfg(not(loom))]
        {
            if IN_WORKER_POOL.with(std::cell::Cell::get) {
                0
            } else {
                self.workers
            }
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(test, loom))]
#[path = "pool_loom.rs"]
mod loom_tests;

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
#[path = "pool_tests.rs"]
mod tests;
