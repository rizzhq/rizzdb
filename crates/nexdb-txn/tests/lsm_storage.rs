//! Phase 13b item 6: storage tasks, write stalls and help, the age and budget rules, corrupt
//! trees, the checkpoint task, and crash tests at every operation of a flush (a table with an
//! entry, and an entry-less table with its creating checkpoint), of a recovery that spills and
//! re-persists (a table created in the replayed tail included) and of the lost-run scenario's
//! naming checkpoint; failed checkpoints that retire no installed run.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // real threads in the stall tests

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nexdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use nexdb_log::manifest::{LsmEntry, TableComponent};
use nexdb_log::{DurableConfig, SimVfs, Vfs};
use nexdb_txn::testing::ReadFaults;
use nexdb_txn::{
    Engine, EngineConfig, EngineInner, Executor, LsmConfig, RowStorage, SimClock, Step, TaskHandle,
};

type Task = Box<dyn FnMut() -> Step + Send>;

/// An executor whose tasks run only when the test steps them (a held storage task).
#[derive(Default)]
struct Manual {
    tasks: Mutex<Vec<Task>>,
}

impl Executor for Manual {
    fn spawn(&self, task: Task) -> TaskHandle {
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
                nullable: true,
            },
        ],
        primary_key: ColumnId::ZERO,
    }
}

fn row(k: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(&format!("value-{k}"))])
}

fn config(memtable: usize) -> EngineConfig {
    EngineConfig {
        work_batch: 3,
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
            memtable_bytes: Some(memtable),
            ..LsmConfig::default()
        },
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap();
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

fn lsm_entry(e: &EngineInner, t: TableId) -> LsmEntry {
    match &e.current_manifest().tables[&t] {
        TableComponent::Lsm(entry) => entry.clone(),
        TableComponent::FullState(_) => panic!("an LSM entry expected"),
    }
}

/// Exactly the run files the manifest references remain.
fn assert_only_referenced_runs(vfs: &SimVfs, e: &EngineInner, what: &str) {
    let referenced: std::collections::BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| nexdb_log::files::file_name(f.id, kind))
        .collect();
    for name in vfs.list().unwrap() {
        if name.ends_with(".run") {
            assert!(
                referenced.contains(&name),
                "{what}: unreferenced run {name}"
            );
        }
    }
}

/// The second recovery of a crash test: one more commit, a reopen (which re-persists), the
/// same rows, and exactly the referenced runs.
fn settle(vfs: &SimVfs, e: Engine, t: TableId, cfg: &EngineConfig, what: &str) {
    insert(&e, t, 1_000_000..1_000_001);
    let expected = keys_of(&e, t);
    drop(e);
    let e = Engine::open(shared(vfs), cfg.clone()).unwrap();
    assert_eq!(keys_of(&e, t), expected, "{what}: settled");
    assert_only_referenced_runs(vfs, &e, what);
}

/// Runs `op` on a fresh `fixture()` with a halt after every operation index (and once
/// without), crashes, recovers, and checks the rows and the second recovery.
fn crash_at_every_operation(
    what: &str,
    cfg: &EngineConfig,
    fixture: &dyn Fn() -> (SimVfs, Engine, TableId, Vec<i64>),
    op: &dyn Fn(&Engine),
) -> u64 {
    let (vfs, e, _, _) = fixture();
    let start = vfs.ops();
    op(&e);
    let total = vfs.ops() - start;
    drop(e);
    assert!(total > 5, "{what}: {total} operations");
    for k in 0..=total {
        let (vfs, e, t, expected) = fixture();
        vfs.halt_after(k);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&e)));
        assert!(r.is_ok(), "{what}: op {k} panicked");
        drop(e);
        let crashed = vfs.crash(k);
        let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        assert_eq!(keys_of(&e, t), expected, "{what}: op {k}");
        settle(&crashed, e, t, cfg, &format!("{what}: op {k}"));
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Stalls and help
// ---------------------------------------------------------------------------------------------

/// Spec "Write stall": with the storage task held (a manual executor that is never stepped),
/// a commit to a table with `max_frozen` frozen memtables waits, and with a `SimClock` it
/// fails with `WriteStalled` once the clock passes `stall_timeout` (the clock's wake hook
/// ends the wait at once); nothing was written. Stepping the tasks clears the stall.
#[test]
fn a_held_storage_task_stalls_commits_until_the_timeout() {
    let clock = SimClock::new();
    let x = Arc::new(Manual::default());
    let mut cfg = config(1_024);
    cfg.clock = clock.clone();
    cfg.executor = Some(x.clone());
    let e = Arc::new(Engine::create(Arc::new(SimVfs::new(1)), cfg).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    assert_eq!(e.task_count(), 2, "a storage task and the checkpoint task");
    let mut k = 0;
    while e.lsm_status(t).unwrap().frozen < 2 {
        insert(&e, t, k..k + 4);
        k += 4;
    }
    let visible = e.visible_ts();
    let e2 = e.clone();
    let committer = std::thread::spawn(move || {
        let mut tx = e2.begin();
        tx.insert(t, row(-1)).unwrap();
        tx.commit()
    });
    while e.lsm_stats().stalls == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(30));
    assert!(!committer.is_finished(), "the commit waits");
    clock.advance(Duration::from_secs(61));
    let err = committer.join().unwrap().unwrap_err();
    assert!(
        matches!(err, Error::WriteStalled { table, .. } if table == t),
        "{err:?}"
    );
    assert_eq!(e.visible_ts(), visible, "nothing was written");
    let stats = e.lsm_stats();
    assert_eq!((stats.stall_timeouts, stats.help_calls), (1, 0));
    assert!(stats.stall_nanos >= 60_000_000_000, "{stats:?}");
    // The tasks run: the stall clears and a new transaction commits.
    x.run_all();
    assert_eq!(e.lsm_status(t).unwrap().frozen, 0);
    insert(&e, t, -1..0);
    assert_eq!(keys_of(&e, t).len() as i64, k + 1);
}

/// Spec "Write stall", help (reviews 13b-5, 13b-16): without an executor a committer stalled
/// by frozen memtables flushes one, and one stalled by `l0_stop` level-0 runs runs the steps of
/// one compaction; every commit succeeds, nothing times out, the help calls are counted.
#[test]
fn without_an_executor_stalled_committers_help() {
    let mut cfg = config(1_024);
    cfg.lsm.l0_stop = 3; // l0_trigger 2: the stall's help picks the level-0 compaction
    let vfs = SimVfs::new(2);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // an entry: flushes install durably, compactions can run
    for k in 0..200 {
        insert(&e, t, k * 3..k * 3 + 3);
        let s = e.lsm_status(t).unwrap();
        assert!(s.frozen <= 2 && s.row_runs[0] <= 3, "{s:?}");
    }
    let stats = e.lsm_stats();
    assert!(stats.stalls > 0 && stats.help_calls > 0, "{stats:?}");
    assert!(
        stats.compactions > 0,
        "the level-0 rule's help compacted: {stats:?}"
    );
    assert_eq!(stats.stall_timeouts, 0);
    assert_eq!(keys_of(&e, t), (0..600).collect::<Vec<_>>());
    drop(e);
    let e = Engine::open(shared(&vfs.crash(2)), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..600).collect::<Vec<_>>());
}

/// Review 13b-3.1 (test plan, "Table without an entry, no executor"): a freshly created table
/// with tiny memtables takes thousands of commits without a timeout: stalled committers flush
/// in memory (no manifest write, WAL retention unchanged) and never checkpoint; the next
/// checkpoint creates the entry naming every uninstalled run, and a reopen reads every row.
#[test]
fn a_fresh_table_with_tiny_memtables_takes_thousands_of_commits() {
    let cfg = config(4_096);
    let vfs = SimVfs::new(3);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let checkpoint_ts = e.current_manifest().checkpoint_ts;
    let first_segment = nexdb_log::wal::list_segments(&vfs).unwrap()[0].0;
    for k in 0..2_000 {
        insert(&e, t, k..k + 1);
    }
    let status = e.lsm_status(t).unwrap();
    assert!(!status.has_entry);
    assert!(status.uninstalled > 10, "{status:?}");
    // Manifests written meanwhile are id-lease extensions only.
    let m = e.current_manifest();
    assert!(m.checkpoint_ts == checkpoint_ts && !m.tables.contains_key(&t));
    assert_eq!(
        nexdb_log::wal::list_segments(&vfs).unwrap()[0].0,
        first_segment,
        "WAL retention unchanged"
    );
    let stats = e.lsm_stats();
    assert_eq!((stats.stall_timeouts, stats.task_checkpoints), (0, 0));
    assert!(stats.help_calls > 0);
    e.checkpoint().unwrap();
    let entry = lsm_entry(&e, t);
    assert_eq!(e.lsm_status(t).unwrap().uninstalled, 0);
    assert!(entry.rows.levels[0].len() > 10);
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..2_000).collect::<Vec<_>>());
    assert_eq!(e.recovery_report().replayed, 0);
}

// ---------------------------------------------------------------------------------------------
// Storage rules
// ---------------------------------------------------------------------------------------------

/// Spec "Storage tasks", the age rule (the flushing rule of ADR 0017): an active memtable with
/// one entry is frozen and flushed once it is older than `max_memtable_age` (`SimClock`), so
/// the next checkpoint releases its WAL.
#[test]
fn the_age_rule_freezes_and_flushes_an_old_memtable() {
    let clock = SimClock::new();
    let mut cfg = config(1 << 20);
    cfg.clock = clock.clone();
    let vfs = SimVfs::new(4);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    insert(&e, t, 0..1);
    let committed = e.visible_ts();
    clock.advance(Duration::from_secs(59));
    e.maintain_storage();
    assert!(e.lsm_status(t).unwrap().active_since.is_some(), "not yet");
    clock.advance(Duration::from_secs(2));
    assert!(e.maintain_storage());
    let status = e.lsm_status(t).unwrap();
    assert_eq!(
        (status.active_since, status.frozen, status.row_runs[0]),
        (None, 0, 1)
    );
    assert_eq!(e.lsm_stats().age_freezes, 1);
    assert!(lsm_entry(&e, t).replay_from >= committed);
    for k in 1..40 {
        insert(&e, TableId::ZERO, k * 10..k * 10 + 1);
    }
    e.checkpoint().unwrap();
    let segments = nexdb_log::wal::list_segments(&vfs).unwrap();
    assert!(
        segments[0].0 > committed,
        "the WAL holding the entry is released"
    );
}

/// Spec "Storage tasks", the budget rule: while all memtables exceed half the write buffer,
/// the storage step freezes the largest active memtable (and then flushes it).
#[test]
fn the_budget_rule_freezes_the_largest_memtable() {
    let mut cfg = config(1 << 20);
    cfg.lsm.memory_budget = 64 << 10; // write buffer 16 KiB
    let e = Engine::create(Arc::new(SimVfs::new(5)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    insert(&e, t, 0..10);
    insert(&e, u, 0..120);
    let (st, su) = (e.lsm_status(t).unwrap(), e.lsm_status(u).unwrap());
    assert!(st.active_bytes + su.active_bytes > 8 << 10, "{st:?} {su:?}");
    assert!(e.maintain_storage());
    assert!(e.lsm_stats().budget_freezes >= 1);
    let after = e.lsm_status(u).unwrap();
    assert!(
        after.active_bytes < su.active_bytes / 10,
        "the largest was frozen: {after:?}"
    );
    assert!(after.flushes >= 1);
    assert_eq!(
        e.lsm_status(t).unwrap().active_bytes,
        st.active_bytes,
        "the smaller one was not"
    );
    assert_eq!(keys_of(&e, u).len(), 120);
}

/// Review 13b-11: a run block corrupted on disk stops its tree's compaction
/// (`corrupt_trees`); commits to that table fail fast with `StorageCorrupted` in `prepare`
/// (nothing written, not poisoned), reads of other keys still work, another table commits,
/// and the corrupt table's memtables are excluded from the global write-buffer rule.
#[test]
fn a_corrupt_tree_fails_its_commits_fast() {
    let mut cfg = config(1 << 20);
    cfg.lsm.memory_budget = 64 << 10; // write buffer 16 KiB
    cfg.lsm.l0_trigger = 100;
    let vfs = SimVfs::new(6);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    e.checkpoint().unwrap();
    // Two overlapping row runs (inserts, then updates of the same rows): a merge, which
    // reads the blocks.
    insert(&e, t, 0..20);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let tx = e.begin_read_only();
    let ids: Vec<_> = tx.scan(t).unwrap().into_iter().map(|(id, _)| id).collect();
    drop(tx);
    let mut tx = e.begin();
    for (k, id) in ids.iter().enumerate() {
        let k = i64::try_from(k).unwrap();
        tx.update(t, *id, Row::new(vec![Value::Int64(k), Value::text("u")]))
            .unwrap();
    }
    tx.commit().unwrap();
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let run = lsm_entry(&e, t).rows.levels[0][0].clone();
    drop(e);
    // Flip a byte inside the first data block of a row run.
    let name = nexdb_log::files::file_name(run.file.id, nexdb_log::files::FileKind::Run);
    let mut bytes = vfs.open(&name).unwrap().read_all().unwrap();
    bytes[40] ^= 0xff;
    vfs.remove(&name).unwrap();
    let mut f = vfs.create(&name).unwrap();
    f.append(&bytes).unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
    cfg.lsm.l0_trigger = 2;
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    // A big active memtable of t (above the whole write buffer), then the compaction meets
    // the corrupt block.
    insert(&e, t, 1_000..1_400);
    assert!(e.lsm_status(t).unwrap().memtable_bytes > 16 << 10);
    e.maintain_storage();
    assert_eq!(e.lsm_stats().corrupt_trees, 1);
    assert!(e.lsm_status(t).unwrap().corrupt[0]);
    let visible = e.visible_ts();
    let mut tx = e.begin();
    tx.insert(t, row(-5)).unwrap();
    assert!(matches!(tx.commit(), Err(Error::StorageCorrupted { .. })));
    assert_eq!(e.visible_ts(), visible, "nothing written");
    assert!(
        e.begin_read_only()
            .get_by_pk(t, &Value::Int64(1_005))
            .unwrap()
            .is_some(),
        "reads of other keys work"
    );
    let stalls = e.lsm_stats().stalls;
    insert(&e, u, 0..5);
    assert_eq!(
        e.lsm_stats().stalls,
        stalls,
        "the corrupt table's memtable is ignored"
    );
    assert_eq!(keys_of(&e, u), (0..5).collect::<Vec<_>>());
    assert!(!e.maintain_storage() || e.lsm_stats().corrupt_trees == 1);
}

/// Spec "Checkpoint task": a table without an entry with `l0_trigger` uninstalled runs
/// requests a checkpoint, which the checkpoint task's step (here through `maintain()`) runs;
/// it creates the entry, after which compactions run.
#[test]
fn an_entry_less_table_requests_a_checkpoint() {
    let e = Engine::create(Arc::new(SimVfs::new(7)), config(1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    for round in 0..2 {
        insert(&e, t, round * 10..round * 10 + 10);
        assert!(e.lsm_freeze(t).unwrap());
    }
    while e.maintain() == Step::Progress {}
    let stats = e.lsm_stats();
    assert_eq!((stats.checkpoint_requests, stats.task_checkpoints), (1, 1));
    assert!(e.lsm_status(t).unwrap().has_entry);
    assert!(stats.compactions + e.lsm_stats().compactions > 0);
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
}

/// The checkpoint task's WAL-volume rule (ADR 0018): after `checkpoint_wal_bytes` of WAL the
/// checkpoint step checkpoints; below it, it does nothing.
#[test]
fn the_checkpoint_task_follows_wal_volume() {
    let mut cfg = config(1 << 20);
    cfg.lsm.checkpoint_wal_bytes = 4_096;
    let e = Engine::create(Arc::new(SimVfs::new(8)), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..2);
    e.checkpoint().unwrap();
    e.maintain_storage();
    assert_eq!(e.lsm_stats().task_checkpoints, 0);
    let n = e.current_manifest().n;
    for k in 0..60 {
        insert(&e, t, k * 3 + 10..k * 3 + 13);
    }
    e.maintain_storage();
    assert!(e.lsm_stats().task_checkpoints >= 1);
    assert!(e.current_manifest().n > n);
}

// ---------------------------------------------------------------------------------------------
// Crash at every operation
// ---------------------------------------------------------------------------------------------

/// Exit criterion 4: a crash at every operation of a flush of a table with an entry.
#[test]
fn a_flush_crashed_at_every_operation() {
    let cfg = config(1 << 20);
    let fixture = || {
        let vfs = SimVfs::new(10);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        insert(&e, t, 0..30);
        assert!(e.lsm_freeze(t).unwrap());
        insert(&e, t, 30..35);
        (vfs, e, t, (0..35).collect())
    };
    let n = crash_at_every_operation("flush", &cfg, &fixture, &|e| {
        let _ = e.lsm_flush(TableId::ZERO);
    });
    eprintln!("{n} crash points of a flush");
}

/// Exit criterion 4: an entry-less table's in-memory flush and its creating checkpoint (the
/// `Replace(LsmEntry)` naming the run), crashed at every operation; before the checkpoint
/// install the run is an orphan and the WAL from `created_at` replays its rows.
#[test]
fn an_entry_less_flush_and_its_creating_checkpoint_crashed_at_every_operation() {
    let cfg = config(1 << 20);
    let fixture = || {
        let vfs = SimVfs::new(11);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        insert(&e, t, 0..30);
        assert!(e.lsm_freeze(t).unwrap());
        insert(&e, t, 30..35);
        (vfs, e, t, (0..35).collect())
    };
    let n = crash_at_every_operation("entry-less flush + checkpoint", &cfg, &fixture, &|e| {
        if e.lsm_flush(TableId::ZERO).is_ok() {
            let _ = e.checkpoint();
        }
    });
    eprintln!("{n} crash points of an entry-less flush and its checkpoint");
}

/// Exit criterion 4: a recovery that spills during replay (a table with an entry, and one
/// created in the replayed tail) and installs the spills at its re-persist, crashed at every
/// operation of `Engine::open`.
#[test]
fn a_spilling_recovery_crashed_at_every_operation() {
    let cfg = config(2_048);
    let make = || {
        let vfs = SimVfs::new(12);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        e.checkpoint().unwrap();
        // The storage would flush these; without help or tasks before the crash, the WAL
        // holds them (a huge timeout keeps commits out of the stall's way: no help needed
        // with max_frozen high).
        for k in 0..12 {
            insert(&e, t, k * 5..k * 5 + 5);
        }
        let (u, _) = e.create_table(table("u")).unwrap();
        for k in 0..12 {
            insert(&e, u, k * 5..k * 5 + 5);
        }
        drop(e);
        (vfs, t, u)
    };
    let (vfs, _, _) = make();
    let start = vfs.ops();
    let e = Engine::open(shared(&vfs), cfg.clone()).unwrap();
    let total = vfs.ops() - start;
    assert!(e.recovery_report().checkpointed);
    drop(e);
    for k in 0..=total {
        let (vfs, t, u) = make();
        vfs.halt_after(k);
        if let Ok(e) = Engine::open(shared(&vfs), cfg.clone()) {
            drop(e);
        }
        let crashed = vfs.crash(k);
        let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        assert_eq!(keys_of(&e, t), (0..60).collect::<Vec<_>>(), "op {k}");
        assert_eq!(keys_of(&e, u), (0..60).collect::<Vec<_>>(), "op {k}");
        settle(&crashed, e, u, &cfg, &format!("spilling recovery: op {k}"));
    }
    eprintln!("{total} crash points of a spilling recovery");
}

/// The lost-run scenario end to end with a crash at every operation of the naming
/// checkpoint C2 (from its capture on): T has an entry and the uninstalled run R2 (flushed in
/// memory between the creating checkpoint's capture and install); C2 names it with
/// `AddL0Runs` and truncates the WAL; recovery reads R2's rows at every crash point.
#[test]
fn the_lost_run_scenario_crashed_at_every_operation_of_the_naming_checkpoint() {
    let cfg = config(1 << 20);
    let fixture = || {
        let vfs = SimVfs::new(13);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        insert(&e, t, 0..5);
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = fired.clone();
        e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
            if !f.swap(true, std::sync::atomic::Ordering::SeqCst) {
                insert(inner, t, 100..110);
                assert!(inner.lsm_freeze(t).unwrap());
                assert!(inner.lsm_flush(t).unwrap());
                assert!(inner.lsm_flush(t).unwrap());
            }
        })));
        e.checkpoint().unwrap();
        e.set_checkpoint_hook(None);
        assert_eq!(e.lsm_status(t).unwrap().uninstalled, 1);
        let (u, _) = e.create_table(table("u")).unwrap();
        for k in 0..30 {
            insert(&e, u, k * 4..k * 4 + 4);
        }
        let mut expected: Vec<i64> = (0..5).collect();
        expected.extend(100..110);
        (vfs, e, t, expected)
    };
    let n = crash_at_every_operation("lost-run C2", &cfg, &fixture, &|e| {
        let _ = e.checkpoint();
    });
    eprintln!("{n} crash points of the naming checkpoint");
}

// ---------------------------------------------------------------------------------------------
// Failed checkpoints
// ---------------------------------------------------------------------------------------------

/// Review of 13b item 1, finding 3: a checkpoint whose `write_checkpoint` flushed a frozen
/// memtable of T with its own durable install, then failed at a later table's read, retires
/// no run of T: the file survives the next checkpoint's cleanup and T reads it after a reopen.
#[test]
fn a_failed_checkpoint_retires_no_durably_installed_run() {
    let faults = ReadFaults::new("z");
    let mut cfg = config(1 << 20);
    cfg.read_faults = Some(faults.clone());
    let vfs = SimVfs::new(14);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (z, _) = e.create_table(table("z")).unwrap();
    e.checkpoint().unwrap();
    insert(&e, t, 0..20);
    insert(&e, z, 0..2);
    assert!(e.lsm_freeze(t).unwrap());
    faults.fail_reads(true);
    assert!(e.checkpoint().is_err());
    faults.fail_reads(false);
    let runs = e.lsm_run_ids(t);
    assert!(!runs.is_empty());
    assert_eq!(
        lsm_entry(&e, t).rows.levels[0].len(),
        1,
        "installed by the flush"
    );
    e.checkpoint().unwrap();
    for id in &runs {
        let name = nexdb_log::files::file_name(*id, nexdb_log::files::FileKind::Run);
        assert!(
            vfs.list().unwrap().contains(&name),
            "{name} survives the cleanup"
        );
    }
    assert_only_referenced_runs(&vfs, &e, "after the failed checkpoint");
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
}

/// Review of 13b item 1, finding 3: an entry-less table whose checkpoint flushes ran (in
/// memory), then the checkpoint fails at a later table: its runs stay uninstalled and
/// readable, the next checkpoint's `Replace` names them, and exactly the referenced runs
/// remain.
#[test]
fn a_failed_checkpoint_leaves_an_entry_less_tables_runs_uninstalled() {
    let faults = ReadFaults::new("z");
    let mut cfg = config(1 << 20);
    cfg.read_faults = Some(faults.clone());
    let vfs = SimVfs::new(15);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (z, _) = e.create_table(table("a")).unwrap(); // placeholder id 0
    let _ = z;
    let (t, _) = e.create_table(table("t")).unwrap();
    let (z, _) = e.create_table(table("z")).unwrap();
    insert(&e, t, 0..20);
    insert(&e, z, 0..2);
    faults.fail_reads(true);
    assert!(e.checkpoint().is_err());
    faults.fail_reads(false);
    let status = e.lsm_status(t).unwrap();
    assert!(!status.has_entry);
    assert_eq!((status.uninstalled, status.frozen), (1, 0));
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
    let runs = e.lsm_run_ids(t);
    e.checkpoint().unwrap();
    let entry = lsm_entry(&e, t);
    let named: Vec<_> = entry
        .rows
        .runs()
        .chain(entry.keys.runs())
        .map(|r| r.file.id)
        .collect();
    for id in &runs {
        assert!(named.contains(id), "the next checkpoint names run {id:?}");
    }
    assert_only_referenced_runs(&vfs, &e, "after the naming checkpoint");
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&e, t), (0..20).collect::<Vec<_>>());
}
