//! Parameterized contract suites for deterministic seams: `Clock`, `Executor`, and `EventSink`
//! (`ADR-0011`, `ADR-0017`, `docs/internals/storage-and-wal.md`, `ADR-0119`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use rizzdb_core::Error;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_sync::clock::{Clock, MonoTime, SimClock, SystemClock};
use rizzdb_txn::testing::SimHaltClock;
use rizzdb_txn::{
    Event, EventSink, Executor, SeededExecutor, StderrSink, Step, TaskName, WorkerPool,
};

/// Behavior every `Clock` implementation must satisfy: monotonic reads, bounded `before_wait`,
/// and safe `on_advance` hook registration/drop.
fn clock_common_contract(clock: &dyn Clock) {
    let t0 = clock.now();
    let t1 = clock.now();
    assert!(t1 >= t0, "clock must be monotonic: {t1:?} < {t0:?}");

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        hits_c.fetch_add(1, Ordering::SeqCst);
    });
    clock.on_advance(Arc::downgrade(&wake));
    let slice = clock.before_wait(Duration::from_millis(5));
    assert!(
        slice <= Duration::from_millis(5),
        "before_wait must never exceed requested max slice: {slice:?}"
    );
    let t2 = clock.now();
    assert!(t2 >= t1, "clock must remain monotonic after before_wait");
    drop(wake);
}

#[test]
fn clock_contract_system_sim_and_halt_clocks() {
    // 1. SystemClock
    let sys = SystemClock::new();
    clock_common_contract(&sys);
    assert_eq!(
        sys.before_wait(Duration::from_millis(7)),
        Duration::from_millis(7)
    );

    // 2. SimClock
    let sim = SimClock::new();
    clock_common_contract(&*sim);
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_c = Arc::clone(&wakes);
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        wakes_c.fetch_add(1, Ordering::SeqCst);
    });
    sim.on_advance(Arc::downgrade(&hook));
    sim.advance(Duration::from_millis(10));
    assert_eq!(sim.now(), MonoTime(10_000_000));
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    sim.set(MonoTime(25_000_000));
    assert_eq!(sim.now(), MonoTime(25_000_000));
    assert_eq!(wakes.load(Ordering::SeqCst), 2);
    drop(hook);
    sim.advance(Duration::from_millis(5));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        2,
        "dropped on_advance hook must not be invoked"
    );

    // 3. SimHaltClock (pre-halt and post-halt)
    let vfs = SimVfs::new(11);
    let halt_clock = SimHaltClock::with_step(vfs.clone(), Duration::from_secs(2));
    clock_common_contract(&*halt_clock);
    assert_eq!(
        halt_clock.before_wait(Duration::from_millis(9)),
        Duration::from_millis(9),
        "pre-halt SimHaltClock returns requested max slice"
    );
    let halt_wakes = Arc::new(AtomicUsize::new(0));
    let halt_wakes_c = Arc::clone(&halt_wakes);
    let h_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        halt_wakes_c.fetch_add(1, Ordering::SeqCst);
    });
    halt_clock.on_advance(Arc::downgrade(&h_hook));
    vfs.halt_after(0);
    let _ = vfs.list();
    assert!(vfs.halted());
    let before = halt_clock.now();
    assert_eq!(
        halt_clock.before_wait(Duration::from_secs(10)),
        Duration::ZERO,
        "post-halt SimHaltClock must advance without real-time sleep"
    );
    assert!(
        halt_clock.now() >= before.saturating_add(Duration::from_secs(2)),
        "post-halt before_wait must advance clock by halt_step"
    );
    assert_eq!(
        halt_wakes.load(Ordering::SeqCst),
        1,
        "post-halt before_wait must fire registered on_advance hooks"
    );
    drop(h_hook);
}

#[test]
fn executor_contract_worker_pool_and_seeded() {
    // --- SeededExecutor ---
    let clock = SimClock::new();
    let seeded = SeededExecutor::new(7, clock.clone());
    assert_eq!(seeded.concurrent_workers(), 0);

    // Wake-during-step must schedule a follow-up step rather than losing the wakeup.
    type WakeFn = Arc<dyn Fn() + Send + Sync>;
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_c = Arc::clone(&runs);
    let wake_slot: Arc<std::sync::Mutex<Option<WakeFn>>> = Arc::new(std::sync::Mutex::new(None));
    let wake_slot_c = Arc::clone(&wake_slot);
    let handle = seeded.spawn(
        TaskName::Gc,
        Box::new(move || {
            let n = runs_c.fetch_add(1, Ordering::SeqCst);
            if n == 0
                && let Some(w) = wake_slot_c.lock().unwrap().as_ref()
            {
                w();
            }
            Step::Idle
        }),
    );
    let h_arc = Arc::new(handle);
    let h_wake = Arc::clone(&h_arc);
    *wake_slot.lock().unwrap() = Some(Arc::new(move || h_wake.wake()));
    seeded.run_until_idle();
    assert_eq!(
        runs.load(Ordering::SeqCst),
        2,
        "SeededExecutor must not drop a wake arriving during a step"
    );
    *wake_slot.lock().unwrap() = None;
    drop(h_arc);

    // Shutdown latches: spawning after shutdown drops task immediately and never runs it.
    seeded.shutdown();
    let dropped_flag = Arc::new(AtomicBool::new(false));
    let ran_after_shutdown = Arc::new(AtomicBool::new(false));
    struct DropSpy(Arc<AtomicBool>);
    impl Drop for DropSpy {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let spy = DropSpy(Arc::clone(&dropped_flag));
    let ran_c = Arc::clone(&ran_after_shutdown);
    let _dead = seeded.spawn(
        TaskName::Gc,
        Box::new(move || {
            let _keep = &spy;
            ran_c.store(true, Ordering::SeqCst);
            Step::Done
        }),
    );
    assert!(
        dropped_flag.load(Ordering::SeqCst),
        "SeededExecutor::spawn after shutdown must drop the task immediately"
    );
    seeded.run_until_idle();
    assert!(
        !ran_after_shutdown.load(Ordering::SeqCst),
        "task spawned after shutdown must never execute"
    );

    // --- WorkerPool ---
    let pool = WorkerPool::new(2);
    assert_eq!(
        pool.concurrent_workers(),
        2,
        "WorkerPool::concurrent_workers outside pool must report worker count"
    );

    // Inside a pool worker thread, `concurrent_workers()` must return 0 to prevent re-entrant deadlock.
    let seen_inside = Arc::new(AtomicUsize::new(usize::MAX));
    let seen_inside_c = Arc::clone(&seen_inside);
    let pool_for_task = Arc::clone(&pool);
    let worker_handle = pool.spawn(
        TaskName::Gc,
        Box::new(move || {
            seen_inside_c.store(pool_for_task.concurrent_workers(), Ordering::SeqCst);
            Step::Done
        }),
    );
    assert!(pool.wait_idle(Duration::from_secs(5)));
    assert_eq!(
        seen_inside.load(Ordering::SeqCst),
        0,
        "WorkerPool::concurrent_workers inside a pool worker must return 0"
    );
    drop(worker_handle);

    // Shutdown latches on WorkerPool: post-shutdown spawn drops task immediately.
    pool.shutdown();
    let pool_dropped = Arc::new(AtomicBool::new(false));
    let pool_ran = Arc::new(AtomicBool::new(false));
    let spy2 = DropSpy(Arc::clone(&pool_dropped));
    let pool_ran_c = Arc::clone(&pool_ran);
    let _dead2 = pool.spawn(
        TaskName::Gc,
        Box::new(move || {
            let _keep = &spy2;
            pool_ran_c.store(true, Ordering::SeqCst);
            Step::Done
        }),
    );
    assert!(
        pool_dropped.load(Ordering::SeqCst),
        "WorkerPool::spawn after shutdown must drop the task immediately"
    );
    assert!(!pool_ran.load(Ordering::SeqCst));
}

#[test]
fn event_sink_contract_stderr_sink() {
    fn assert_send_sync<T: EventSink + Send + Sync>() {}
    assert_send_sync::<StderrSink>();

    let sink = StderrSink;
    let events = [
        Event::Closed { error: None },
        Event::Closed {
            error: Some(Error::Closed),
        },
        Event::TaskFailed {
            task: TaskName::Gc,
            error: Error::Closed,
            failures: 1,
        },
        Event::TaskRecovered {
            task: TaskName::Gc,
            failures: 1,
        },
        Event::ScrubCorruption {
            file: "000001.run".to_owned(),
            detail: "contract test".to_owned(),
        },
    ];
    for ev in &events {
        sink.event(ev);
    }
    assert!(events[0].line().is_none());
    for ev in &events[1..] {
        assert!(ev.line().is_some(), "non-silent event must format a line");
    }
}
