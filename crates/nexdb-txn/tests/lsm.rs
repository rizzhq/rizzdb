//! Phase 13b item 5 at the engine level: LSM tables created, checkpointed (the creating
//! `Replace`) and reopened (`plan`'s entry checks pass, runs opened from the manifest); the
//! lost-run scenario end to end (WAL truncated below the naming checkpoint, then a crash); the
//! `installed` race (a flush waiting for the manifest mutex while `installed` builds its
//! `Version`); replay spills named by the re-persist; mixed databases; the storage kind of a
//! table created in a replayed tail. Flushes and compactions are driven by the test hooks
//! (`lsm_freeze`, `lsm_flush`, `lsm_compact`); the storage tasks are item 6.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // real threads in the race test

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nexdb_core::{ColumnDef, ColumnId, DataType, Error, Row, RowId, TableDefInput, TableId, Value};
use nexdb_log::manifest::{LsmEntry, TableComponent};
use nexdb_log::{DurableConfig, SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage};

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

fn config(storage: RowStorage, memtable: usize) -> EngineConfig {
    EngineConfig {
        work_batch: 3,
        row_storage: storage,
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

/// A table created after the current manifest: its flushes install in memory only; the next
/// checkpoint creates its entry with one `Replace(LsmEntry)` naming every uninstalled run;
/// `plan`'s entry checks pass at the reopen, which reads every row (and replays nothing).
#[test]
fn an_entry_less_table_is_checkpointed_and_reopened() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    for round in 0..4 {
        insert(&e, t, round * 10..round * 10 + 10);
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    let status = e.lsm_status(t).unwrap();
    assert!(!status.has_entry);
    assert_eq!((status.uninstalled, status.row_runs[0]), (4, 4));
    assert!(!e.current_manifest().tables.contains_key(&t));
    insert(&e, t, 40..45); // the active memtable: frozen and flushed by the checkpoint
    e.checkpoint().unwrap();
    let entry = lsm_entry(&e, t);
    assert_eq!(entry.rows.levels[0].len(), 5);
    assert_eq!(entry.keys.levels[0].len(), 5);
    assert_eq!(entry.replay_from, e.visible_ts());
    let status = e.lsm_status(t).unwrap();
    assert_eq!((status.uninstalled, status.frozen), (0, 0));
    assert!(status.has_entry);
    let expected: Vec<i64> = (0..45).collect();
    assert_eq!(keys_of(&e, t), expected);
    // Durable flushes from now on: a flush edits the entry.
    insert(&e, t, 45..50);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let after = lsm_entry(&e, t);
    assert_eq!(after.rows.levels[0].len(), 6);
    assert!(after.replay_from > entry.replay_from);
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    // The flush raised the table's replay point past the last commit: its mutations are not
    // applied again (the system component still replays the record's meta).
    assert_eq!(e.recovery_report().min_replay_from, entry.replay_from);
    assert_eq!(keys_of(&e, t), (0..50).collect::<Vec<_>>());
    let tx = e.begin_read_only();
    assert_eq!(
        tx.get_by_pk(t, &Value::Int64(7)).unwrap().map(|(_, r)| r),
        Some(row(7))
    );
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 6);
}

/// Exactly the files the manifest references (and the WAL) remain after a cleanup.
fn assert_only_referenced_runs(vfs: &SimVfs, e: &EngineInner) {
    let referenced: std::collections::BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| nexdb_log::files::file_name(f.id, kind))
        .collect();
    for name in vfs.list().unwrap() {
        if name.ends_with(".run") {
            assert!(referenced.contains(&name), "unreferenced run {name}");
        }
    }
}

/// The lost-run scenario end to end (review of 13b item 1, finding 1): an entry-less table T;
/// the checkpoint at C captures T; between the capture and the install T's next memtable
/// (frozen at f2 > C) is flushed in memory as R2; the creating `Replace` at C cannot name R2.
/// A later checkpoint at C2 with T otherwise clean must name R2 (`AddL0Runs { [R2], C2 }`);
/// its cleanup truncates the WAL below C2; after a crash the reopen reads R2's rows from the
/// manifest. (Hand-checked once: with uninstalled runs not making the ticket dirty, the rows
/// committed at f2 are lost at the reopen.)
#[test]
fn the_lost_run_scenario_end_to_end() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..5);
    let fired = Arc::new(AtomicBool::new(false));
    let f = fired.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
        if f.swap(true, Ordering::SeqCst) {
            return;
        }
        // Between the capture at C and the install: R2, frozen at f2 > C, flushed in memory
        // (after the capture's own memtable, oldest first).
        insert(inner, t, 100..110);
        assert!(inner.lsm_freeze(t).unwrap());
        assert!(inner.lsm_flush(t).unwrap());
        assert!(inner.lsm_flush(t).unwrap());
    })));
    e.checkpoint().unwrap();
    assert!(fired.load(Ordering::SeqCst));
    e.set_checkpoint_hook(None);
    let entry = lsm_entry(&e, t);
    assert_eq!(entry.rows.levels[0].len(), 1, "R2 is not named at C");
    assert_eq!(e.lsm_status(t).unwrap().uninstalled, 1);
    // Other commits (another table) move the WAL on; T stays otherwise clean.
    let (u, _) = e.create_table(table("u")).unwrap();
    for k in 0..30 {
        insert(&e, u, k * 4..k * 4 + 4);
    }
    let status = e.lsm_status(t).unwrap();
    assert_eq!((status.frozen, status.active_since), (0, None));
    e.checkpoint().unwrap();
    let entry = lsm_entry(&e, t);
    assert_eq!(entry.rows.levels[0].len(), 2, "C2 names R2");
    assert_eq!(e.lsm_status(t).unwrap().uninstalled, 0);
    // The WAL holding R2's commit is gone.
    let segments = nexdb_log::wal::list_segments(&vfs).unwrap();
    assert!(
        segments[0].0 > entry.rows.levels[0][0].max_ts,
        "{segments:?}"
    );
    assert_only_referenced_runs(&vfs, &e);
    drop(e);
    let crashed = vfs.crash(0);
    let e = Engine::open(shared(&crashed), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let mut expected: Vec<i64> = (0..5).collect();
    expected.extend(100..110);
    assert_eq!(keys_of(&e, t), expected);
}

/// The `installed` race (review of 13b item 1, finding 2): while the creating checkpoint's
/// `installed` sits between its `Version` build and its swap (deterministic hook, manifest
/// mutex held), another thread flushes the same table's newer frozen memtable; the flush waits
/// for the manifest mutex, so the final root holds its runs, they are named by the manifest
/// (a durable install after the entry exists) or uninstalled, and the rows survive a reopen.
#[test]
fn a_flush_waits_for_installed_and_its_run_is_never_lost() {
    let vfs = SimVfs::new(3);
    let e = Arc::new(Engine::create(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..5);
    // Between the capture and the write: a memtable frozen at f2 > C, left frozen.
    let once = Arc::new(AtomicBool::new(false));
    let o = once.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
        if !o.swap(true, Ordering::SeqCst) {
            insert(inner, t, 100..105);
            assert!(inner.lsm_freeze(t).unwrap());
        }
    })));
    let finished = Arc::new(AtomicBool::new(false));
    let handle = Arc::new(std::sync::Mutex::new(None));
    let (engine, done, h) = (Arc::downgrade(&e), finished.clone(), handle.clone());
    let hooked = Arc::new(AtomicBool::new(false));
    let hk = hooked.clone();
    e.set_lsm_install_hook(
        t,
        Some(Arc::new(move || {
            if hk.swap(true, Ordering::SeqCst) {
                return;
            }
            let engine = engine.upgrade().unwrap();
            let thread_done = done.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            *h.lock().unwrap() = Some(std::thread::spawn(move || {
                tx.send(()).unwrap();
                let flushed = engine.lsm_flush(t);
                thread_done.store(true, Ordering::SeqCst);
                flushed
            }));
            rx.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(
                !done.load(Ordering::SeqCst),
                "the flush must wait for the manifest mutex"
            );
        })),
    )
    .unwrap();
    e.checkpoint().unwrap();
    assert!(hooked.load(Ordering::SeqCst));
    let thread = handle.lock().unwrap().take().unwrap();
    assert!(thread.join().unwrap().unwrap(), "the flush ran");
    e.set_lsm_install_hook(t, None).unwrap();
    e.set_checkpoint_hook(None);
    let status = e.lsm_status(t).unwrap();
    assert_eq!(status.frozen, 0);
    assert_eq!(status.row_runs[0], 2, "the final root holds both runs");
    let entry = lsm_entry(&e, t);
    let named = entry.rows.levels[0].len() + status.uninstalled;
    assert_eq!(named, 2, "R2 is named by the manifest or uninstalled");
    let mut expected: Vec<i64> = (0..5).collect();
    expected.extend(100..105);
    assert_eq!(keys_of(&e, t), expected);
    e.checkpoint().unwrap();
    let e = Arc::into_inner(e).unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    assert_eq!(keys_of(&e, t), expected);
}

/// Spec "Replay": a WAL tail longer than several memtables spills during replay (runs
/// installed in memory, no manifest mid-replay); the re-persist names every spilled run
/// (`AddL0Runs` for a table with an entry, the creating `Replace` for one created in the
/// tail); a second reopen replays nothing and reads the same rows.
#[test]
fn replay_spills_are_named_by_the_re_persist() {
    let vfs = SimVfs::new(4);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, 2_048)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // t has an entry
    for k in 0..40 {
        insert(&e, t, k * 5..k * 5 + 5);
    }
    let (u, _) = e.create_table(table("u")).unwrap(); // created in the tail
    for k in 0..40 {
        insert(&e, u, k * 5..k * 5 + 5);
    }
    let frozen = e.lsm_status(t).unwrap().frozen;
    assert!(frozen >= 2, "tiny memtables froze at runtime: {frozen}");
    let manifests_before = e.current_manifest().n;
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 2_048)).unwrap();
    let report = e.recovery_report().clone();
    assert!(report.replayed > 0 && report.checkpointed);
    let expected: Vec<i64> = (0..200).collect();
    for x in [t, u] {
        assert_eq!(keys_of(&e, x), expected);
        let status = e.lsm_status(x).unwrap();
        assert_eq!(status.uninstalled, 0, "the re-persist named every spill");
        assert_eq!(status.spills_skipped, 0);
        assert!(status.row_runs[0] >= 2, "{status:?}");
        let entry = lsm_entry(&e, x);
        assert_eq!(entry.rows.levels[0].len(), status.row_runs[0]);
    }
    // The pre-replay lease extension and the re-persist: no manifest mid-replay.
    assert!(e.current_manifest().n <= manifests_before + 2);
    assert_only_referenced_runs(&vfs, &e);
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 2_048)).unwrap();
    assert_eq!(e.recovery_report().replayed, 0);
    for x in [t, u] {
        assert_eq!(keys_of(&e, x), expected);
    }
    // Compaction runs on the reopened tables (entries, no uninstalled runs).
    assert!(e.lsm_compact(t).unwrap());
    assert_eq!(keys_of(&e, t), expected);
}

/// Mixed databases (spec "Mixed databases"): a reference database opened with
/// `RowStorage::Lsm` keeps its full-state table and creates LSM tables beside it; both
/// survive checkpoints and reopens; opening it with `RowStorage::Reference` fails with
/// `Unsupported` naming the LSM table, also for an LSM table created in a replayed tail.
#[test]
fn mixed_databases_keep_each_tables_kind() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(shared(&vfs), config(RowStorage::Reference, 4_096)).unwrap();
    let (r, _) = e.create_table(table("r")).unwrap();
    insert(&e, r, 0..10);
    e.checkpoint().unwrap();
    assert!(e.lsm_status(r).is_none());
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 4_096)).unwrap();
    assert!(
        e.lsm_status(r).is_none(),
        "the existing table stays full-state"
    );
    let (l, _) = e.create_table(table("l")).unwrap();
    assert!(e.lsm_status(l).is_some());
    insert(&e, l, 0..20);
    insert(&e, r, 10..20);
    drop(e); // `l` was created in the WAL tail
    let unsupported = |vfs: &SimVfs| {
        let Err(Error::Unsupported { message }) =
            Engine::open(shared(vfs), config(RowStorage::Reference, 4_096))
        else {
            panic!("an LSM table under RowStorage::Reference")
        };
        assert!(
            message.contains("table l is stored as an LSM tree"),
            "{message}"
        );
    };
    unsupported(&vfs.crash(0));
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 4_096)).unwrap();
    let expected: Vec<i64> = (0..20).collect();
    assert_eq!(keys_of(&e, r), expected);
    assert_eq!(keys_of(&e, l), expected);
    let m = e.current_manifest();
    assert!(matches!(m.tables[&r], TableComponent::FullState(_)));
    assert!(matches!(m.tables[&l], TableComponent::Lsm(_)));
    drop(e);
    unsupported(&vfs);
}

/// An LSM table's rows read by key and by `RowId` through transactions, with updates and
/// deletes across flushes and a compaction (the authority's paths through `Txn`).
#[test]
fn transactions_read_through_flushes_and_compactions() {
    let vfs = SimVfs::new(6);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let mut ids: Vec<RowId> = Vec::new();
    {
        let mut tx = e.begin();
        for k in 0..20 {
            ids.push(tx.insert(t, row(k)).unwrap());
        }
        tx.commit().unwrap();
    }
    for round in 0..3 {
        let mut tx = e.begin();
        for (k, id) in ids.iter().enumerate().skip(round).step_by(3) {
            let k = i64::try_from(k).unwrap();
            tx.update(t, *id, Row::new(vec![Value::Int64(k), Value::Null]))
                .unwrap();
        }
        tx.commit().unwrap();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    {
        let mut tx = e.begin();
        tx.delete(t, ids[0]).unwrap();
        tx.commit().unwrap();
    }
    e.gc();
    while e.lsm_compact(t).unwrap() {}
    assert!(e.lsm_status(t).unwrap().compactions > 0);
    let tx = e.begin_read_only();
    assert_eq!(tx.get(t, ids[0]).unwrap(), None);
    assert_eq!(tx.get_by_pk(t, &Value::Int64(0)).unwrap(), None);
    assert_eq!(
        tx.get_by_pk(t, &Value::Int64(5)).unwrap(),
        Some((ids[5], Row::new(vec![Value::Int64(5), Value::Null])))
    );
    assert_eq!(tx.scan(t).unwrap().len(), 19);
    let range = nexdb_core::KeyRange {
        lower: std::ops::Bound::Included(Value::Int64(3)),
        upper: std::ops::Bound::Excluded(Value::Int64(8)),
    };
    assert_eq!(tx.scan_range(t, &range).unwrap().len(), 5);
    drop(tx);
    // A key re-inserted after its delete.
    let mut tx = e.begin();
    let again = tx.insert(t, row(0)).unwrap();
    tx.commit().unwrap();
    let tx = e.begin_read_only();
    assert_eq!(
        tx.get_by_pk(t, &Value::Int64(0)).unwrap(),
        Some((again, row(0)))
    );
}

/// `LockClass::Lsm` (the `install` mutex and the root cell) records holds with lock statistics
/// on; the install work per hold stays within `WORK_BOUND`.
#[test]
fn lsm_holds_are_recorded() {
    let vfs = SimVfs::new(7);
    let e = Engine::create(
        shared(&vfs),
        EngineConfig {
            lock_stats: true,
            ..config(RowStorage::Lsm, 1 << 20)
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..10);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let _ = keys_of(&e, t);
    let stats: std::collections::BTreeMap<_, _> = e.lock_stats().into_iter().collect();
    let lsm = &stats[&nexdb_txn::LockClass::Lsm];
    assert!(lsm.count > 0);
    assert!(lsm.max_work <= 1_024);
}
