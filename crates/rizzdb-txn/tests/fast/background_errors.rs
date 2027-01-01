//! Background error reporting (docs/internals/storage-and-wal.md I3): a failing background step records
//! its error before it returns; `background_errors()` names the task and the error; a write
//! stalled by the failure returns it as `WriteStalled`'s cause; a later successful step of the
//! same task clears it; the event sink sees the failure and the recovery. One test per task
//! that can fail: flush, compaction, checkpoint, WAL spare making. GC cannot fail (`gc`
//! returns no error). Time is a `SimClock`.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // a stalled committer's thread

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use rizzdb_log::SimVfs;
use rizzdb_txn::{
    Engine, EngineConfig, Event, EventSink, LsmConfig, Maintenance, RowStorage, SimClock, TaskName,
    WalPreallocation, WorkerPool,
};

const TICK: Duration = Duration::from_millis(100);
const STALL: Duration = Duration::from_secs(1);
/// A real-time bound of a wait for the workers (never reached when the test passes).
const WAIT: Duration = Duration::from_secs(60);

/// Records every event.
#[derive(Default)]
struct Events(Mutex<Vec<Event>>);

impl EventSink for Events {
    fn event(&self, e: &Event) {
        self.0.lock().unwrap().push(e.clone());
    }
}

impl Events {
    fn failed(&self, task: TaskName) -> usize {
        let events = self.0.lock().unwrap();
        events
            .iter()
            .filter(|e| matches!(e, Event::TaskFailed { task: t, .. } if *t == task))
            .count()
    }

    fn recovered(&self, task: TaskName) -> bool {
        let events = self.0.lock().unwrap();
        events
            .iter()
            .any(|e| matches!(e, Event::TaskRecovered { task: t, .. } if *t == task))
    }
}

fn items() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("items"),
        columns: vec![col("k"), col("cat")],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn config(clock: &Arc<SimClock>, events: &Arc<Events>, maintenance: Maintenance) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance,
        clock: clock.clone(),
        events: events.clone(),
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            l0_trigger: 2,
            stall_timeout: STALL,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(2_048),
        ..EngineConfig::default()
    }
}

fn insert(e: &Engine, t: TableId, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k % 7)]))
            .unwrap();
    }
    tx.commit().unwrap();
}

/// The recorded error of `task`, if any.
fn recorded(e: &Engine, task: TaskName) -> Option<(Error, u32)> {
    e.background_errors()
        .into_iter()
        .find(|b| b.task == task)
        .map(|b| (b.error, b.failures))
}

/// Commits one row on another thread once `stalled` holds for the engine, waits until it
/// stalls, moves the clock past `stall_timeout` and returns the commit's error.
fn stalled_commit(e: &Arc<Engine>, clock: &SimClock, t: TableId) -> Error {
    let stalls = e.lsm_stats().stalls;
    let e2 = e.clone();
    let committer = std::thread::spawn(move || {
        let mut tx = e2.begin();
        tx.insert(t, Row::new(vec![Value::Int64(-1), Value::Int64(0)]))
            .unwrap();
        tx.commit()
    });
    while e.lsm_stats().stalls == stalls {
        std::thread::sleep(Duration::from_millis(1));
    }
    while !committer.is_finished() {
        clock.advance(STALL * 2);
        std::thread::sleep(Duration::from_millis(1));
    }
    committer.join().unwrap().unwrap_err()
}

/// The flush: the storage task's failing flush (component files fail their sync) is recorded
/// under `Storage(t)` with its `Io`; a committer stalled by the frozen memtables it leaves
/// fails with `WriteStalled` whose cause is that error; once the fault is gone the retried
/// flush clears it.
#[test]
fn a_failing_flush_is_recorded_returned_as_the_stall_cause_and_cleared() {
    let clock = SimClock::new();
    let events = Arc::new(Events::default());
    let pool = WorkerPool::with_clock(2, clock.clone(), TICK);
    let vfs = SimVfs::new(1);
    let e = Arc::new(
        Engine::create(
            Arc::new(vfs.clone()),
            config(&clock, &events, Maintenance::Executor(pool.clone())),
        )
        .unwrap(),
    );
    let (t, _) = e.create_table(items()).unwrap();
    e.checkpoint().unwrap(); // an entry: flushes install durably
    vfs.fail_syncs_matching("0000");
    let task = TaskName::Storage(t);
    let mut k = 0;
    while e.lsm_status(t).unwrap().frozen < 2 {
        assert!(k < 2_000, "two memtables froze");
        insert(&e, t, k..k + 1);
        k += 1;
        assert!(pool.wait_idle(WAIT));
    }
    let (error, failures) = recorded(&e, task).expect("the flush failure is recorded");
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert!(failures >= 1);
    assert!(events.failed(task) >= 1, "the sink saw the failure");
    let err = stalled_commit(&e, &clock, t);
    let Error::WriteStalled(s) = &err else {
        panic!("{err:?}");
    };
    let (table, cause) = (&s.table, &s.cause);
    assert_eq!(*table, t);
    assert!(
        matches!(cause.as_deref(), Some(Error::Io(_))),
        "the cause is the flush's error: {err}"
    );
    vfs.clear_faults();
    clock.advance(Duration::from_secs(60));
    assert!(pool.wait_idle(WAIT));
    for _ in 0..20 {
        clock.advance(TICK);
        assert!(pool.wait_idle(WAIT));
    }
    assert_eq!(e.lsm_status(t).unwrap().frozen, 0, "flushed");
    assert_eq!(recorded(&e, task), None, "a later success clears it");
    assert!(events.recovered(task));
}

/// The compaction (no executor, `maintain_storage`): a compaction whose outputs fail is
/// recorded under `Storage(t)`; a stalled committer's cause is it; the next successful step
/// clears it.
#[test]
fn a_failing_compaction_is_recorded_returned_as_the_stall_cause_and_cleared() {
    let clock = SimClock::new();
    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(2);
    let e = Arc::new(
        Engine::create(
            Arc::new(vfs.clone()),
            config(&clock, &events, Maintenance::Manual),
        )
        .unwrap(),
    );
    let (t, _) = e.create_table(items()).unwrap();
    e.checkpoint().unwrap();
    // Two level-0 runs with interleaved keys: a merge, not a trivial move.
    for round in 0..2 {
        let mut tx = e.begin();
        for j in 0..20 {
            let k = j * 2 + round;
            tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k % 7)]))
                .unwrap();
        }
        tx.commit().unwrap();
        e.lsm_freeze(t).unwrap();
        while e.lsm_flush(t).unwrap() {}
    }
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 2);
    let mut k = 100;
    vfs.fail_syncs_matching("0000");
    e.maintain_storage();
    let task = TaskName::Storage(t);
    let (error, _) = recorded(&e, task).expect("the compaction failure is recorded");
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    let compactions = e.lsm_stats().compactions;
    assert!(events.failed(task) >= 1);
    // Two frozen memtables stall the next commit; its help flush fails too.
    while e.lsm_status(t).unwrap().frozen < 2 {
        assert!(k < 1_000, "two memtables froze");
        insert(&e, t, k..k + 5);
        e.lsm_freeze(t).unwrap();
        k += 5;
    }
    let err = stalled_commit(&e, &clock, t);
    assert!(
        matches!(&err, Error::WriteStalled(s) if matches!(s.cause.as_deref(), Some(Error::Io(_)))),
        "{err:?}"
    );
    vfs.clear_faults();
    clock.advance(Duration::from_secs(60));
    while e.maintain_storage() {}
    assert!(
        e.lsm_stats().compactions > compactions,
        "{:?}",
        e.lsm_stats()
    );
    assert_eq!(recorded(&e, task), None, "a later success clears it");
    assert!(events.recovered(task));
}

/// The checkpoint task's step (no executor: `maintain_storage` runs it): a failing checkpoint
/// is recorded under `Checkpoint`; the retry after the backoff clears it.
#[test]
fn a_failing_checkpoint_is_recorded_and_cleared() {
    let clock = SimClock::new();
    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(3);
    let mut cfg = config(&clock, &events, Maintenance::Manual);
    cfg.lsm.checkpoint_wal_bytes = 1 << 10;
    cfg.lsm = cfg.lsm.with_memtable_bytes(1 << 20);
    let e = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    e.checkpoint().unwrap();
    for k in 0..20 {
        insert(&e, t, k * 10..k * 10 + 10);
    }
    vfs.fail_syncs_matching("0000");
    e.maintain_storage();
    let task = TaskName::Checkpoint;
    let (error, failures) = recorded(&e, task).expect("the checkpoint failure is recorded");
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert_eq!(failures, 1);
    assert!(events.failed(task) >= 1);
    vfs.clear_faults();
    clock.advance(Duration::from_secs(60));
    while e.maintain_storage() {}
    assert!(e.lsm_stats().task_checkpoints >= 1);
    assert_eq!(recorded(&e, task), None, "a later success clears it");
    assert!(events.recovered(task));
}

/// Spare making (no executor: `maintain_storage` runs it, preallocation on): a spare whose
/// sync fails is recorded under `WalSpare`; a call the backoff skips keeps it; the next made
/// spare clears it.
#[test]
fn a_failing_spare_is_recorded_and_cleared() {
    let clock = SimClock::new();
    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(4);
    let mut cfg = config(&clock, &events, Maintenance::Manual);
    cfg.wal_preallocation = WalPreallocation::On;
    let e = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    e.create_table(items()).unwrap();
    vfs.fail_syncs_matching("wal-spare");
    e.maintain_storage();
    let task = TaskName::WalSpare;
    let (error, _) = recorded(&e, task).expect("the spare's failure is recorded");
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert_eq!(events.failed(task), 1);
    vfs.clear_faults();
    e.maintain_storage(); // skipped by the backoff
    assert!(
        recorded(&e, task).is_some(),
        "a skipped call clears nothing"
    );
    e.maintain_storage();
    assert_eq!(recorded(&e, task), None, "the made spare clears it");
    assert!(events.recovered(task));
}

/// Review of 30b (D1): an explicit checkpoint that succeeds after a failed task checkpoint
/// clears the recorded failure and the task's backoff, although the task then has nothing
/// due (its step never runs a checkpoint to clear it); `settle` and `close` succeed.
#[test]
fn an_explicit_checkpoint_clears_a_failed_task_checkpoint() {
    let clock = SimClock::new();
    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(3);
    let mut cfg = config(&clock, &events, Maintenance::Manual);
    cfg.lsm.checkpoint_wal_bytes = 1 << 10;
    cfg.lsm = cfg.lsm.with_memtable_bytes(1 << 20);
    let e = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    e.checkpoint().unwrap();
    for k in 0..20 {
        insert(&e, t, k * 10..k * 10 + 10);
    }
    vfs.fail_syncs_matching("0000");
    e.maintain_storage();
    let task = TaskName::Checkpoint;
    assert!(
        recorded(&e, task).is_some(),
        "the checkpoint failure is recorded"
    );
    vfs.clear_faults();
    e.checkpoint().unwrap();
    assert_eq!(
        recorded(&e, task),
        None,
        "the explicit checkpoint clears it"
    );
    assert!(events.recovered(task));
    clock.advance(Duration::from_secs(60));
    while e.maintain_storage() {}
    assert!(
        e.background_errors().is_empty(),
        "{:?}",
        e.background_errors()
    );
    assert_eq!(e.settle(Duration::from_secs(1)), Ok(true));
    e.close().unwrap();
}

/// Review of 30b (D2): a task whose step panics is recorded (`TaskPanicked`, under its name)
/// and no longer waited for: `settle` answers at once with the panic instead of waiting out
/// its timeout, and `close` reports it. The engine's clock is real here (the workers' waits).
#[test]
fn a_panicked_task_is_recorded_and_not_waited_for() {
    let clock = SimClock::new();
    let events = Arc::new(Events::default());
    let pool = WorkerPool::new(2);
    let mut cfg = config(&clock, &events, Maintenance::Executor(pool.clone()));
    cfg.clock = EngineConfig::default().clock;
    cfg.lsm.checkpoint_wal_bytes = 1 << 10;
    cfg.lsm = cfg.lsm.with_memtable_bytes(1 << 20);
    let e = Engine::create(Arc::new(SimVfs::new(5)), cfg).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let a = armed.clone();
    e.set_checkpoint_step_probe(Some(Arc::new(move |_: &rizzdb_txn::EngineInner| {
        if a.swap(false, std::sync::atomic::Ordering::SeqCst) {
            panic!("probe panic");
        }
    })));
    for k in 0..20 {
        insert(&e, t, k * 10..k * 10 + 10);
    }
    let start = std::time::Instant::now();
    while pool.panics().is_empty() {
        assert!(start.elapsed() < WAIT, "the checkpoint step never panicked");
        std::thread::sleep(Duration::from_millis(1));
    }
    let settle_timeout = Duration::from_secs(30);
    let started = std::time::Instant::now();
    let settled = e.settle(settle_timeout);
    assert!(
        started.elapsed() < settle_timeout,
        "settle waited for the dead task: {settled:?}"
    );
    let panicked = |r: Option<&Error>| matches!(r, Some(Error::TaskPanicked { message }) if message.contains("probe panic"));
    assert!(panicked(settled.as_ref().err()), "{settled:?}");
    assert!(
        e.background_errors()
            .iter()
            .any(|b| b.task == TaskName::Checkpoint && panicked(Some(&b.error))),
        "{:?}",
        e.background_errors()
    );
    assert!(events.failed(TaskName::Checkpoint) >= 1);
    let closed = e.close();
    assert!(panicked(closed.as_ref().err()), "{closed:?}");
}
