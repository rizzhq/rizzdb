//! Phase 10 item 8 (exit criterion 8, finding F4): one maintenance task per asynchronous
//! representation. A manual executor steps the tasks the test chooses, deterministically.

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, Executor, Lifecycle, Step, TaskHandle, TaskName};

type Task = Box<dyn FnMut() -> Step + Send>;

/// A test executor: keeps the spawned tasks and runs a step of one only when asked.
#[derive(Default)]
struct Manual {
    tasks: Mutex<Vec<Option<Task>>>,
    stopped: Arc<Mutex<Vec<usize>>>,
}

impl Manual {
    /// One step of task `i`; `Done` once it was stopped.
    fn step(&self, i: usize) -> Step {
        let mut task = self.tasks.lock().unwrap()[i].take();
        let step = task.as_mut().map_or(Step::Done, |t| t());
        if !self.stopped.lock().unwrap().contains(&i) {
            self.tasks.lock().unwrap()[i] = task;
        }
        step
    }

    fn spawned(&self) -> usize {
        self.tasks.lock().unwrap().len()
    }
}

impl Executor for Manual {
    fn spawn(&self, _name: TaskName, task: Task) -> TaskHandle {
        let mut tasks = self.tasks.lock().unwrap();
        let i = tasks.len();
        tasks.push(Some(task));
        let stopped = self.stopped.clone();
        TaskHandle::new(move || stopped.lock().unwrap().push(i))
    }
    fn shutdown(&self) {}
}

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

fn insert(e: &Engine, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(
            TableId::ZERO,
            Row::new(vec![Value::Int64(k), Value::Int64(k % 3)]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

/// Steps task `i` until it reports `Idle` (at most `limit` steps).
fn run_until_idle(x: &Manual, i: usize, limit: usize) {
    for _ in 0..limit {
        if x.step(i) == Step::Idle {
            return;
        }
    }
    panic!("task {i} still busy after {limit} steps");
}

/// An index whose task is not stepped stays synchronous, and does not stop another index's
/// task from catching up and covering `visible_ts`; DDL spawns a task for the new
/// representation; dropping the engine stops every task. Phase 25b: the first representation
/// is an index on `k` (it was a projection).
#[test]
fn each_representation_has_its_own_task() {
    let x = Arc::new(Manual::default());
    let config = EngineConfig {
        maintenance: rizzdb_txn::Maintenance::Executor(x.clone()),
        // Representation tasks only (LSM tables add storage and checkpoint tasks).
        row_storage: rizzdb_txn::RowStorage::Reference,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(1)), config).unwrap();
    e.create_table(items()).unwrap();
    insert(&e, 0..50);
    let (h, _) = e.create_index("h", TableId::ZERO, ColumnId::ZERO).unwrap();
    let (i, _) = e
        .create_index("i", TableId::ZERO, ColumnId::new(1))
        .unwrap();
    assert_eq!(
        (x.spawned(), e.task_count()),
        (3, 3),
        "the GC task (spawned at the start) and one task per representation"
    );
    let (first_task, index_task) = (1, 2);
    run_until_idle(&x, first_task, 10);
    run_until_idle(&x, index_task, 10);
    assert_eq!(e.index_lifecycle(h), Some(Lifecycle::Attached));
    assert_eq!(e.index_lifecycle(i), Some(Lifecycle::Attached));

    // The first index's task is never stepped again: it stays synchronous (Phase 11), and the
    // other index's task catches up alone.
    for n in 0..10 {
        insert(&e, 100 + n * 10..110 + n * 10);
    }
    let visible = e.visible_ts();
    assert!(
        e.index_coverage(h).unwrap().contains(visible),
        "synchronous without its task"
    );
    run_until_idle(&x, index_task, 100);
    assert!(
        e.index_coverage(i).unwrap().contains(visible),
        "the index is synchronous (Phase 11)"
    );
    // `maintain()` (a caller) and the tasks share the per-representation mutexes: the first
    // index's rebuild runs in `maintain()`, its task never stepped.
    e.rebuild_index(h);
    assert_eq!(e.maintain(), Step::Progress);
    while e.maintain() == Step::Progress {}
    assert_eq!(e.index_lifecycle(h), Some(Lifecycle::Attached));
    assert!(e.index_coverage(h).unwrap().contains(visible));

    // New DDL gets its own task.
    let (j, _) = e.create_index("j", TableId::ZERO, ColumnId::ZERO).unwrap();
    assert_eq!((x.spawned(), e.task_count()), (4, 4));
    run_until_idle(&x, 3, 10);
    assert!(e.index_coverage(j).unwrap().contains(e.visible_ts()));

    drop(e);
    let mut stopped = x.stopped.lock().unwrap().clone();
    stopped.sort_unstable();
    assert_eq!(stopped, vec![0, 1, 2, 3], "drop stops every task");
    assert_eq!(x.step(index_task), Step::Done);
}

/// Tasks for the representations that exist at open are spawned by `Engine::open`.
#[test]
fn reopen_spawns_a_task_per_existing_representation() {
    let vfs = SimVfs::new(2);
    // Representation tasks only (LSM tables add storage and checkpoint tasks).
    let reference = EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Reference,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), reference).unwrap();
    e.create_table(items()).unwrap();
    e.create_index("h", TableId::ZERO, ColumnId::ZERO).unwrap();
    e.create_index("i", TableId::ZERO, ColumnId::new(1))
        .unwrap();
    e.create_index("j", TableId::ZERO, ColumnId::ZERO).unwrap();
    drop(e);
    let x = Arc::new(Manual::default());
    let e = Engine::open(
        Arc::new(vfs.crash(1)),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Executor(x.clone()),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    // The representations' tasks, then the GC task.
    assert_eq!((x.spawned(), e.task_count()), (4, 4));
    for t in 0..3 {
        run_until_idle(&x, t, 10);
    }
    assert_eq!(
        e.index_lifecycle(rizzdb_core::IndexId::new(1)),
        Some(Lifecycle::Attached)
    );
}
