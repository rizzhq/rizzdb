//! The engine's close (ADR-0039 decisions 3 and 4) against the real engine: commits, stalled
//! commits and task waits after the close, a help step in flight at the close, a flush that
//! starts between the close and the seal, the gate taken once per thread, and the directory
//! lock held until the last session and transaction drop.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, IndexId, Row, TableDefInput, TableId};
use rizzdb_core::{Timestamp, Value};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};

use super::CloseState;
use crate::{
    Durability, Engine, EngineConfig, EngineInner, Executor, Lifecycle, LsmConfig, RepId,
    RowStorage, SimClock, Step, TaskHandle, TaskName, TestHooks,
};

type Task = Box<dyn FnMut() -> Step + Send>;

/// An executor whose tasks run only when the test steps them (held tasks).
#[derive(Default)]
struct Manual {
    tasks: Mutex<Vec<Task>>,
}

impl Executor for Manual {
    fn spawn(&self, _name: TaskName, task: Task) -> TaskHandle {
        self.tasks.lock().unwrap().push(task);
        TaskHandle::new(|| {})
    }
    fn shutdown(&self) {}
}

impl Manual {
    /// Steps every task until none progresses.
    fn run_all(&self) {
        loop {
            let mut progress = false;
            for t in self.tasks.lock().unwrap().iter_mut() {
                progress |= t() == Step::Progress;
            }
            if !progress {
                return;
            }
        }
    }
}

fn table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(&format!("value-{k}"))])
}

/// LSM tables with tiny memtables (frozen after a few rows) and no executor.
fn config(memtable: usize) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 256,
            run_target_bytes: 2_048,
            level_base_bytes: 4_096,
            l0_trigger: 2,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(memtable),
        test: TestHooks {
            work_batch: 3,
            ..TestHooks::default()
        },
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>) -> Timestamp {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap().unwrap()
}

fn keys_of(e: &EngineInner, t: TableId) -> Vec<i64> {
    let tx = e.begin_read_only();
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => k,
            _ => panic!("int keys"),
        })
        .collect()
}

/// Polls `f` (real time, at most 20 s).
fn eventually(what: &str, f: impl Fn() -> bool) {
    for _ in 0..20_000 {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("timed out waiting for {what}");
}

/// After the `Engine` drops, a session's `begin*` and every commit return `Closed` and append
/// nothing; a live read-only transaction keeps reading; reopening after the last transaction
/// shows exactly the commits acknowledged before the close.
#[test]
fn commits_after_close_are_refused() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(
        shared(&vfs),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 1..3);
    let s = e.session();
    let mut pending = s.begin().unwrap();
    pending.insert(t, row(10)).unwrap();
    let empty = s.begin().unwrap();
    let reader = s.begin_read_only().unwrap();
    let mut late_reader = s.begin_read_only().unwrap();
    drop(e);
    assert!(s.is_closed());
    let appended = s.inner().commit.wal_appended.load(SeqCst);
    let ops = vfs.ops();
    assert_eq!(pending.commit(), Err(Error::Closed));
    assert_eq!(empty.commit(), Err(Error::Closed));
    assert!(matches!(s.begin(), Err(Error::Closed)));
    assert!(matches!(s.begin_read_only(), Err(Error::Closed)));
    assert_eq!(
        late_reader.insert(t, row(11)),
        Err(Error::ReadOnlyTransaction)
    );
    assert_eq!(late_reader.commit(), Err(Error::Closed));
    assert_eq!(
        s.inner().commit.wal_appended.load(SeqCst),
        appended,
        "no frame"
    );
    assert_eq!(vfs.ops(), ops, "no file operation");
    // The reads of a live transaction keep working until it drops.
    let rows = reader.scan(t).unwrap();
    assert_eq!(rows.len(), 2);
    drop(reader);
    drop(s);
    let e = Engine::open(
        shared(&vfs),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert_eq!(keys_of(&e, t), vec![1, 2]);
}

/// ADR-0039 decision 4: the directory lock belongs to the engine's shared state and is
/// released with the last session and transaction, not with the `Engine` handle.
#[test]
fn lock_held_until_last_session() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(
        shared(&vfs),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 1..2);
    let s = e.session();
    let s2 = s.clone();
    let reader = s.begin_read_only().unwrap();
    drop(e);
    let locked = |what: &str| match Engine::open(
        shared(&vfs),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    ) {
        Err(Error::DatabaseLocked { .. }) => {}
        Err(e) => panic!("{what}: {e:?}"),
        Ok(_) => panic!("{what}: opened while a session or transaction lives"),
    };
    locked("two sessions and a transaction");
    drop(s);
    locked("a session and a transaction");
    drop(s2);
    locked("a transaction");
    assert_eq!(
        reader.scan(t).unwrap().len(),
        1,
        "a stale reader still reads"
    );
    drop(reader);
    let e = Engine::open(
        shared(&vfs),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert_eq!(keys_of(&e, t), vec![1]);
}

/// A committer stalled at the close (its help flushes failing, then waiting for their
/// backoff) returns `Closed`; it runs no help step after the close even when the help would
/// now succeed (faults cleared, backoff passed), so no flush or commit follows the close.
#[test]
fn stalled_commit_after_close_is_refused() {
    let clock = SimClock::new();
    let vfs = SimVfs::new(3);
    let mut cfg = config(1_024);
    cfg.clock = clock.clone();
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // an entry: flushes install durably
    vfs.fail_syncs_matching("0"); // every run's sync fails: help flushes fail
    let s = e.session();
    let committer = {
        let s = s.clone();
        std::thread::spawn(move || {
            let mut k = 0;
            loop {
                let mut tx = s.begin().unwrap();
                for j in k..k + 4 {
                    tx.insert(t, row(j)).unwrap();
                }
                match tx.commit() {
                    Ok(_) => k += 4,
                    Err(e) => return (e, k),
                }
            }
        })
    };
    eventually("a failed help step", || e.lsm_stats().help_failures > 0);
    std::thread::sleep(Duration::from_millis(20));
    assert!(
        !committer.is_finished(),
        "the committer waits out the backoff"
    );
    let before = e.lsm_stats();
    vfs.clear_faults();
    drop(e);
    clock.advance(Duration::from_secs(3_600)); // past every backoff (no deadline: 60 s ≫)
    let (err, acked) = committer.join().unwrap();
    assert_eq!(err, Error::Closed);
    let after = s.inner().lsm_stats();
    assert_eq!(
        after.help_calls, before.help_calls,
        "no help after the close"
    );
    assert_eq!(after.flushes, before.flushes, "no flush after the close");
    drop(s);
    let e = Engine::open(shared(&vfs), config(1_024)).unwrap();
    assert_eq!(keys_of(&e, t), (0..acked).collect::<Vec<_>>());
}

/// The waits only a task would end return `Closed` (or `false`) at the close instead of
/// running to their deadline: `wait_index_ready` of a build no task runs, a forced index query
/// waiting for a re-attach, and `wait_for_index` (the clock never reaches their deadlines).
#[test]
fn waits_end_at_close() {
    const BITMAP: IndexId = IndexId::ZERO;
    let clock = SimClock::new();
    let x = Arc::new(Manual::default());
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    cfg.maintenance = crate::Maintenance::Executor(x.clone());
    cfg.reattach_wait = Duration::from_secs(3_600);
    // The bitmap index's apply panics at commit 5, which disconnects it; the held task never
    // rebuilds it.
    cfg.test.inject_rep_panic = Some((RepId::Index(BITMAP), Timestamp::new(5)));
    let e = Engine::create(Arc::new(SimVfs::new(4)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (bitmap, _) = e.create_index("by_v", t, ColumnId::new(1)).unwrap();
    assert_eq!(bitmap, BITMAP);
    x.run_all(); // attached
    insert(&e, t, 1..2);
    assert_eq!(e.index_lifecycle(bitmap), Some(Lifecycle::Attached));
    let (ordered, _) = e
        .create_ordered_index("by_v_ordered", t, vec![ColumnId::new(1)], false)
        .unwrap();
    let failed = insert(&e, t, 2..3);
    assert_eq!(failed, Timestamp::new(5));
    assert_ne!(
        e.index_lifecycle(bitmap),
        Some(Lifecycle::Attached),
        "disconnected"
    );
    let s = e.session();
    let ready = {
        let inner = e.inner.clone();
        std::thread::spawn(move || inner.wait_index_ready(ordered, Duration::from_secs(3_600)))
    };
    let lookup = {
        let reader = s.begin_read_only().unwrap();
        std::thread::spawn(move || {
            reader
                .index_lookup(bitmap, &Value::text("value-2"))
                .map(|rows| rows.len())
        })
    };
    let covered = {
        let inner = e.inner.clone();
        let ts = e.visible_ts();
        std::thread::spawn(move || inner.wait_for_index(bitmap, ts, Duration::from_secs(3_600)))
    };
    std::thread::sleep(Duration::from_millis(50));
    assert!(!ready.is_finished() && !lookup.is_finished() && !covered.is_finished());
    drop(e);
    assert_eq!(ready.join().unwrap(), Err(Error::Closed));
    assert_eq!(lookup.join().unwrap(), Err(Error::Closed));
    assert!(!covered.join().unwrap());
}

/// A committer's help flush in flight at the close (held by the flush hook while the engine
/// drops) finishes before the close's barrier passes: the drop waits for it, its run and
/// manifest edit are installed before the seal (a crash right after the close recovers them),
/// the committer then returns `Closed`, and no file operation follows the close.
#[test]
fn help_in_flight_finishes_before_seal() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(shared(&vfs), config(1_024)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // an entry: the help flush installs a manifest edit
    let s = e.session();
    let (entered, release) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    {
        let (entered, release) = (entered.clone(), release.clone());
        let gate_of = Arc::downgrade(&e.inner);
        let hook = move || {
            assert!(
                gate_of.upgrade().unwrap().close.held_here(),
                "a help step holds the gate"
            );
            entered.store(true, SeqCst);
            while !release.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        e.set_lsm_flush_hook(t, Some(Arc::new(hook))).unwrap();
    }
    let committer = {
        let s = s.clone();
        std::thread::spawn(move || {
            let mut k = 0;
            loop {
                let mut tx = s.begin().unwrap();
                for j in k..k + 4 {
                    tx.insert(t, row(j)).unwrap();
                }
                match tx.commit() {
                    Ok(_) => k += 4,
                    Err(e) => return (e, k),
                }
            }
        })
    };
    eventually("the help flush", || entered.load(SeqCst));
    let flushes = e.lsm_stats().flushes;
    let dropper = std::thread::spawn(move || drop(e));
    eventually("the close", || s.is_closed());
    std::thread::sleep(Duration::from_millis(50));
    assert!(!dropper.is_finished(), "the close waits for the help step");
    release.store(true, SeqCst);
    dropper.join().unwrap();
    let ops = vfs.ops();
    let (err, acked) = committer.join().unwrap();
    assert_eq!(err, Error::Closed);
    assert_eq!(vfs.ops(), ops, "nothing follows the close");
    assert_eq!(
        s.inner().lsm_stats().flushes,
        flushes + 1,
        "the help flush installed"
    );
    let runs = s.inner().lsm_run_ids(t);
    assert!(!runs.is_empty());
    drop(s);
    // A crash right after the close: the installed run's edit is durable.
    let crashed = vfs.crash(6);
    let e = Engine::open(shared(&crashed), config(1_024)).unwrap();
    for run in &runs {
        assert!(e.lsm_run_ids(t).contains(run), "run {run:?} recovered");
    }
    assert_eq!(keys_of(&e, t), (0..acked).collect::<Vec<_>>());
}

/// Round 3 M2: a flush that starts between the close and the seal (in a step holding the gate)
/// still makes its memtable's `freeze_ts` durable before it installs: the durable hook and
/// `EngineInner::sync` do not short-circuit after the close.
#[test]
fn flush_during_close_syncs_first() {
    let vfs = SimVfs::new(7);
    let e = Engine::create(shared(&vfs), config(1_024)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    // `Async` commits until an apply freeze took a memtable at a commit not yet durable.
    let mut k = 0;
    while e.lsm_status(t).unwrap().frozen == 0 {
        let mut tx = e.begin();
        tx.set_durability(Durability::Async);
        tx.insert(t, row(k)).unwrap();
        tx.commit().unwrap();
        k += 1;
    }
    let visible = e.visible_ts();
    assert!(
        e.durable_ts() < visible,
        "the frozen commits are not durable yet"
    );
    let s = e.session();
    // This thread is a step in flight: it holds the gate while the engine drops.
    let gate = s.inner().close.enter().unwrap();
    let dropper = std::thread::spawn(move || drop(e));
    eventually("the close", || s.is_closed());
    let inner = s.inner();
    let lsm = inner.storage_of(t).unwrap();
    assert!(
        lsm.flush_oldest(&inner.checkpoint.manifest).unwrap(),
        "flushed"
    );
    assert!(
        inner.durable_ts() >= visible,
        "the freeze point was made durable before the install"
    );
    assert!(!dropper.is_finished(), "the barrier waits for the step");
    drop(gate);
    dropper.join().unwrap();
    drop(s);
    let crashed = vfs.crash(8);
    let e = Engine::open(shared(&crashed), config(1_024)).unwrap();
    assert_eq!(keys_of(&e, t), (0..k).collect::<Vec<_>>());
}

/// Round 3 M1: the gate is taken once per thread, at the outermost entry point; nested entry
/// points only count: `maintain()` → storage and checkpoint steps, `maintain_storage()` →
/// storage steps and checkpoint, a help step → its checkpoint, and the checkpoint hook's
/// commit with help steps under `checkpoint_run` (the debug rank checker would refuse rank 0
/// under rank 1).
#[test]
fn nested_entry_points_take_the_gate_once() {
    let mut cfg = config(1_024);
    cfg.lsm.l0_stop = 2;
    let e = Engine::create(Arc::new(SimVfs::new(9)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.create_index("by_v", t, ColumnId::new(1)).unwrap();
    let outermost = || e.close.outermost_entries();
    // A help step's checkpoint: an entry-less table helped to `l0_stop` uninstalled runs.
    let (n, help) = (outermost(), e.lsm_stats().help_calls);
    let mut k = 0;
    while e.lsm_stats().help_checkpoints == 0 {
        insert(&e, t, k..k + 3);
        k += 3;
        assert!(k < 3_000, "no help checkpoint");
    }
    let helps = e.lsm_stats().help_calls - help;
    assert!(helps > 0);
    assert_eq!(outermost() - n, helps, "one acquisition per help step");
    // `maintain()` and `maintain_storage()`: one each.
    insert(&e, t, k..k + 3);
    k += 3;
    let n = outermost();
    e.maintain();
    assert_eq!(outermost(), n + 1, "maintain()");
    insert(&e, t, k..k + 3);
    k += 3;
    let n = outermost();
    e.maintain_storage();
    assert_eq!(outermost(), n + 1, "maintain_storage()");
    // The checkpoint hook's commits stall and help under `checkpoint_run`.
    let fired = Arc::new(AtomicBool::new(false));
    {
        let f = fired.clone();
        e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
            assert!(inner.close.held_here(), "the checkpoint holds the gate");
            if !f.swap(true, SeqCst) {
                for j in 0..100 {
                    insert(inner, t, 10_000 + j * 3..10_000 + j * 3 + 3);
                }
            }
        })));
    }
    let (n, help) = (outermost(), e.lsm_stats().help_calls);
    e.checkpoint().unwrap();
    assert!(fired.load(SeqCst));
    assert!(e.lsm_stats().help_calls > help, "the hook's commits helped");
    assert_eq!(outermost(), n + 1, "checkpoint() with nested help steps");
    e.set_checkpoint_hook(None);
    assert!(!e.close.held_here(), "released");
    assert_eq!(keys_of(&e, t).len(), usize::try_from(k).unwrap() + 300);
}

/// Review of 26b/1–2, L1: the gate's depth is per engine, not per thread. A thread inside
/// engine A's step that reaches engine B's entry point takes B's gate, so B's close waits for
/// it (with a per-thread counter it skipped B's gate and B's barrier passed while the thread
/// was inside B); and closing A from inside B's step is not "closing from inside its own entry
/// point".
#[test]
fn the_gate_is_per_engine() {
    let (a, b) = (
        Arc::new(CloseState::default()),
        Arc::new(CloseState::default()),
    );
    let (inside, release) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let stepper = {
        let (a, b, inside, release) = (a.clone(), b.clone(), inside.clone(), release.clone());
        std::thread::spawn(move || {
            let in_a = a.enter().unwrap();
            let in_b = b.enter().unwrap();
            assert_eq!(b.outermost_entries(), 1, "B's gate taken, not skipped");
            assert!(a.held_here() && b.held_here());
            inside.store(true, SeqCst);
            while !release.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(in_b);
            assert!(a.held_here() && !b.held_here());
            drop(in_a);
        })
    };
    eventually("the step inside both engines", || inside.load(SeqCst));
    let closer = {
        let b = b.clone();
        std::thread::spawn(move || b.close())
    };
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !closer.is_finished(),
        "B's barrier waits for the step inside B"
    );
    release.store(true, SeqCst);
    closer.join().unwrap();
    stepper.join().unwrap();
    // Closing engine A from inside engine C's step (no false "own entry point" assertion).
    let c = CloseState::default();
    let in_c = c.enter().unwrap();
    a.close();
    assert!(a.is_closed() && !c.is_closed());
    drop(in_c);
}

#[test]
fn session_read_at_sync_and_metrics_follow_close_and_gc() {
    let vfs = SimVfs::new(42);
    let e = Engine::create(
        shared(&vfs),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let s = e.session();

    let mut tx1 = s.begin().unwrap();
    tx1.set_durability(Durability::Async);
    tx1.insert(t, Row::new(vec![Value::Int64(1), Value::Text("v1".into())]))
        .unwrap();
    let ts1 = tx1.commit().unwrap().expect("commit ts1");

    // Pin ts1 before writing v2, then sync the Async commits through Session::sync.
    let hist = s.read_at(ts1).unwrap();
    let mut tx2 = s.begin().unwrap();
    tx2.set_durability(Durability::Async);
    tx2.insert(t, Row::new(vec![Value::Int64(2), Value::Text("v2".into())]))
        .unwrap();
    let ts2 = tx2.commit().unwrap().expect("commit ts2");

    let durable = s.sync().unwrap();
    assert!(durable >= ts2);

    assert_eq!(hist.scan(t).unwrap().len(), 1);
    assert_eq!(s.read_at(ts2).unwrap().scan(t).unwrap().len(), 2);

    let m_before = s.metrics();
    assert_eq!(m_before.retention.gc_passes, 0);
    assert!(m_before.wal_appended_bytes > 0);
    assert!(m_before.wal_retained_bytes > 0);
    assert_eq!(m_before.durable_ts, durable);

    drop(hist);
    e.gc();
    let m_after = s.metrics();
    assert_eq!(m_after.retention.gc_passes, 1);

    e.close().unwrap();
    assert!(matches!(s.read_at(ts2), Err(Error::Closed)));
    assert!(matches!(s.sync(), Err(Error::Closed)));
}

#[test]
fn reap_dropped_tables_and_close_never_deadlock_under_background_workers() {
    for round in 0..8 {
        let vfs = SimVfs::new(9900 + round);
        let e = Engine::create(
            shared(&vfs),
            EngineConfig {
                maintenance: crate::Maintenance::Background { workers: 2 },
                gc_interval: std::time::Duration::from_millis(1),
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let (t1, _) = e.create_table(table("t1")).unwrap();
        let (t2, _) = e.create_table(table("t2")).unwrap();
        insert(&e, t1, 1..20);
        insert(&e, t2, 1..20);

        // Hold an older snapshot so DROP TABLE defers table reaping to GC / checkpoint tasks.
        let snap = e.begin_read_only();
        e.drop_table(t1).unwrap();
        e.drop_table(t2).unwrap();
        drop(snap);

        // Race checkpoint/gc reaping against background storage workers and immediate Engine::close().
        let s = e.session();
        let racer = std::thread::spawn(move || {
            let _ = s.inner().checkpoint();
            let _ = s.inner().checkpoint_flushing();
            s.inner().gc();
        });
        std::thread::yield_now();
        e.close().unwrap();
        racer.join().unwrap();
    }
}
