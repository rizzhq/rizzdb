//! The simulation executor (`--cfg shuttle`, feature `testing`; ADR-0011): one seeded schedule
//! for every background task, every test driver and simulated time.
//!
//! Each spawned task and each driver is a shuttle fiber. Shuttle runs one fiber at a time and
//! switches only at synchronization points; under `--cfg shuttle` the engine's locks, condition
//! variables and atomics are shuttle's (`rizzdb_sync::sync`), so a fiber that blocks in the
//! engine yields to the schedule instead of parking an OS thread. The schedule is drawn from
//! one seed ([`SimExecutor::run`]), so a failing interleaving reproduces from `RIZZDB_SEED`.
//!
//! Time is a [`SimClock`] that only the executor's clock fiber moves. The [`QuiescentScheduler`]
//! runs that fiber only when no other fiber can run: then it moves the clock to the earliest
//! pending timer (a task's `wake_at`, its fallback tick, a driver's [`SimExecutor::sleep`], or
//! a bounded engine wait announced through [`Clock::before_wait`]) and wakes what was due. So
//! simulated time passes only while the whole system waits for it, and a wait for time that no
//! timer covers is reported as a deadlock with the seed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rizzdb_sync::clock::{Clock, MonoTime, SimClock};
use rizzdb_sync::sync::{Condvar, Mutex, MutexGuard};
use shuttle::scheduler::{RandomScheduler, Schedule, Scheduler, Task, TaskId};

use super::{DEFAULT_TICK, Executor, Step, TaskHandle, TaskName, panic_message};

type BoxedTask = Box<dyn FnMut() -> Step + Send>;

/// Settings of one simulated execution.
#[derive(Clone, Debug)]
pub struct SimConfig {
    /// The seed of the schedule (shuttle's choice of the next fiber) and of
    /// [`SimExecutor::random`].
    pub seed: u64,
    /// The fallback tick: an idle task runs again after this much simulated time without a
    /// wake (as the worker pool's tick).
    pub tick: Duration,
    /// Simulated time after which the run fails as a liveness defect (the system kept waiting
    /// for time without finishing).
    pub time_limit: Duration,
    /// Shuttle's step bound for the whole execution.
    pub max_steps: usize,
    /// Background workers the executor claims ([`Executor::concurrent_workers`]): with more
    /// than zero, `run_parallel` hands shards to spawned fibers.
    pub workers: usize,
}

impl SimConfig {
    /// Defaults for `seed`: the worker pool's tick, one hour of simulated time, ten million
    /// shuttle steps, two workers.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            tick: DEFAULT_TICK,
            time_limit: Duration::from_secs(3600),
            max_steps: 10_000_000,
            workers: 2,
        }
    }
}

/// One live task.
struct Entry {
    name: TaskName,
    /// Runs its next step as soon as the schedule picks its fiber.
    ready: bool,
    /// Its step runs.
    running: bool,
    /// A wake arrived during its step.
    woken: bool,
    /// Stopped: its fiber leaves at its next look.
    stopped: bool,
    /// The earliest pending `wake_at` or fallback tick.
    timer: Option<MonoTime>,
    /// `timer` is the fallback tick, not a `wake_at`.
    tick: bool,
    /// Its fiber (set when the fiber starts).
    fiber: Option<TaskId>,
}

struct State {
    tasks: BTreeMap<u64, Entry>,
    next_id: u64,
    /// Deadlines of drivers' sleeps and announced engine waits, with how many wait for each.
    waits: BTreeMap<MonoTime, usize>,
    /// The run is over: tasks leave, the clock fiber stops.
    shutdown: bool,
    steps: u64,
    progress: BTreeMap<&'static str, u64>,
    /// Clock rounds in a row that fired only fallback ticks, with no driver deadline or
    /// `wake_at` pending and no task step making progress.
    idle_rounds: u32,
    panics: Vec<String>,
    /// FNV-1a over the steps' task names and outcomes and the recorded events: equal for two
    /// runs of one seed.
    trace: u64,
    /// SplitMix64 state of [`SimExecutor::random`].
    rng: u64,
}

impl State {
    fn mix(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.trace ^= u64::from(*b);
            self.trace = self.trace.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    /// The earliest timer of a task that is not running, or wait deadline.
    fn next_timer(&self) -> Option<MonoTime> {
        let tasks = self
            .tasks
            .values()
            .filter(|e| !e.running && !e.ready)
            .filter_map(|e| e.timer);
        tasks.chain(self.waits.keys().copied()).min()
    }
}

struct Shared {
    config: SimConfig,
    // lock: leaf (simulation executor state; shuttle's under `--cfg shuttle`)
    state: Mutex<State>,
    changed: Condvar,
    clock: Arc<SimClock>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        rizzdb_sync::sync::lock(&self.state)
    }

    fn wait<'a>(&self, g: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait(g)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The simulation executor: see the module documentation. Built by [`SimExecutor::run`].
pub struct SimExecutor {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for SimExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimExecutor")
            .field("seed", &self.shared.config.seed)
            .finish_non_exhaustive()
    }
}

/// What one simulated execution observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimReport {
    /// Task steps run.
    pub steps: u64,
    /// The schedule's fingerprint (task steps and recorded events): equal for equal seeds.
    pub trace: u64,
    /// Steps that made progress, by kind of task (`storage`, `checkpoint`, `build`, ...).
    pub progress: BTreeMap<&'static str, u64>,
    /// Simulated time at the end.
    pub elapsed: Duration,
}

/// The engine's clock in a simulation: the executor's [`SimClock`], whose bounded waits
/// register a timer so the clock fiber moves time to their end.
#[derive(Debug)]
pub struct SimTime {
    shared: std::sync::Weak<Shared>,
    clock: Arc<SimClock>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

impl Clock for SimTime {
    fn now(&self) -> MonoTime {
        self.clock.now()
    }

    fn on_advance(&self, wake: std::sync::Weak<dyn Fn() + Send + Sync>) {
        self.clock.on_advance(wake);
    }

    /// Registers the wait's end as a timer (dropped once passed) and returns `max`: the
    /// waiter blocks on its condition variable until a notify or the clock's move to that end.
    fn before_wait(&self, max: Duration) -> Duration {
        if let Some(shared) = self.shared.upgrade() {
            let at = self.clock.now().saturating_add(max);
            *shared.lock().waits.entry(at).or_insert(0) += 1;
        }
        max
    }
}

/// Picks among the runnable fibers with `inner`, never the clock fiber while another can run.
pub struct QuiescentScheduler<S> {
    inner: S,
    /// The clock fiber's id (`usize::MAX` until it starts).
    clock_fiber: Arc<std::sync::atomic::AtomicUsize>,
}

impl<S: Scheduler> Scheduler for QuiescentScheduler<S> {
    fn new_execution(&mut self) -> Option<Schedule> {
        self.inner.new_execution()
    }

    fn next_task(
        &mut self,
        runnable: &[&Task],
        current: Option<TaskId>,
        is_yielding: bool,
    ) -> Option<TaskId> {
        let clock = self.clock_fiber.load(std::sync::atomic::Ordering::Relaxed);
        if runnable.len() > 1 {
            let others: Vec<&Task> = runnable
                .iter()
                .copied()
                .filter(|t| usize::from(t.id()) != clock)
                .collect();
            if others.len() < runnable.len() {
                return self.inner.next_task(&others, current, is_yielding);
            }
        }
        self.inner.next_task(runnable, current, is_yielding)
    }

    fn next_u64(&mut self) -> u64 {
        self.inner.next_u64()
    }
}

impl SimExecutor {
    /// Runs `body` as the main driver of one simulated execution of `config`, then shuts the
    /// executor down (stopping every task) and returns what the run observed. `body` builds
    /// its engine with [`SimExecutor::clock`] and `Maintenance::Executor`, spawns further
    /// drivers with [`SimExecutor::spawn_driver`], and must drop its engines before returning.
    ///
    /// # Panics
    ///
    /// When `body`, a driver or a task panics (a task's panic is re-raised at the end), when
    /// every fiber waits and no timer is pending (a deadlock), or when simulated time passes
    /// `config.time_limit`.
    pub fn run(
        config: SimConfig,
        body: impl Fn(&Arc<SimExecutor>) + Send + Sync + 'static,
    ) -> SimReport {
        let clock_fiber = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let scheduler = QuiescentScheduler {
            inner: RandomScheduler::new_from_seed(config.seed, 1),
            clock_fiber: clock_fiber.clone(),
        };
        let mut shuttle_config = shuttle::Config::new();
        shuttle_config.stack_size = 4 * 1024 * 1024;
        shuttle_config.max_steps = shuttle::MaxSteps::FailAfter(config.max_steps);
        // lock: leaf (the run's report, written once by the finished execution)
        let report = Arc::new(std::sync::Mutex::new(None));
        let out = report.clone();
        let runner = shuttle::Runner::new(scheduler, shuttle_config);
        let seed = config.seed;
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runner.run(move || {
                let sim = Arc::new(SimExecutor::new(config.clone()));
                let fiber_slot = clock_fiber.clone();
                let shared = sim.shared.clone();
                let clock = shuttle::thread::spawn(move || {
                    let me = shuttle::current::get_current_task().expect("inside shuttle");
                    fiber_slot.store(usize::from(me), std::sync::atomic::Ordering::Relaxed);
                    clock_loop(&shared);
                });
                body(&sim);
                sim.shutdown();
                clock.join().expect("the clock fiber");
                let state = sim.shared.lock();
                assert!(
                    state.panics.is_empty(),
                    "seed {}: background tasks panicked: {:?}",
                    sim.shared.config.seed,
                    state.panics
                );
                *out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SimReport {
                    steps: state.steps,
                    progress: state.progress.clone(),
                    trace: state.trace,
                    elapsed: Duration::from_nanos(sim.shared.clock.now().0),
                });
            })
        }));
        if let Err(panic) = run {
            let test = std::thread::current()
                .name()
                .unwrap_or("<test>")
                .rsplit("::")
                .next()
                .unwrap_or("<test>")
                .to_owned();
            eprintln!(
                "simulation failed: reproduce with RIZZDB_SEED={seed} RUSTFLAGS=\"--cfg shuttle\" \
                 CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib {test}"
            );
            std::panic::resume_unwind(panic);
        }
        let report = report
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        report.expect("the run finished")
    }

    fn new(config: SimConfig) -> Self {
        let rng = config.seed ^ 0x5eed_5eed_5eed_5eed;
        Self {
            shared: Arc::new(Shared {
                config,
                state: Mutex::new(State {
                    tasks: BTreeMap::new(),
                    next_id: 0,
                    waits: BTreeMap::new(),
                    shutdown: false,
                    steps: 0,
                    progress: BTreeMap::new(),
                    idle_rounds: 0,
                    panics: Vec::new(),
                    trace: 0xcbf2_9ce4_8422_2325,
                    rng,
                }),
                changed: Condvar::new(),
                clock: SimClock::new(),
            }),
        }
    }

    /// The engine's clock for this run (pass it as `EngineConfig::clock`).
    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(SimTime {
            shared: Arc::downgrade(&self.shared),
            clock: self.shared.clock.clone(),
        })
    }

    /// Simulated time now.
    pub fn now(&self) -> MonoTime {
        self.shared.clock.now()
    }

    /// The run's seed.
    pub fn seed(&self) -> u64 {
        self.shared.config.seed
    }

    /// A pseudo-random number from the run's seed, for the drivers' choices (shared by all
    /// drivers, so the schedule decides who draws which).
    pub fn random(&self) -> u64 {
        let mut state = self.shared.lock();
        state.rng = state.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Adds `event` to the run's fingerprint (a driver's observation: a commit's outcome, a
    /// read's result).
    pub fn record(&self, event: &str) {
        let mut state = self.shared.lock();
        state.mix(event.as_bytes());
        state.mix(&[0xff]);
    }

    /// Spawns a driver fiber running `f`; join it with the returned handle.
    pub fn spawn_driver<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> shuttle::thread::JoinHandle<T> {
        shuttle::thread::spawn(f)
    }

    /// Waits `d` of simulated time (a driver's think time).
    pub fn sleep(&self, d: Duration) {
        let at = self.shared.clock.now().saturating_add(d);
        let mut state = self.shared.lock();
        *state.waits.entry(at).or_insert(0) += 1;
        while self.shared.clock.now() < at {
            state = self.shared.wait(state);
        }
    }

    /// Steps run so far.
    pub fn steps(&self) -> u64 {
        self.shared.lock().steps
    }

    /// The names of the live tasks, in spawn order.
    pub fn task_names(&self) -> Vec<TaskName> {
        self.shared.lock().tasks.values().map(|e| e.name).collect()
    }
}

/// Clock rounds of fallback ticks only, without progress, that make a deadlock.
const IDLE_ROUNDS: u32 = 1000;

/// The clock fiber: whenever the schedule runs it (no other fiber can run), moves the clock
/// to the earliest pending timer and wakes what was due.
fn clock_loop(shared: &Arc<Shared>) {
    loop {
        let next = {
            let mut state = shared.lock();
            if state.shutdown && state.tasks.is_empty() {
                return;
            }
            let ticks_only = state.waits.is_empty()
                && state
                    .tasks
                    .values()
                    .all(|e| e.running || e.ready || e.timer.is_none() || e.tick);
            if ticks_only && !state.shutdown {
                state.idle_rounds += 1;
                assert!(
                    state.idle_rounds <= IDLE_ROUNDS,
                    "seed {}: deadlock: every driver waits with no deadline and the tasks only \
                     tick without progress ({IDLE_ROUNDS} rounds, at {:?})",
                    shared.config.seed,
                    Duration::from_nanos(shared.clock.now().0)
                );
            } else {
                state.idle_rounds = 0;
            }
            state.next_timer()
        };
        let Some(next) = next else {
            panic!(
                "seed {}: deadlock: every fiber waits and no timer is pending (at {:?})",
                shared.config.seed,
                Duration::from_nanos(shared.clock.now().0)
            );
        };
        let now = shared.clock.now();
        if next > now {
            assert!(
                Duration::from_nanos(next.0) <= shared.config.time_limit,
                "seed {}: liveness: simulated time passed {:?} without the run finishing",
                shared.config.seed,
                shared.config.time_limit
            );
            // Moves time and calls the engine's wake hooks (outside the state lock).
            shared.clock.set(next);
        }
        {
            let mut state = shared.lock();
            let now = shared.clock.now();
            state.waits.retain(|at, _| *at > now);
            for e in state.tasks.values_mut() {
                if !e.running && e.timer.is_some_and(|t| t <= now) {
                    e.timer = None;
                    e.ready = true;
                }
            }
        }
        shared.changed.notify_all();
        shuttle::thread::yield_now();
    }
}

/// The kind of a task, without its table or index.
fn kind(name: TaskName) -> &'static str {
    match name {
        TaskName::Index(_) => "index",
        TaskName::Storage(_) => "storage",
        TaskName::Checkpoint => "checkpoint",
        TaskName::WalSpare => "wal-spare",
        TaskName::Build(_) => "build",
        TaskName::Gc => "gc",
        TaskName::Scrub => "scrub",
    }
}

/// A task fiber: runs `task`'s steps as its entry asks until it is done or stopped.
fn task_loop(shared: &Arc<Shared>, id: u64, mut task: BoxedTask) {
    {
        let mut state = shared.lock();
        if let Some(e) = state.tasks.get_mut(&id) {
            e.fiber = shuttle::current::get_current_task();
        }
    }
    loop {
        {
            let mut state = shared.lock();
            loop {
                let Some(e) = state.tasks.get(&id) else {
                    return;
                };
                if e.stopped || state.shutdown {
                    state.tasks.remove(&id);
                    drop(state);
                    shared.changed.notify_all();
                    return;
                }
                if e.ready {
                    break;
                }
                state = shared.wait(state);
            }
            let e = state.tasks.get_mut(&id).expect("checked above");
            e.ready = false;
            e.woken = false;
            e.running = true;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut task));
        let mut state = shared.lock();
        state.steps += 1;
        let step = match result {
            Ok(step) => step,
            Err(panic) => {
                state.panics.push(panic_message(&*panic));
                Step::Done
            }
        };
        let name = state.tasks.get(&id).map(|e| e.name);
        if let Some(name) = name {
            state.mix(format!("{name}:{step:?}").as_bytes());
            if step == Step::Progress {
                *state.progress.entry(kind(name)).or_insert(0) += 1;
                state.idle_rounds = 0;
            }
        }
        let now = shared.clock.now();
        let tick = shared.config.tick;
        let Some(e) = state.tasks.get_mut(&id) else {
            return;
        };
        e.running = false;
        if e.stopped || step == Step::Done {
            state.tasks.remove(&id);
            drop(state);
            shared.changed.notify_all();
            return;
        }
        e.ready = step == Step::Progress || e.woken;
        if !e.ready {
            let tick_at = now.saturating_add(tick);
            if e.timer.is_none_or(|t| tick_at < t) {
                e.timer = Some(tick_at);
                e.tick = true;
            }
        }
        drop(state);
        shared.changed.notify_all();
        if step == Step::Progress {
            shuttle::thread::yield_now();
        }
    }
}

impl Executor for SimExecutor {
    fn spawn(&self, name: TaskName, task: BoxedTask) -> TaskHandle {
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
                    ready: true,
                    running: false,
                    woken: false,
                    stopped: false,
                    timer: None,
                    tick: false,
                    fiber: None,
                },
            );
            id
        };
        let fiber_shared = self.shared.clone();
        drop(shuttle::thread::spawn(move || {
            task_loop(&fiber_shared, id, task);
        }));
        let (stop, wake) = (Arc::downgrade(&self.shared), Arc::downgrade(&self.shared));
        TaskHandle::with_wake(
            move || {
                let Some(shared) = stop.upgrade() else {
                    return;
                };
                let me = shuttle::current::get_current_task();
                let mut state = shared.lock();
                let Some(e) = state.tasks.get_mut(&id) else {
                    return;
                };
                e.stopped = true;
                let own = e.fiber.is_some() && e.fiber == me;
                drop(state);
                shared.changed.notify_all();
                if own {
                    return;
                }
                // Waits for its step in progress: the fiber removes the entry when it leaves.
                let mut state = shared.lock();
                while state.tasks.contains_key(&id) {
                    state = shared.wait(state);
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
                            e.tick = false;
                        }
                        return;
                    }
                    _ if e.running => e.woken = true,
                    _ => e.ready = true,
                }
                drop(state);
                shared.changed.notify_all();
            },
        )
    }

    /// Stops every task and waits for their fibers to leave (except a caller's own).
    fn shutdown(&self) {
        let me = shuttle::current::get_current_task();
        let mut state = self.shared.lock();
        state.shutdown = true;
        drop(state);
        self.shared.changed.notify_all();
        let mut state = self.shared.lock();
        while state
            .tasks
            .values()
            .any(|e| e.fiber.is_none() || e.fiber != me)
        {
            state = self.shared.wait(state);
        }
    }

    fn concurrent_workers(&self) -> usize {
        let me = shuttle::current::get_current_task();
        if me.is_some() && self.shared.lock().tasks.values().any(|e| e.fiber == me) {
            0
        } else {
            self.shared.config.workers
        }
    }
}

/// Logical node identifier on [`SimNetwork`] (replication seam for deterministic multi-node
/// simulation; `ADR-0011`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SimNodeId(pub u16);

/// One in-flight simulated network packet delivered at `deliver_at` on [`SimExecutor`]'s clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimPacket {
    /// Sender node.
    pub from: SimNodeId,
    /// Destination node.
    pub to: SimNodeId,
    /// Simulated monotonic delivery time.
    pub deliver_at: MonoTime,
    /// Opaque framed payload bytes.
    pub payload: Vec<u8>,
}

struct NetState {
    queues: BTreeMap<SimNodeId, Vec<SimPacket>>,
    partitions: std::collections::BTreeSet<(SimNodeId, SimNodeId)>,
    drop_permille: u16,
    base_delay: Duration,
    max_jitter: Duration,
}

/// Deterministic in-memory simulated network attached to a [`SimExecutor`], giving future
/// replication protocols a seeded transport with partitions, packet drops, and bounded jitter
/// driven solely by `SimExecutor`'s clock and RNG (`ADR-0011`).
pub struct SimNetwork {
    sim: Arc<SimExecutor>,
    state: Mutex<NetState>,
}

impl SimNetwork {
    /// Creates a new simulated network driven by `sim`.
    #[must_use]
    pub fn new(sim: Arc<SimExecutor>) -> Self {
        Self {
            sim,
            state: Mutex::new(NetState {
                queues: BTreeMap::new(),
                partitions: std::collections::BTreeSet::new(),
                drop_permille: 0,
                base_delay: Duration::from_millis(1),
                max_jitter: Duration::from_millis(4),
            }),
        }
    }

    /// Configures packet-drop rate in permille (`0..=1000`) and delivery latency bounds.
    pub fn configure(&self, drop_permille: u16, base_delay: Duration, max_jitter: Duration) {
        let mut s = rizzdb_sync::sync::lock(&self.state);
        s.drop_permille = drop_permille.min(1000);
        s.base_delay = base_delay;
        s.max_jitter = max_jitter;
    }

    /// Cuts unidirectional delivery from `from` to `to` until [`Self::heal`].
    pub fn partition(&self, from: SimNodeId, to: SimNodeId) {
        rizzdb_sync::sync::lock(&self.state)
            .partitions
            .insert((from, to));
    }

    /// Restores unidirectional delivery from `from` to `to`.
    pub fn heal(&self, from: SimNodeId, to: SimNodeId) {
        rizzdb_sync::sync::lock(&self.state)
            .partitions
            .remove(&(from, to));
    }

    /// Heals all active partitions and restores full connectivity.
    pub fn heal_all(&self) {
        rizzdb_sync::sync::lock(&self.state).partitions.clear();
    }

    /// Enqueues a packet from `from` to `to` unless partitioned or dropped by the seeded RNG.
    /// Returns `true` if queued for delivery.
    pub fn send(&self, from: SimNodeId, to: SimNodeId, payload: Vec<u8>) -> bool {
        let mut s = rizzdb_sync::sync::lock(&self.state);
        if s.partitions.contains(&(from, to)) {
            self.sim.record("net_partition_drop");
            return false;
        }
        if s.drop_permille > 0 && (self.sim.random() % 1000) < u64::from(s.drop_permille) {
            self.sim.record("net_random_drop");
            return false;
        }
        let jitter_ns = if s.max_jitter.is_zero() {
            0
        } else {
            self.sim.random() % (s.max_jitter.as_nanos() as u64).max(1)
        };
        let delay = s.base_delay + Duration::from_nanos(jitter_ns);
        let delay_ns = u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX);
        let deliver_at = MonoTime(self.sim.now().0.saturating_add(delay_ns));
        s.queues.entry(to).or_default().push(SimPacket {
            from,
            to,
            deliver_at,
            payload,
        });
        true
    }

    /// Drains all packets addressed to `node` whose `deliver_at <= sim.now()`.
    pub fn recv_due(&self, node: SimNodeId) -> Vec<SimPacket> {
        let now = self.sim.now();
        let mut s = rizzdb_sync::sync::lock(&self.state);
        let Some(q) = s.queues.get_mut(&node) else {
            return Vec::new();
        };
        let mut due = Vec::new();
        let mut pending = Vec::new();
        for pkt in q.drain(..) {
            if pkt.deliver_at <= now {
                due.push(pkt);
            } else {
                pending.push(pkt);
            }
        }
        *q = pending;
        due.sort_by_key(|p| p.deliver_at);
        due
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Two counting tasks, a driver sleeping between wakes and a `wake_at` timer: the run's
    /// fingerprint is the seed's, and time moves only to pending timers.
    fn scenario(seed: u64) -> SimReport {
        SimExecutor::run(SimConfig::new(seed), |sim| {
            let left = Arc::new(AtomicU32::new(3));
            let l = left.clone();
            let a = sim.spawn(
                TaskName::Checkpoint,
                Box::new(move || {
                    if l.load(Ordering::Relaxed) == 0 {
                        return Step::Idle;
                    }
                    l.fetch_sub(1, Ordering::Relaxed);
                    Step::Progress
                }),
            );
            let mut b = sim.spawn(TaskName::WalSpare, Box::new(|| Step::Idle));
            let s = sim.clone();
            let driver = sim.spawn_driver(move || {
                for i in 0..3 {
                    s.sleep(Duration::from_millis(5));
                    s.record(&format!("woke {i}"));
                }
            });
            a.wake_at(MonoTime(2_000_000_000));
            driver.join().unwrap();
            sim.sleep(Duration::from_secs(3));
            assert!(sim.now() >= MonoTime(3_000_000_000));
            b.stop();
            assert_eq!(sim.task_names(), vec![TaskName::Checkpoint]);
            drop(a);
        })
    }

    #[test]
    fn shuttle_sim_executor_is_deterministic_per_seed() {
        let a = scenario(3);
        assert_eq!(a, scenario(3));
        assert!(a.steps >= 4, "{a:?}");
        assert!(
            (0..8).any(|s| scenario(s).trace != a.trace),
            "the seed decides the schedule"
        );
    }

    /// Two drivers each add one to a counter with a read and a separate write: whether an
    /// update is lost depends on the schedule alone, so a failing seed fails again, with the
    /// same message, and another seed passes.
    #[test]
    fn shuttle_sim_executor_reproduces_a_failing_schedule() {
        fn racy(seed: u64) -> Result<(), String> {
            std::panic::catch_unwind(|| {
                SimExecutor::run(SimConfig::new(seed), |sim| {
                    let counter = Arc::new(Mutex::new(0u64));
                    let drivers: Vec<_> = (0..2)
                        .map(|_| {
                            let c = counter.clone();
                            sim.spawn_driver(move || {
                                let seen = *rizzdb_sync::sync::lock(&c);
                                *rizzdb_sync::sync::lock(&c) = seen + 1;
                            })
                        })
                        .collect();
                    for d in drivers {
                        d.join().unwrap();
                    }
                    let n = *rizzdb_sync::sync::lock(&counter);
                    assert_eq!(n, 2, "lost update");
                });
            })
            .map_err(|p| panic_message(&*p))
        }
        let outcomes: Vec<_> = (0..32).map(racy).collect();
        let failing = outcomes
            .iter()
            .position(Result::is_err)
            .expect("some schedule loses an update");
        assert!(
            outcomes.iter().any(Result::is_ok),
            "some schedule keeps both"
        );
        assert_eq!(
            racy(failing as u64),
            outcomes[failing],
            "the seed reproduces it"
        );
    }

    #[test]
    #[should_panic(expected = "deadlock")]
    fn shuttle_sim_executor_reports_a_wait_no_timer_ends() {
        SimExecutor::run(SimConfig::new(1), |_sim| {
            let pair = Arc::new((Mutex::new(false), Condvar::new()));
            let g = rizzdb_sync::sync::lock(&pair.0);
            drop(pair.1.wait(g));
        });
    }

    /// A driver waits with no deadline while a task only ticks idle: a deadlock, not a run
    /// until the time limit.
    #[test]
    #[should_panic(expected = "tick without progress")]
    fn shuttle_sim_executor_reports_a_wait_only_idle_ticks_pass() {
        SimExecutor::run(SimConfig::new(1), |sim| {
            let _idle = sim.spawn(TaskName::Checkpoint, Box::new(|| Step::Idle));
            let pair = Arc::new((Mutex::new(false), Condvar::new()));
            let g = rizzdb_sync::sync::lock(&pair.0);
            drop(pair.1.wait(g));
        });
    }

    /// A task in a clock-bounded wait at shutdown: the clock keeps running until it leaves.
    #[test]
    fn shuttle_sim_executor_shutdown_drains_a_task_waiting_on_the_clock() {
        SimExecutor::run(SimConfig::new(2), |sim| {
            let s = sim.clone();
            let mut slept = false;
            let _t = sim.spawn(
                TaskName::Checkpoint,
                Box::new(move || {
                    if slept {
                        return Step::Done;
                    }
                    slept = true;
                    s.sleep(Duration::from_secs(1));
                    Step::Progress
                }),
            );
            shuttle::thread::yield_now();
        });
    }

    #[test]
    fn shuttle_sim_network_seam_delivers_and_heals_partitions() {
        let report_a = SimExecutor::run(SimConfig::new(11), |sim| {
            let net = SimNetwork::new(sim.clone());
            let n1 = SimNodeId(1);
            let n2 = SimNodeId(2);
            net.configure(0, Duration::from_millis(5), Duration::from_millis(5));
            assert!(net.send(n1, n2, b"hello".to_vec()));
            assert!(
                net.recv_due(n2).is_empty(),
                "packet must respect min latency"
            );
            sim.sleep(Duration::from_millis(15));
            let got = net.recv_due(n2);
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].from, n1);
            assert_eq!(got[0].payload, b"hello");

            net.partition(n1, n2);
            assert!(!net.send(n1, n2, b"dropped".to_vec()));
            sim.sleep(Duration::from_millis(20));
            assert!(net.recv_due(n2).is_empty());

            net.heal(n1, n2);
            assert!(net.send(n1, n2, b"healed".to_vec()));
            sim.sleep(Duration::from_millis(15));
            let after_heal = net.recv_due(n2);
            assert_eq!(after_heal.len(), 1);
            assert_eq!(after_heal[0].payload, b"healed");
        });
        let report_b = SimExecutor::run(SimConfig::new(11), |sim| {
            let net = SimNetwork::new(sim.clone());
            let n1 = SimNodeId(1);
            let n2 = SimNodeId(2);
            net.configure(0, Duration::from_millis(5), Duration::from_millis(5));
            assert!(net.send(n1, n2, b"hello".to_vec()));
            sim.sleep(Duration::from_millis(15));
            assert_eq!(net.recv_due(n2).len(), 1);
            net.partition(n1, n2);
            assert!(!net.send(n1, n2, b"dropped".to_vec()));
            sim.sleep(Duration::from_millis(20));
            assert!(net.recv_due(n2).is_empty());
            net.heal(n1, n2);
            assert!(net.send(n1, n2, b"healed".to_vec()));
            sim.sleep(Duration::from_millis(15));
            assert_eq!(net.recv_due(n2).len(), 1);
        });
        assert_eq!(report_a, report_b);
    }

    #[test]
    fn shuttle_sim_executor_and_sim_time_meet_contracts() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // `SimConfig::new` defaults to 2 workers; `sim.clock()` returns `SimTime`.
        SimExecutor::run(SimConfig::new(19), |sim| {
            // SimTime clock contract: monotonic, bounded before_wait, on_advance fires.
            let clock = sim.clock();
            let t0 = clock.now();
            assert_eq!(
                clock.before_wait(Duration::from_millis(5)),
                Duration::from_millis(5)
            );
            let wakes = Arc::new(AtomicUsize::new(0));
            let wakes_c = Arc::clone(&wakes);
            let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                wakes_c.fetch_add(1, Ordering::SeqCst);
            });
            clock.on_advance(Arc::downgrade(&hook));
            sim.sleep(Duration::from_millis(5));
            assert!(clock.now() >= t0.saturating_add(Duration::from_millis(5)));
            assert!(wakes.load(Ordering::SeqCst) >= 1);
            drop(hook);

            // SimExecutor::concurrent_workers reports `workers` outside a task fiber and 0 inside.
            assert_eq!(sim.concurrent_workers(), 2);
            let seen_inside = Arc::new(AtomicUsize::new(usize::MAX));
            let seen_inside_c = Arc::clone(&seen_inside);
            let sim_c = Arc::clone(sim);
            let h = sim.spawn(
                TaskName::Gc,
                Box::new(move || {
                    seen_inside_c.store(sim_c.concurrent_workers(), Ordering::SeqCst);
                    Step::Done
                }),
            );
            sim.sleep(Duration::from_millis(20));
            assert_eq!(seen_inside.load(Ordering::SeqCst), 0);
            drop(h);

            // Shutdown latches: post-shutdown spawn drops task immediately and never runs it.
            sim.shutdown();
            let dropped = Arc::new(AtomicBool::new(false));
            let ran = Arc::new(AtomicBool::new(false));
            struct DropSpy(Arc<AtomicBool>);
            impl Drop for DropSpy {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let spy = DropSpy(Arc::clone(&dropped));
            let ran_c = Arc::clone(&ran);
            let _dead = sim.spawn(
                TaskName::Gc,
                Box::new(move || {
                    let _keep = &spy;
                    ran_c.store(true, Ordering::SeqCst);
                    Step::Done
                }),
            );
            assert!(dropped.load(Ordering::SeqCst));
            assert!(!ran.load(Ordering::SeqCst));
        });
    }
}
