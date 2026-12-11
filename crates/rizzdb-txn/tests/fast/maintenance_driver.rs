//! The maintenance driver on the engine (ADR-0042): the worker pool's step count on
//! an idle engine (no polling, only the fallback tick's wake-ups) and the pool's
//! tables after tasks end. Time is a `SimClock` shared by the engine and the pool, so what runs
//! is decided by the clock's moves; real time only bounds the waits for the workers.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_txn::{
    Engine, EngineConfig, Executor, LsmConfig, Maintenance, RowStorage, SimClock, Step, TaskHandle,
    TaskName, WalPreallocation, WorkerPool,
};

const TICK: Duration = Duration::from_millis(100);
/// A real-time bound of a wait for the workers (never reached when the test passes).
const WAIT: Duration = Duration::from_secs(60);

fn items() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: "items".to_owned(),
        columns: vec![col("k"), col("cat")],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn settle(pool: &WorkerPool) {
    assert!(pool.wait_idle(WAIT), "the pool settles: {:?}", pool.stats());
}

/// Criterion 3: an idle engine's tasks (a bitmap index, an LSM table's storage task, the
/// checkpoint task, the WAL spare task, the GC task) run once per tick and not between, over a simulated
/// second; an ordered index's build task, once finished, has left the pool; a dropped index's
/// task leaves it; the dropped engine leaves no task and no timer in it.
#[test]
fn an_idle_engine_steps_only_at_the_tick() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), TICK);
    let config = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: rizzdb_txn::Maintenance::Executor(pool.clone()),
        clock: clock.clone(),
        wal_preallocation: WalPreallocation::On,
        // The GC task's pass after the inserts runs at the first tick.
        gc_interval: Duration::ZERO,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    let mut tx = e.begin();
    for k in 0..100 {
        tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k % 7)]))
            .unwrap();
    }
    tx.commit().unwrap();
    let (bitmap, _) = e.create_index("cat", t, ColumnId::new(1)).unwrap();
    let (ordered, _) = e
        .create_ordered_index("by_cat", t, vec![ColumnId::new(1)], false)
        .unwrap();
    e.wait_index_ready(ordered, WAIT).unwrap();
    settle(&pool);
    let stats = pool.stats();
    assert_eq!(
        (stats.tasks, stats.parked, stats.timers),
        (5, 5, 0),
        "index, storage, checkpoint, spare and GC tasks; the build has left: {stats:?}"
    );
    assert_eq!(
        e.task_count(),
        5,
        "the finished build's handle left the map"
    );
    // Work left from before (here, compactions the build's end allows, which nothing woke the
    // storage task for) runs at the next ticks: tick until one finds no work.
    let mut before = stats.steps;
    for n in 0.. {
        assert!(n < 20, "the engine goes idle: {:?}", e.lsm_stats());
        clock.advance(TICK);
        settle(&pool);
        let now = pool.stats().steps;
        if now - before == 5 {
            before = now;
            break;
        }
        before = now;
    }
    // A simulated second in moves of 20 ms: ten ticks.
    for _ in 0..50 {
        clock.advance(Duration::from_millis(20));
        settle(&pool);
    }
    let steps = pool.stats().steps - before;
    assert_eq!(steps, 5 * 10, "one step per task and tick, none between");
    e.drop_index(bitmap).unwrap();
    settle(&pool);
    assert_eq!(pool.stats().tasks, 4, "the dropped index's task left");
    drop(e);
    let stats = pool.stats();
    assert_eq!((stats.tasks, stats.timers), (0, 0), "{stats:?}");
}

/// Item 2 (ADR-0042 decision 1): `EngineConfig::default()` runs maintenance on an owned pool:
/// an LSM table gets its storage and checkpoint tasks without any executor named; committers
/// stalled by frozen memtables wait for the storage task instead of helping (no help call),
/// and the writes go through. `Maintenance::Manual` spawns nothing (I5).
#[test]
fn the_default_configuration_maintains_itself_and_committers_do_not_help() {
    let lsm = LsmConfig {
        memory_budget: 1 << 20,
        ..LsmConfig::default()
    }
    .with_memtable_bytes(2_048);
    let config = EngineConfig {
        lsm,
        ..EngineConfig::default()
    };
    assert!(matches!(
        config.maintenance,
        Maintenance::Background { workers: 2 }
    ));
    let e = Engine::create(Arc::new(SimVfs::new(2)), config).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    assert_eq!(
        e.task_count(),
        3,
        "a storage task, the checkpoint task and the GC task"
    );
    for k in 0..300 {
        let mut tx = e.begin();
        tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k % 7)]))
            .unwrap();
        tx.commit().unwrap();
    }
    let stats = e.lsm_stats();
    assert!(stats.flushes > 0, "the storage task flushed: {stats:?}");
    assert_eq!(stats.help_calls, 0, "no committer helped: {stats:?}");
    drop(e);

    let manual = Engine::create(
        Arc::new(SimVfs::new(3)),
        EngineConfig {
            maintenance: Maintenance::Manual,
            lsm,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    manual.create_table(items()).unwrap();
    assert_eq!(manual.task_count(), 0, "nothing runs in the background");
}

/// Item 4 (ADR-0042 decision 3, spec "GC task"): with a background executor GC runs by
/// itself: no pass before `gc_interval` has passed since the start, one pass after it that
/// prunes the updated rows' old versions, no pass while nothing changed, and `gc()` called
/// concurrently with the task keeps working (both count in `RetentionStats::gc_passes`).
#[test]
#[allow(clippy::disallowed_methods)] // a second `gc()` caller, outside the engine
fn the_gc_task_prunes_versions_after_its_interval() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), TICK);
    let e = Arc::new(
        Engine::create(
            Arc::new(SimVfs::new(6)),
            EngineConfig {
                // Versions are pruned in the reference authority's chains.
                row_storage: RowStorage::Reference,
                maintenance: Maintenance::Executor(pool.clone()),
                clock: clock.clone(),
                ..EngineConfig::default()
            },
        )
        .unwrap(),
    );
    let (t, _) = e.create_table(items()).unwrap();
    let mut tx = e.begin();
    let ids: Vec<_> = (0..20)
        .map(|k| {
            tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
                .unwrap()
        })
        .collect();
    tx.commit().unwrap();
    for round in 1..=5 {
        let mut tx = e.begin();
        for (k, id) in ids.iter().enumerate() {
            let row = Row::new(vec![Value::Int64(k as i64), Value::Int64(round)]);
            tx.update(t, *id, row).unwrap();
        }
        tx.commit().unwrap();
    }
    let passes = || e.retention().gc_passes;
    for _ in 0..9 {
        clock.advance(TICK);
        settle(&pool);
    }
    assert_eq!(passes(), 0, "no pass before the interval");
    clock.advance(TICK);
    settle(&pool);
    let r = e.retention();
    assert_eq!(r.gc_passes, 1, "one pass at the interval's end");
    assert!(
        r.gc_versions_removed >= 20 * 5,
        "the old versions were pruned: {r:?}"
    );
    for _ in 0..30 {
        clock.advance(TICK);
        settle(&pool);
    }
    assert_eq!(passes(), 1, "nothing changed: no pass");
    // `gc()` concurrently with the task, while commits give the task work.
    let e2 = e.clone();
    let caller = std::thread::spawn(move || {
        for _ in 0..50 {
            e2.gc();
        }
    });
    for round in 6..=25 {
        let mut tx = e.begin();
        let row = Row::new(vec![Value::Int64(0), Value::Int64(round)]);
        tx.update(t, ids[0], row).unwrap();
        tx.commit().unwrap();
        clock.advance(Duration::from_millis(500));
        settle(&pool);
    }
    caller.join().unwrap();
    let r = e.retention();
    assert!(r.gc_passes >= 1 + 50 + 5, "the task kept running: {r:?}");
}

/// A tick that never comes in these tests: only wakes and timers run the tasks.
const NO_TICK: Duration = Duration::from_secs(1 << 30);

/// An LSM engine on `pool` and `clock` whose memtables freeze after a few rows, whose WAL rolls
/// over every few commits (with preallocated spares) and whose checkpoint task is due every
/// few kilobytes of WAL.
fn busy_engine(vfs: &SimVfs, clock: &Arc<SimClock>, pool: &Arc<WorkerPool>) -> Engine {
    let lsm = LsmConfig {
        memory_budget: 1 << 20,
        checkpoint_wal_bytes: 8 << 10,
        ..LsmConfig::default()
    }
    .with_memtable_bytes(2_048);
    let config = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Executor(pool.clone()),
        clock: clock.clone(),
        wal_preallocation: WalPreallocation::On,
        durable: DurableConfig {
            segment_size: 4_096,
            ..DurableConfig::default()
        },
        lsm,
        ..EngineConfig::default()
    };
    Engine::create(Arc::new(vfs.clone()), config).unwrap()
}

fn insert(e: &Engine, t: rizzdb_core::TableId, k: i64) {
    let mut tx = e.begin();
    tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k % 7)]))
        .unwrap();
    tx.commit().unwrap();
}

/// Item 3 (spec "Wake points"; criterion 3 with work arriving): with no tick and a clock that
/// never moves, commits that freeze memtables, cross `checkpoint_wal_bytes` and take the WAL
/// spare wake the storage, checkpoint and spare tasks, which flush, checkpoint and make the
/// next spare; no committer stalls past them. Then, idle, a simulated second runs no step.
#[test]
fn work_arriving_wakes_the_tasks_without_the_tick() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), NO_TICK);
    let e = busy_engine(&SimVfs::new(4), &clock, &pool);
    let (t, _) = e.create_table(items()).unwrap();
    for k in 0..400 {
        insert(&e, t, k);
        settle(&pool);
    }
    let stats = e.lsm_stats();
    assert!(stats.flushes >= 5, "the storage task flushed: {stats:?}");
    assert!(
        stats.task_checkpoints >= 2,
        "the checkpoint task ran: {stats:?}"
    );
    assert_eq!(
        (stats.help_calls, stats.stall_timeouts),
        (0, 0),
        "{stats:?}"
    );
    assert!(
        e.wal_spares_used().unwrap() >= 3,
        "the spare task made the next spare after each was taken"
    );
    assert_eq!(
        e.lsm_status(t).unwrap().frozen,
        0,
        "no frozen memtable left"
    );
    let before = pool.stats().steps;
    for _ in 0..10 {
        clock.advance(TICK);
        settle(&pool);
    }
    assert_eq!(pool.stats().steps, before, "idle: no step without work");
}

/// Item 3 (spec "Wake points": a failing step calls `wake_at(retry_at)`): a flush that fails
/// leaves its task parked with a timer at the flush's backoff end; once the fault is gone and
/// the clock reaches that time (no tick, no commit), the task retries and the flush installs.
/// On the engine's own pool (`Background`): only a pool on the engine's clock gets timers.
#[test]
fn a_failed_flush_retries_at_its_backoff_end_without_the_tick() {
    let clock = SimClock::new();
    let vfs = SimVfs::new(5);
    let lsm = LsmConfig {
        memory_budget: 1 << 20,
        ..LsmConfig::default()
    }
    .with_memtable_bytes(2_048);
    let e = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            maintenance: Maintenance::Background { workers: 1 },
            maintenance_tick: NO_TICK,
            clock: clock.clone(),
            lsm,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    e.checkpoint().unwrap(); // an entry: flushes install durably
    // Component files (runs, table files) fail their sync; the WAL does not.
    vfs.fail_syncs_matching("0000");
    let mut k = 0;
    let eventually = |what: &str, f: &dyn Fn() -> bool| {
        for _ in 0..30_000 {
            if f() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("{what}: {:?}", e.lsm_stats());
    };
    // One frozen memtable (`max_frozen` is 2: no commit stalls on the sim clock).
    while e.lsm_status(t).unwrap().frozen == 0 {
        assert!(k < 200, "a memtable froze");
        insert(&e, t, k);
        k += 1;
    }
    eventually("the woken task's flush failed", &|| {
        e.lsm_stats().flush_failures > 0
    });
    assert!(e.lsm_status(t).unwrap().frozen > 0);
    let flushes = e.lsm_stats().flushes;
    vfs.clear_faults();
    // Parked: nothing runs it before its time (no commit, no tick).
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        e.lsm_stats().flushes,
        flushes,
        "no retry before the backoff ends"
    );
    clock.advance(Duration::from_secs(60));
    eventually("the timer retried the flush", &|| {
        e.lsm_stats().flushes > flushes && e.lsm_status(t).unwrap().frozen == 0
    });
}

/// An executor that never runs a task (its handles do nothing).
struct Never;

impl Executor for Never {
    fn spawn(&self, _: TaskName, _: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
        TaskHandle::new(|| {})
    }
    fn shutdown(&self) {}
}

/// Item 8 (spec "Settle"): with a background executor `settle` wakes the tasks and waits for
/// them (no tick, a clock that never moves): it returns `true` once nothing is left to do (no
/// frozen memtable, no due compaction: a stepping settle afterwards finds nothing either);
/// without an executor it steps the tasks itself to the same end; a zero timeout with work
/// pending returns `false`.
#[test]
fn settle_runs_until_no_task_has_work() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), NO_TICK);
    let vfs = SimVfs::new(7);
    let e = busy_engine(&vfs, &clock, &pool);
    let (t, _) = e.create_table(items()).unwrap();
    for k in 0..300 {
        insert(&e, t, k);
    }
    assert!(e.settle(WAIT).unwrap(), "{:?}", e.lsm_stats());
    let status = e.lsm_status(t).unwrap();
    assert_eq!(status.frozen, 0, "{status:?}");
    let stats = e.lsm_stats();
    assert!(stats.flushes > 0 && stats.compactions > 0, "{stats:?}");
    assert!(e.settle(Duration::ZERO).unwrap(), "settled stays settled");
    drop(e);

    // Without an executor: the caller's settle does the same work.
    let lsm = LsmConfig {
        memory_budget: 1 << 20,
        checkpoint_wal_bytes: 8 << 10,
        ..LsmConfig::default()
    }
    .with_memtable_bytes(2_048);
    let e = Engine::create(
        Arc::new(SimVfs::new(8)),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            maintenance: Maintenance::Manual,
            clock: clock.clone(),
            lsm,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    for k in 0..300 {
        insert(&e, t, k);
    }
    assert!(e.settle(WAIT).unwrap());
    assert_eq!(e.lsm_status(t).unwrap().frozen, 0);
    assert!(!e.maintain_storage(), "nothing left for the caller");
    let stats = e.lsm_stats();
    assert!(stats.flushes > 0 && stats.compactions > 0, "{stats:?}");

    // Tasks that never run: not settled when the (zero) timeout passes.
    let e = Engine::create(
        Arc::new(SimVfs::new(9)),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            maintenance: Maintenance::Executor(Arc::new(Never)),
            clock: clock.clone(),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    e.create_table(items()).unwrap();
    assert!(!e.settle(Duration::ZERO).unwrap());
}

/// Item 8 (spec "`wait_until_covered`"): with a background executor a coverage wait sleeps on
/// the index's notifications, not in a `yield_now` loop: an index whose task never runs is not
/// covered, and the wait ends with `false` when the engine's clock passes its deadline (the
/// clock's move notifies it); then a task that runs covers it and the next wait succeeds.
#[test]
#[allow(clippy::disallowed_methods)] // the waiter's thread
fn a_coverage_wait_sleeps_until_the_clock_passes_its_deadline() {
    let clock = SimClock::new();
    let e = Arc::new(
        Engine::create(
            Arc::new(SimVfs::new(10)),
            EngineConfig {
                row_storage: RowStorage::Reference,
                maintenance: Maintenance::Executor(Arc::new(Never)),
                clock: clock.clone(),
                ..EngineConfig::default()
            },
        )
        .unwrap(),
    );
    let (t, _) = e.create_table(items()).unwrap();
    insert(&e, t, 1);
    let (i, _) = e.create_index("cat", t, ColumnId::new(1)).unwrap();
    let ts = e.visible_ts();
    let e2 = e.clone();
    let waiter = std::thread::spawn(move || e2.wait_for_index(i, ts, Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(20));
    assert!(!waiter.is_finished(), "the wait sleeps");
    clock.advance(Duration::from_secs(6));
    assert!(!waiter.join().unwrap(), "not covered at the deadline");
    // The index's maintenance, run by the caller, covers it.
    while e.maintain() == Step::Progress {}
    assert!(e.wait_for_index(i, ts, Duration::ZERO));
}

/// Review of 30b (D3): a coverage wait on an index that is dropped meanwhile ends with
/// `false` at the drop (the removal notifies the index's waits), not at its deadline: the
/// engine's clock never moves here, so only the drop's notification ends it. The drop's hook
/// pauses between the index's reset (which notifies) and its removal from the maps, so the
/// waiter is back asleep before the removal.
#[test]
#[allow(clippy::disallowed_methods)] // the waiter's thread, its real-time bound
fn a_coverage_wait_ends_when_the_index_is_dropped() {
    let clock = SimClock::new();
    let e = Arc::new(
        Engine::create(
            Arc::new(SimVfs::new(11)),
            EngineConfig {
                row_storage: RowStorage::Reference,
                maintenance: Maintenance::Executor(Arc::new(Never)),
                clock: clock.clone(),
                ..EngineConfig::default()
            },
        )
        .unwrap(),
    );
    let (t, _) = e.create_table(items()).unwrap();
    insert(&e, t, 1);
    let (i, _) = e.create_index("cat", t, ColumnId::new(1)).unwrap();
    let ts = e.visible_ts();
    let e2 = e.clone();
    let waiter = std::thread::spawn(move || e2.wait_for_index(i, ts, WAIT));
    std::thread::sleep(Duration::from_millis(20));
    assert!(!waiter.is_finished(), "the wait sleeps");
    e.set_drop_index_hook(Some(Arc::new(|| {
        std::thread::sleep(Duration::from_millis(50));
    })));
    e.drop_index(i).unwrap();
    let start = std::time::Instant::now();
    while !waiter.is_finished() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let ended = waiter.is_finished();
    clock.advance(WAIT); // ends a wait the drop did not
    assert!(!waiter.join().unwrap(), "a dropped index is not covered");
    assert!(ended, "the drop ends the wait");
}

/// Criterion 1 (ADR-0042 decision 1): an engine on real files (which prefer WAL
/// preallocation) with `EngineConfig::default()`, only its LSM sizes, checkpoint volume and
/// WAL segment scaled down so that a short run reaches every kind of work, sees only commits
/// and reads. Its statistics show flushes, compactions, checkpoints, WAL spares made and
/// taken, and GC passes whose horizon lets compactions rewrite old versions away (an LSM
/// table's versions leave in compactions; `gc_versions_removed` counts the reference
/// authority's); the WAL retained stays under 16 segments, and the versions under 40 per row
/// while every row is updated a hundred times and under 4 per row once quiet. Real time (the
/// default clock): a few seconds.
#[test]
#[allow(clippy::disallowed_methods)] // a temporary directory; the run's real-time bound
fn slow_the_default_configuration_runs_unattended() {
    let dir = std::env::temp_dir().join(format!("rizzdb-unattended-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let vfs = Arc::new(rizzdb_log::StdVfs::new(&dir).unwrap());
    let segment = 64u64 << 10;
    let config = EngineConfig {
        durable: DurableConfig {
            segment_size: segment,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            checkpoint_wal_bytes: 128 << 10,
            ..LsmConfig::tiny()
        },
        ..EngineConfig::default()
    };
    assert!(matches!(config.maintenance, Maintenance::Background { .. }));
    assert_eq!(config.wal_preallocation, WalPreallocation::Auto);
    let e = Engine::create(vfs, config).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    let rows = 200;
    let mut tx = e.begin();
    let ids: Vec<_> = (0..rows)
        .map(|k| {
            tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
                .unwrap()
        })
        .collect();
    tx.commit().unwrap();
    let started = std::time::Instant::now();
    let mut round = 0;
    let mut max_versions = 0;
    let mut max_wal = 0;
    loop {
        let round_start = std::time::Instant::now();
        round += 1;
        for chunk in ids.chunks(20) {
            let mut tx = e.begin();
            for id in chunk {
                let row = tx.get(t, *id).unwrap().unwrap();
                let k = row.values()[0].clone();
                tx.update(t, *id, Row::new(vec![k, Value::Int64(round)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        assert_eq!(e.begin_read_only().scan(t).unwrap().len(), ids.len());
        max_versions = max_versions.max(e.version_count(t));
        max_wal = max_wal.max(e.wal_retained_bytes());
        // Pace to at most 20 rounds/s regardless of optimization level so the default 1 s
        // `gc_interval` can prune superseded versions under both `dev` and `release-checked`.
        if let Some(rem) = Duration::from_millis(50).checked_sub(round_start.elapsed()) {
            std::thread::sleep(rem);
        }
        let (lsm, retention) = (e.lsm_stats(), e.retention());
        let done = lsm.flushes > 0
            && lsm.compactions > 0
            && lsm.task_checkpoints > 0
            && e.wal_spares_used().unwrap() > 0
            && retention.gc_passes > 0
            && lsm.compactions_by_kind[2] > 0 // GC rewrites: versions below the horizon
            && round >= 100;
        if done {
            assert_eq!((lsm.help_calls, lsm.stall_timeouts), (0, 0), "{lsm:?}");
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "every kind of work within a minute: {lsm:?} {retention:?}"
        );
    }
    assert!(
        max_wal <= 16 * segment,
        "WAL retained {max_wal} bytes at most, segments of {segment}"
    );
    assert!(
        max_versions <= 40 * ids.len(),
        "{max_versions} versions at most for {} rows updated {round} times",
        ids.len()
    );
    // Quiet: the next GC pass and the compactions it allows bring the versions down to a few
    // per row.
    while e.version_count(t) > 4 * ids.len() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{} versions: {:?}",
            e.version_count(t),
            e.lsm_stats()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    e.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
