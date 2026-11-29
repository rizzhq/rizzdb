//! Phase 30b (ADR 0042), the maintenance driver on the engine: the worker pool's step count on
//! an idle engine (criterion 3: no polling, only the fallback tick's wake-ups) and the pool's
//! tables after tasks end. Time is a `SimClock` shared by the engine and the pool, so what runs
//! is decided by the clock's moves; real time only bounds the waits for the workers.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig, RowStorage, SimClock, WalPreallocation, WorkerPool};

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
/// checkpoint task, the WAL spare task) run once per tick and not between, over a simulated
/// second; an ordered index's build task, once finished, has left the pool; a dropped index's
/// task leaves it; the dropped engine leaves no task and no timer in it.
#[test]
fn an_idle_engine_steps_only_at_the_tick() {
    let clock = SimClock::new();
    let pool = WorkerPool::with_clock(2, clock.clone(), TICK);
    let config = EngineConfig {
        row_storage: RowStorage::Lsm,
        executor: Some(pool.clone()),
        clock: clock.clone(),
        wal_preallocation: WalPreallocation::On,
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
        (4, 4, 0),
        "index, storage, checkpoint and spare tasks; the build has left: {stats:?}"
    );
    assert_eq!(
        e.task_count(),
        5,
        "the engine's maps still hold the build's handle"
    );
    // Work left from before (here, compactions the build's end allows, which nothing woke the
    // storage task for) runs at the next ticks: tick until one finds no work.
    let mut before = stats.steps;
    for n in 0.. {
        assert!(n < 20, "the engine goes idle: {:?}", e.lsm_stats());
        clock.advance(TICK);
        settle(&pool);
        let now = pool.stats().steps;
        if now - before == 4 {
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
    assert_eq!(steps, 4 * 10, "one step per task and tick, none between");
    e.drop_index(bitmap).unwrap();
    settle(&pool);
    assert_eq!(pool.stats().tasks, 3, "the dropped index's task left");
    drop(e);
    let stats = pool.stats();
    assert_eq!((stats.tasks, stats.timers), (0, 0), "{stats:?}");
}
