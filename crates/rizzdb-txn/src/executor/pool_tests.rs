//! Unit tests of the worker pool on the manual clock (Phase 30b test plan: tick, `wake_at`, wake
//! during a step, round robin; I1, I2). Time is a `SimClock`, so what runs is decided by the
//! clock's moves; real time only bounds the waits for the workers (`wait_idle`).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use rizzdb_base::clock::{MonoTime, SimClock};

use super::{PoolStats, WorkerPool};
use crate::executor::{Executor, Step, TaskName};

const TICK: Duration = Duration::from_millis(100);
/// A real-time bound of a wait for the workers (never reached when the test passes).
const WAIT: Duration = Duration::from_secs(30);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A task that counts its steps and is always idle.
fn idle_counter(count: &Arc<AtomicU32>) -> Box<dyn FnMut() -> Step + Send> {
    let c = count.clone();
    Box::new(move || {
        c.fetch_add(1, Ordering::SeqCst);
        Step::Idle
    })
}

fn settle(pool: &WorkerPool) {
    assert!(pool.wait_idle(WAIT), "the pool settles: {:?}", pool.stats());
}

/// I1 by the tick: a parked task runs once at spawn, then once per tick and not between.
#[test]
fn the_tick_wakes_every_parked_task_once_per_tick() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), TICK);
    let (a, b) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let _ha = pool.spawn(TaskName::Checkpoint, idle_counter(&a));
    let _hb = pool.spawn(TaskName::WalSpare, idle_counter(&b));
    settle(&pool);
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (1, 1));
    clock.advance(ms(99));
    settle(&pool);
    assert_eq!(
        (a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)),
        (1, 1),
        "no tick yet"
    );
    clock.advance(ms(1));
    settle(&pool);
    assert_eq!(
        (a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)),
        (2, 2),
        "the tick"
    );
    // A simulated second: ten ticks, ten steps each, whatever the size of the clock's moves.
    for _ in 0..40 {
        clock.advance(ms(25));
        settle(&pool);
    }
    assert_eq!(
        (a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)),
        (12, 12)
    );
    let stats = pool.stats();
    assert_eq!(
        (
            stats.tasks,
            stats.parked,
            stats.ready,
            stats.running,
            stats.steps
        ),
        (2, 2, 0, 0, 24)
    );
}

/// `wake_at`: the task runs once the clock reaches the time, not before; an earlier request
/// replaces a later one; a time already passed wakes at once.
#[test]
fn wake_at_runs_the_task_at_its_time() {
    let clock = SimClock::new();
    // A tick far away: only the timers run the task.
    let pool = WorkerPool::with_clock(1, clock.clone(), Duration::from_secs(3600));
    let n = Arc::new(AtomicU32::new(0));
    let h = pool.spawn(TaskName::Checkpoint, idle_counter(&n));
    settle(&pool);
    assert_eq!(n.load(Ordering::SeqCst), 1);
    h.wake_at(MonoTime(ms(50).as_nanos() as u64));
    h.wake_at(MonoTime(ms(30).as_nanos() as u64));
    assert_eq!(pool.stats().timers, 2);
    clock.advance(ms(29));
    settle(&pool);
    assert_eq!(n.load(Ordering::SeqCst), 1, "not before its time");
    clock.advance(ms(1));
    settle(&pool);
    assert_eq!(n.load(Ordering::SeqCst), 2, "at its time");
    clock.advance(ms(100));
    settle(&pool);
    assert_eq!(
        n.load(Ordering::SeqCst),
        2,
        "the later request was replaced by the earlier one"
    );
    assert_eq!(pool.stats().timers, 0);
    h.wake_at(MonoTime(0));
    settle(&pool);
    assert_eq!(n.load(Ordering::SeqCst), 3, "a passed time wakes at once");
    h.wake();
    settle(&pool);
    assert_eq!(n.load(Ordering::SeqCst), 4, "a wake runs it at once (I1)");
}

/// I1: a wake that arrives while the step runs makes the task run once more after it, although
/// that step returns `Idle`; I2: never two steps of the task at once.
#[test]
fn a_wake_during_a_step_runs_the_task_once_more() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), Duration::from_secs(3600));
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let n = Arc::new(AtomicU32::new(0));
    let in_step = Arc::new(AtomicBool::new(false));
    let (c, s) = (n.clone(), in_step.clone());
    let h = pool.spawn(
        TaskName::Checkpoint,
        Box::new(move || {
            assert!(!s.swap(true, Ordering::SeqCst), "I2");
            if c.fetch_add(1, Ordering::SeqCst) == 0 {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            s.store(false, Ordering::SeqCst);
            Step::Idle
        }),
    );
    entered.recv().unwrap();
    // The first step runs: wake it twice (one more step, not two).
    h.wake();
    h.wake();
    assert_eq!(pool.stats().running, 1);
    release.send(()).unwrap();
    settle(&pool);
    assert_eq!(
        n.load(Ordering::SeqCst),
        2,
        "one more step after the woken one"
    );
    assert_eq!(pool.stats().parked, 1);
}

/// Round robin: with one worker, two busy tasks alternate (a `Progress` task re-queues at the
/// tail), and a third that is woken gets its turn behind them.
#[test]
fn busy_tasks_take_turns() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(1, clock.clone(), Duration::from_secs(3600));
    let log = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Mutex::new(()));
    // Hold the worker in the first step until every task is spawned.
    let held = gate.lock().unwrap();
    let busy = |tag: u8, steps: u32| -> Box<dyn FnMut() -> Step + Send> {
        let (log, gate, left) = (log.clone(), gate.clone(), AtomicU32::new(steps));
        Box::new(move || {
            drop(gate.lock().unwrap());
            log.lock().unwrap().push(tag);
            if left.fetch_sub(1, Ordering::SeqCst) > 1 {
                Step::Progress
            } else {
                Step::Done
            }
        })
    };
    let _a = pool.spawn(TaskName::Checkpoint, busy(0, 4));
    let _b = pool.spawn(TaskName::WalSpare, busy(1, 4));
    let _c = pool.spawn(TaskName::Checkpoint, busy(2, 1));
    drop(held);
    settle(&pool);
    assert_eq!(*log.lock().unwrap(), vec![0, 1, 2, 0, 1, 0, 1, 0, 1]);
    assert_eq!(
        pool.stats(),
        PoolStats {
            steps: 9,
            ..PoolStats::default()
        },
        "finished tasks left the pool"
    );
}

/// Stopping: a parked task leaves at once with its timers; stopping a running task waits for
/// its step; a panicking task is recorded and leaves; the other tasks keep running.
#[test]
fn stops_and_panics_leave_no_task_behind() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), TICK);
    let (a, b) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut ha = pool.spawn(TaskName::Checkpoint, idle_counter(&a));
    let _hb = pool.spawn(TaskName::WalSpare, idle_counter(&b));
    let _panics = pool.spawn(TaskName::Checkpoint, Box::new(|| panic!("boom")));
    settle(&pool);
    ha.wake_at(MonoTime(ms(500).as_nanos() as u64));
    ha.stop();
    let stats = pool.stats();
    assert_eq!((stats.tasks, stats.timers), (1, 0), "{stats:?}");
    assert_eq!(pool.panics(), vec!["boom".to_owned()]);
    ha.wake();
    clock.advance(ms(100));
    settle(&pool);
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (1, 2));

    // A running task: `stop` returns only after its step.
    let (entered_tx, entered) = mpsc::channel::<()>();
    let finished = Arc::new(AtomicBool::new(false));
    let f = finished.clone();
    let mut hc = pool.spawn(
        TaskName::Checkpoint,
        Box::new(move || {
            entered_tx.send(()).unwrap();
            std::thread::sleep(ms(20));
            f.store(true, Ordering::SeqCst);
            Step::Progress
        }),
    );
    entered.recv().unwrap();
    hc.stop();
    assert!(finished.load(Ordering::SeqCst), "stop waited for the step");
    settle(&pool);
    assert_eq!(pool.stats().tasks, 1);
}

/// Shutdown joins the workers and drops every task; a spawn after it runs nothing.
#[test]
fn shutdown_drops_every_task() {
    let pool = WorkerPool::new(3);
    assert_eq!(pool.workers(), 3);
    let n = Arc::new(AtomicU32::new(0));
    let _h = pool.spawn(TaskName::Checkpoint, idle_counter(&n));
    pool.shutdown();
    assert_eq!(pool.stats().tasks, 0);
    let m = Arc::new(AtomicU32::new(0));
    let h = pool.spawn(TaskName::Checkpoint, idle_counter(&m));
    h.wake();
    assert_eq!((pool.stats().tasks, m.load(Ordering::SeqCst)), (0, 0));
}
