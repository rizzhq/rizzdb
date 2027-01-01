//! Online builds of non-unique ordered indexes on every storage (docs/internals/indexes-and-segments.md).
//!
//! `create_ordered_index` returns at `T0`; the backfill runs as maintenance (driven here by
//! `build_step`, `wait_index_ready` or a thread executor); the ready index equals a fresh
//! build (a filtered, sorted scan) after writes during the build, compactions of the building
//! tree, spills of the sort buffer and restarts from each persisted build state.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexColumn, IndexId, KeyRange, Row, RowId,
    TableDefInput, TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, Step};

const TEAM: ColumnId = ColumnId::new(1);
const WAIT: Duration = Duration::from_secs(30);

/// `t(k Int64 key, team Int64 NULL, v Int64)`.
fn table() -> TableDefInput {
    let c = |name: &str, nullable| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("t"),
        columns: vec![c("k", false), c("team", true), c("v", false)],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, team: Option<i64>, v: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        team.map_or(Value::Null, Value::Int64),
        Value::Int64(v),
    ])
}

/// Tiny LSM settings with a 2 KiB sort buffer (builds spill, trees flush and compact) and
/// scan chunks of 64 rows.
fn config(storage: RowStorage) -> EngineConfig {
    let mut c = EngineConfig {
        row_storage: storage,
        lsm: LsmConfig {
            backfill_buffer_bytes: 2 << 10,
            ..LsmConfig::tiny()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    c.test.work_batch = 64;
    c
}

const STORAGES: [RowStorage; 3] = [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column];

/// Every non-NULL team in index order, as `index_entries` must return them.
fn all_teams() -> KeyRange {
    let col = IndexColumn {
        data_type: DataType::Int64,
        nullable: true,
        desc: false,
    };
    KeyRange::index(
        &[col],
        &[],
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
    )
    .unwrap()
}

/// The index read equals a fresh build: the rows with a non-NULL team, by `(team, RowId)`.
fn assert_fresh(e: &Engine, t: TableId, i: IndexId) {
    let tx = e.begin_read_only();
    let mut want: Vec<(i64, RowId)> = tx
        .scan(t)
        .unwrap()
        .into_iter()
        .filter_map(|(id, r)| match r.values()[1] {
            Value::Int64(team) => Some((team, id)),
            _ => None,
        })
        .collect();
    want.sort_unstable();
    let got: Vec<(i64, RowId)> = tx
        .index_entries(i, &all_teams(), None)
        .unwrap()
        .into_iter()
        .map(|(tuple, id)| match tuple[0] {
            Value::Int64(team) => (team, id),
            ref v => panic!("{v:?}"),
        })
        .collect();
    assert_eq!(got, want);
    assert_eq!(
        tx.index_range(i, &all_teams(), None).unwrap().len(),
        want.len()
    );
}

fn load(e: &Engine, t: TableId, n: i64) -> Vec<RowId> {
    let mut ids = Vec::new();
    for chunk in (0..n).collect::<Vec<_>>().chunks(200) {
        let mut tx = e.begin();
        for &k in chunk {
            let team = (k % 7 != 0).then_some(k % 13);
            ids.push(tx.insert(t, row(k, team, k)).unwrap());
        }
        tx.commit().unwrap();
    }
    ids
}

/// Steps the build until it is ready or `stop` says so (no executor in these tests).
fn step_until(e: &Engine, i: IndexId, stop: impl Fn(&Engine) -> bool) {
    for _ in 0..1_000_000 {
        if stop(e) {
            return;
        }
        if e.build_step(i) == Step::Done {
            return;
        }
    }
    panic!("the build did not finish");
}

/// Exit 4: the build returns at `T0`, writes during the scan (updates of the indexed column,
/// deletes and re-inserts of scanned rows) and compactions of the building tree before the
/// install, and the ready index equals a fresh build; reads before `IndexReady` answer
/// `NotCovered`.
#[test]
fn a_build_with_writes_and_compactions_equals_a_fresh_build() {
    for storage in STORAGES {
        let vfs = SimVfs::new(1);
        let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let ids = load(&e, t, 1_500);
        let (i, t0) = e
            .create_ordered_index("t_team", t, vec![TEAM], false)
            .unwrap();
        assert!(t0 > rizzdb_core::Timestamp::ZERO);
        assert!(matches!(
            e.begin_read_only().index_entries(i, &all_teams(), None),
            Err(Error::NotCovered(_))
        ));
        // Half the scan, then writes to rows it has seen and not seen.
        for _ in 0..12 {
            e.build_step(i);
        }
        for round in 0..6usize {
            let mut tx = e.begin();
            for k in (round * 50..round * 50 + 40).step_by(3) {
                tx.update_columns(t, ids[k], &[(TEAM, Value::Int64(100 + k as i64))])
                    .unwrap();
            }
            tx.delete(t, ids[round * 50 + 41]).unwrap();
            tx.insert(t, row(10_000 + round as i64, Some(5), 0))
                .unwrap();
            tx.update_columns(t, ids[1_400 + round], &[(TEAM, Value::Null)])
                .unwrap();
            tx.commit().unwrap();
            if storage.is_lsm() {
                e.checkpoint_flushing().unwrap();
                while e.lsm_compact(t).unwrap() {}
            }
            e.build_step(i);
        }
        let t1 = e.wait_index_ready(i, WAIT).unwrap();
        assert!(t1 > t0);
        assert_fresh(&e, t, i);
        // Writes after the build, and a reopen.
        let mut tx = e.begin();
        tx.delete(t, ids[3]).unwrap();
        tx.update_columns(t, ids[4], &[(TEAM, Value::Int64(7))])
            .unwrap();
        tx.commit().unwrap();
        assert_fresh(&e, t, i);
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
        assert_fresh(&e, t, i);
    }
}

/// Tombstones survive the build (docs/internals/indexes-and-segments.md): rows the scan has seen are deleted and
/// their tuples changed after the scan's snapshot; the building tree is compacted with a
/// horizon above those deletes before the install (no reader holds them), and the ready
/// index has no stale entry.
#[test]
fn tombstones_written_after_the_scan_snapshot_survive_compactions() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(2);
        let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let ids = load(&e, t, 600);
        e.checkpoint_flushing().unwrap();
        let (i, _) = e
            .create_ordered_index("t_team", t, vec![TEAM], false)
            .unwrap();
        // The pin and the first chunk: the scan's snapshot is fixed.
        e.build_step(i);
        e.build_step(i);
        let pinned = e.index_build_state(i).unwrap();
        assert_eq!(pinned.phase, 1, "scanning");
        let mut tx = e.begin();
        for &id in ids.iter().step_by(4) {
            tx.delete(t, id).unwrap();
        }
        for &id in ids.iter().skip(1).step_by(4) {
            tx.update_columns(t, id, &[(TEAM, Value::Int64(999))])
                .unwrap();
        }
        tx.commit().unwrap();
        // Finish the scan (its pin then leaves), stop before the install, compact everything.
        step_until(&e, i, |e| {
            e.index_build_state(i).is_some_and(|s| s.phase >= 2)
        });
        for _ in 0..4 {
            e.checkpoint_flushing().unwrap();
            e.gc();
            while e.lsm_compact(t).unwrap() {}
        }
        e.wait_index_ready(i, WAIT).unwrap();
        assert_fresh(&e, t, i);
    }
}

/// Recovery (docs/internals/indexes-and-segments.md): a crash while `Building` (some of the tree flushed, the
/// scan half done) restarts the build at a new snapshot; one after the install and before
/// `IndexReady` (`Backfilled`) commits `IndexReady`. Both equal a fresh build.
#[test]
fn a_build_restarts_from_each_persisted_state() {
    for storage in STORAGES {
        for stop_phase in [1u8, 5] {
            let vfs = SimVfs::new(3);
            let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
            let (t, _) = e.create_table(table()).unwrap();
            let ids = load(&e, t, 800);
            let (i, _) = e
                .create_ordered_index("t_team", t, vec![TEAM], false)
                .unwrap();
            let mut tx = e.begin();
            tx.update_columns(t, ids[1], &[(TEAM, Value::Int64(42))])
                .unwrap();
            tx.commit().unwrap();
            step_until(&e, i, |e| {
                e.index_build_state(i).is_none_or(|s| {
                    s.phase >= stop_phase && (stop_phase != 1 || s.pin_ts.is_some())
                })
            });
            e.checkpoint_flushing().unwrap();
            drop(e);
            let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
            let mut tx = e.begin();
            tx.delete(t, ids[2]).unwrap();
            tx.commit().unwrap();
            e.wait_index_ready(i, WAIT).unwrap();
            assert_fresh(&e, t, i);
        }
    }
}

/// A writer whose snapshot predates the create is refused (`index_version`).
#[test]
fn refusals() {
    let e = Engine::create(Arc::new(SimVfs::new(4)), config(RowStorage::Lsm)).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let mut early = e.begin();
    let (i, _) = e
        .create_ordered_index("t_team", t, vec![TEAM], false)
        .unwrap();
    early.insert(t, row(1, Some(1), 1)).unwrap();
    assert_eq!(
        early.commit().unwrap_err(),
        Error::SchemaChanged { table: t }
    );
    e.wait_index_ready(i, WAIT).unwrap();
    assert_fresh(&e, t, i);
}

/// Exit 4: with a thread executor, a backfill held open by the build hook does not hold up
/// the table's commits: 400 writes commit while it is held, and the ready index equals a
/// fresh build.
#[test]
fn commits_proceed_during_a_held_backfill() {
    for storage in [RowStorage::Lsm, RowStorage::Reference] {
        let vfs = SimVfs::new(5);
        let e = Engine::create(
            Arc::new(vfs.clone()),
            EngineConfig {
                maintenance: rizzdb_txn::Maintenance::Executor(rizzdb_txn::WorkerPool::new(2)),
                ..config(storage)
            },
        )
        .unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 1_200);
        let held = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (h, en) = (held.clone(), entered.clone());
        e.set_build_hook(Some(Arc::new(move || {
            en.store(true, std::sync::atomic::Ordering::Release);
            while h.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        })));
        let (i, _) = e
            .create_ordered_index("t_team", t, vec![TEAM], false)
            .unwrap();
        if storage.is_lsm() {
            while !entered.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        for k in 0..400 {
            let mut tx = e.begin();
            tx.insert(t, row(100_000 + k, Some(k % 5), 0)).unwrap();
            tx.commit().unwrap();
        }
        held.store(false, std::sync::atomic::Ordering::Release);
        e.set_build_hook(None);
        e.wait_index_ready(i, WAIT).unwrap();
        assert_fresh(&e, t, i);
    }
}

/// Review of 6b/7a (1): a create whose `CreateIndex` append fails (`TransactionTooLarge`)
/// leaves no tree behind on LSM storage, so the next create (which gets the same id) builds
/// the index instead of taking the orphan's `Backfilled` state.
#[test]
fn a_failed_create_leaves_no_tree() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let e = Engine::create(Arc::new(SimVfs::new(6)), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let huge = "x".repeat(rizzdb_log::wal::MAX_RECORD + 1);
        assert!(matches!(
            e.create_ordered_index_empty(&huge, t, vec![TEAM], false),
            Err(Error::TransactionTooLarge { .. })
        ));
        assert_eq!(e.lsm_status(t).unwrap().index_trees, 0);
        load(&e, t, 300);
        e.checkpoint_flushing().unwrap();
        let (i, _) = e
            .create_ordered_index("t_team", t, vec![TEAM], false)
            .unwrap();
        e.wait_index_ready(i, WAIT).unwrap();
        assert_fresh(&e, t, i);
    }
}

/// Review of 6b/7a: `DROP COLUMN` of a column an index in `Building` uses is refused
/// (`ColumnInUse`, in the drained section), so no drop lands between `T0` and the scan.
#[test]
fn a_building_index_keeps_its_columns() {
    for storage in STORAGES {
        let e = Engine::create(Arc::new(SimVfs::new(7)), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 100);
        let (i, _) = e
            .create_ordered_index("t_team", t, vec![TEAM], false)
            .unwrap();
        assert!(matches!(
            e.drop_column(t, TEAM),
            Err(Error::ColumnInUse { .. })
        ));
        e.wait_index_ready(i, WAIT).unwrap();
        assert_fresh(&e, t, i);
    }
}

/// Review of 6b/7a (2): a replayed `CreateIndex` at or below the LSM entry's `replay_from`
/// (a flush installed after it, so the entry must list the tree) whose tree the entry lacks
/// is refused at open (the manifest is corrupt), not an empty tree that loses the flushed entries.
#[test]
fn an_entry_missing_a_replayed_index_tree_is_corrupt() {
    use rizzdb_log::Vfs;
    use rizzdb_log::checkpoint::{manifest_name, newest_valid_manifest};
    use rizzdb_log::manifest::TableComponent;
    let vfs = SimVfs::new(8);
    let e = Engine::create(Arc::new(vfs.clone()), config(RowStorage::Lsm)).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    e.checkpoint().unwrap();
    // `T0` above the checkpoint; a flush install raises the entry's `replay_from` past it.
    let (idx, _) = e
        .create_ordered_index_empty("t_team", t, vec![TEAM], false)
        .unwrap();
    load(&e, t, 50);
    e.lsm_freeze(t).unwrap();
    while e.lsm_flush(t).unwrap() {}
    drop(e);
    // A manifest whose entry lost the index tree.
    let names = vfs.list().unwrap();
    let mut m = newest_valid_manifest(&vfs, &names).unwrap().unwrap();
    let Some(TableComponent::Lsm(entry)) = m.tables.get_mut(&t) else {
        panic!("an LSM entry")
    };
    assert_eq!(entry.indexes.len(), 2, "the flush named PK and index trees");
    entry.indexes.retain(|e| e.index != idx);
    m.n += 1;
    let bytes = m.encode(vfs.random_u64()).unwrap();
    let mut f = vfs.create(&manifest_name(m.n)).unwrap();
    f.append(&bytes).unwrap();
    f.sync().unwrap();
    vfs.sync_dir().unwrap();
    let err = Engine::open(Arc::new(vfs.clone()), config(RowStorage::Lsm)).unwrap_err();
    assert!(
        matches!(err, Error::CheckpointCorrupted(ref c) if c.reason.contains("has no tree")),
        "{err:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Item 7b: unique builds
// ---------------------------------------------------------------------------------------------

fn violation(e: &Error) -> bool {
    matches!(e, Error::UniqueViolation { .. })
}

/// A unique build over rows without duplicates becomes ready and enforces uniqueness; one
/// over existing duplicates fails with `UniqueViolation` from `wait_index_ready`, the index is
/// dropped (`DropIndex` in the WAL: it stays dropped after a reopen), and the table's writes
/// are unaffected. NULL tuples are never duplicates.
#[test]
fn unique_builds_succeed_or_fail_on_existing_duplicates() {
    for storage in STORAGES {
        for duplicates in [false, true] {
            let vfs = SimVfs::new(9);
            let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
            let (t, _) = e.create_table(table()).unwrap();
            let mut tx = e.begin();
            for k in 0..400 {
                // Teams 0..400, NULL every 7th; one duplicate of team 250 when asked.
                let team = (k % 7 != 0).then_some(k);
                tx.insert(t, row(k, team, 0)).unwrap();
            }
            if duplicates {
                tx.insert(t, row(10_000, Some(250), 0)).unwrap();
            }
            tx.insert(t, row(10_001, None, 0)).unwrap();
            tx.commit().unwrap();
            let (i, _) = e
                .create_ordered_index("t_team", t, vec![TEAM], true)
                .unwrap();
            let got = e.wait_index_ready(i, WAIT);
            if duplicates {
                assert!(violation(&got.unwrap_err()), "{storage:?}");
                assert!(not_ready(&e, i));
                let mut tx = e.begin();
                tx.insert(t, row(20_000, Some(250), 0)).unwrap();
                tx.commit().unwrap();
                drop(e);
                let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
                assert!(not_ready(&e, i));
                assert!(matches!(e.drop_index(i), Err(Error::UnknownIndex { .. })));
            } else {
                got.unwrap();
                assert_fresh(&e, t, i);
                let mut tx = e.begin();
                assert!(violation(
                    &tx.insert(t, row(20_000, Some(250), 0)).unwrap_err()
                ));
                tx.insert(t, row(20_001, None, 0)).unwrap();
                tx.commit().unwrap();
                assert_eq!(
                    e.begin_read_only()
                        .get_by_unique(i, &[Value::Int64(250)])
                        .unwrap()
                        .unwrap()
                        .1
                        .values()[0],
                    Value::Int64(250)
                );
            }
        }
    }
}

fn not_ready(e: &Engine, i: IndexId) -> bool {
    matches!(
        e.begin_read_only().index_entries(i, &all_teams(), None),
        Err(Error::NotCovered(_))
    )
}

/// docs/internals/indexes-and-segments.md decisions 4–5: a duplicate committed during the build (its probe ran against the
/// incomplete tree, which lacks the scanned row's entry) is found by the validation, and the
/// build fails. LSM storages (the reference oracle's index is complete when added, so its
/// probe refuses the insert at once).
#[test]
fn a_duplicate_committed_during_the_build_fails_it() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let e = Engine::create(Arc::new(SimVfs::new(10)), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let mut tx = e.begin();
        for k in 0..300 {
            tx.insert(t, row(k, Some(k), 0)).unwrap();
        }
        tx.commit().unwrap();
        let (i, _) = e
            .create_ordered_index("t_team", t, vec![TEAM], true)
            .unwrap();
        e.build_step(i);
        e.build_step(i);
        assert_eq!(e.index_build_state(i).unwrap().phase, 1, "scanning");
        // Team 299 is in a row the scan has not reached.
        let mut tx = e.begin();
        tx.insert(t, row(5_000, Some(299), 0)).unwrap();
        tx.commit().unwrap();
        assert!(violation(&e.wait_index_ready(i, WAIT).unwrap_err()));
        assert!(not_ready(&e, i));
    }
}

/// docs/internals/indexes-and-segments.md: a writer whose uniqueness probe ran before the completion flag and
/// that takes a tuple of the index commits with `SchemaChanged` once the flag is set; a
/// writer that takes no tuple of it (a NULL tuple) commits.
#[test]
fn writers_probed_before_the_flag_retry() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let e = Engine::create(Arc::new(SimVfs::new(11)), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 100);
        let mut tx = e.begin();
        tx.update_columns(t, RowId::new(0), &[(TEAM, Value::Null)])
            .unwrap();
        tx.commit().unwrap();
        // Teams of `load` repeat (k % 13): a non-unique column, so a unique index on `v`.
        let (i, _) = e
            .create_ordered_index("t_v", t, vec![ColumnId::new(2)], true)
            .unwrap();
        let mut taker = e.begin();
        taker.insert(t, row(1_000, Some(1), 1_000)).unwrap();
        let mut other = e.begin();
        other
            .update_columns(t, RowId::new(5), &[(TEAM, Value::Int64(77))])
            .unwrap();
        step_until(&e, i, |e| {
            e.index_build_state(i).is_some_and(|s| s.phase >= 4)
        });
        assert_eq!(
            taker.commit().unwrap_err(),
            Error::SchemaChanged { table: t }
        );
        other.commit().unwrap();
        e.wait_index_ready(i, WAIT).unwrap();
        let mut tx = e.begin();
        tx.insert(t, row(1_000, Some(1), 1_000)).unwrap();
        tx.commit().unwrap();
    }
}

/// Recovery (docs/internals/indexes-and-segments.md): a unique index whose tree was installed (`Backfilled`)
/// but which had not passed its flag resumes at the flag after a crash, validates and becomes
/// ready.
#[test]
fn a_backfilled_unique_index_resumes_at_the_flag() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(12);
        let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 200);
        let (i, _) = e
            .create_ordered_index("t_v", t, vec![ColumnId::new(2)], true)
            .unwrap();
        step_until(&e, i, |e| {
            e.index_build_state(i).is_some_and(|s| s.phase >= 3)
        });
        assert!(e.index_build_state(i).unwrap().upper_bytes.is_some());
        e.checkpoint_flushing().unwrap();
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
        e.wait_index_ready(i, WAIT).unwrap();
        let mut tx = e.begin();
        assert!(violation(&tx.insert(t, row(9_000, None, 5)).unwrap_err()));
    }
}

/// Item 11 (found by the build crash points): an index created after the last checkpoint
/// whose tree a flush then installed (the entry lists it, `replay_from` above `T0`, the
/// checkpoint's catalog does not know the index) keeps its tree and flushed entries through
/// recovery: the replayed `CreateIndex` finds it, and the resumed build equals a fresh build
/// (before the fix the open dropped the tree as if dropped, and the re-persist met a run
/// without a handle).
#[test]
fn a_tree_flushed_after_a_create_past_the_checkpoint_survives_recovery() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(8);
        let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let ids = load(&e, t, 300);
        e.checkpoint_flushing().unwrap();
        let (i, _) = e
            .create_ordered_index("t_team", t, vec![TEAM], false)
            .unwrap();
        step_until(&e, i, |e| {
            e.index_build_state(i)
                .is_none_or(|s| s.phase >= 1 && s.pin_ts.is_some())
        });
        for (n, id) in ids.iter().take(40).enumerate() {
            let mut tx = e.begin();
            let team = i64::try_from(n).unwrap() % 3 + 100;
            tx.update_columns(t, *id, &[(TEAM, Value::Int64(team))])
                .unwrap();
            tx.commit().unwrap();
        }
        while e.lsm_flush(t).unwrap() {}
        let listed = rizzdb_txn::testing::recovered_manifest(
            &(Arc::new(vfs.crash(0)) as Arc<dyn rizzdb_log::Vfs>),
        )
        .unwrap()
        .manifest
        .tables
        .values()
        .any(|c| match c {
            rizzdb_log::manifest::TableComponent::Lsm(entry) => entry.index_state(i).is_some(),
            rizzdb_log::manifest::TableComponent::FullState(_) => false,
        });
        assert!(
            listed,
            "{storage:?}: the durable entry lists the index's tree"
        );
        drop(e);
        let e = Engine::open(Arc::new(vfs.crash(0)), config(storage)).unwrap();
        e.wait_index_ready(i, WAIT).unwrap();
        assert_fresh(&e, t, i);
    }
}

/// Review of items 10–11 (M-1): a create whose `CreateIndex` append is refused
/// (`TransactionTooLarge`) while a flush installs the table (from another thread, inside the
/// create's drained section, by a test hook just before the append) leaves no tree in the
/// installed entry (the index joins the storage only after its append), so a crash after it
/// reopens cleanly with no index tree, and the next create builds.
#[test]
#[allow(clippy::disallowed_methods)] // the racing flush runs on a thread of its own
fn an_undone_create_racing_a_flush_reopens_cleanly() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(9);
        let e = Arc::new(Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap());
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 50);
        e.checkpoint_flushing().unwrap();
        let mut tx = e.begin();
        tx.insert(t, row(10_000, Some(1), 0)).unwrap();
        tx.commit().unwrap();
        // Frozen before the create, flushed inside its section.
        e.lsm_freeze(t).unwrap();
        let flusher = e.clone();
        e.set_create_index_hook(Some(Arc::new(move || {
            let f = flusher.clone();
            std::thread::spawn(move || assert!(f.lsm_flush(t).unwrap(), "a flush installed"))
                .join()
                .unwrap();
        })));
        let huge = "x".repeat(rizzdb_log::wal::MAX_RECORD + 1);
        assert!(matches!(
            e.create_ordered_index(&huge, t, vec![TEAM], false),
            Err(Error::TransactionTooLarge { .. })
        ));
        e.set_create_index_hook(None);
        assert_eq!(e.lsm_status(t).unwrap().index_trees, 0, "{storage:?}");
        drop(e);
        let e = Engine::open(Arc::new(vfs.crash(0)), config(storage)).unwrap();
        assert_eq!(e.lsm_status(t).unwrap().index_trees, 0, "{storage:?}");
        let (i, _) = e
            .create_ordered_index("t_team", t, vec![TEAM], false)
            .unwrap();
        e.wait_index_ready(i, WAIT).unwrap();
        assert_fresh(&e, t, i);
    }
}

/// Review of items 10–11 (M-1, L-c): an entry listing a tree of an index that neither the
/// checkpoint's catalog nor the replayed log creates, or of an index the catalog holds for
/// another table, is corrupt (`CheckpointCorrupted`); only a dropped index's tree leaves
/// silently.
#[test]
fn an_entry_listing_an_unknown_index_tree_is_corrupt() {
    use rizzdb_log::Vfs;
    use rizzdb_log::checkpoint::{manifest_name, newest_valid_manifest};
    use rizzdb_log::manifest::TableComponent;
    for (fake, want) in [
        (
            99,
            "neither the checkpoint's catalog nor the replayed log creates",
        ),
        // `t` has PK 0 and `t_team` 2; `other` has PK 1 and `o_team` 3.
        (3, "does not hold as an ordered index of this table"),
    ] {
        let vfs = SimVfs::new(8);
        let e = Engine::create(Arc::new(vfs.clone()), config(RowStorage::Lsm)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let (other, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("other"),
                ..table()
            })
            .unwrap();
        e.create_ordered_index_empty("t_team", t, vec![TEAM], false)
            .unwrap();
        // Index 3: the other table's, in the checkpoint's catalog.
        e.create_ordered_index_empty("o_team", other, vec![TEAM], false)
            .unwrap();
        load(&e, t, 50);
        e.checkpoint_flushing().unwrap();
        drop(e);
        let names = vfs.list().unwrap();
        let mut m = newest_valid_manifest(&vfs, &names).unwrap().unwrap();
        let Some(TableComponent::Lsm(entry)) = m.tables.get_mut(&t) else {
            panic!("an LSM entry")
        };
        let mut extra = entry.indexes[0].clone();
        extra.index = IndexId::new(fake);
        extra.tree = rizzdb_log::manifest::LsmTree::default();
        entry.indexes.push(extra);
        m.n += 1;
        let bytes = m.encode(vfs.random_u64()).unwrap();
        let mut f = vfs.create(&manifest_name(m.n)).unwrap();
        f.append(&bytes).unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();
        let err = Engine::open(Arc::new(vfs.clone()), config(RowStorage::Lsm)).unwrap_err();
        assert!(
            matches!(err, Error::CheckpointCorrupted(ref c) if c.reason.contains(want)),
            "{err:?}"
        );
    }
}

/// A permanent non-retryable error during an online ordered-index build (`StorageCorrupted`)
/// commits `CatalogChange::IndexFailed`, detaches the index tree immediately so table writes do
/// not accumulate index deltas, survives both WAL replay and checkpoint reopen without restarting
/// the build, surfaces `Error::IndexBuildFailed` from `wait_index_ready`, and cleans up cleanly
/// on `drop_index` and `truncate_table` (docs/internals/indexes-and-segments.md).
#[test]
fn permanent_ordered_index_build_failure_persists_across_wal_and_checkpoint_reopen() {
    use rizzdb_txn::testing::ReadFaults;

    for checkpoint_before_reopen in [false, true] {
        let faults = ReadFaults::new("t");
        let mut cfg = config(RowStorage::Lsm);
        cfg.test.read_faults = Some(faults.clone());
        let vfs = SimVfs::new(5151);
        let e = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 40);

        let (failed_ix, _) = e
            .create_ordered_index("t_team_bad", t, vec![TEAM], false)
            .unwrap();
        assert_eq!(e.lsm_status(t).unwrap().index_trees, 1);

        // Inject permanent `StorageCorrupted` during `Phase::Scan`.
        faults.fail_reads(true);
        let in_session_err = e.wait_index_ready(failed_ix, WAIT).unwrap_err();
        assert!(
            matches!(in_session_err, Error::StorageCorrupted(_)),
            "expected StorageCorrupted in-session, got {in_session_err:?}"
        );
        faults.fail_reads(false);

        // Tree is detached immediately; table writes succeed without feeding any index tree,
        // while the failed index definition still blocks duplicate names and `DROP COLUMN`.
        assert_eq!(e.lsm_status(t).unwrap().index_trees, 0);
        assert!(e.index_build_state(failed_ix).is_none());
        {
            let mut tx = e.begin();
            tx.insert(t, row(1_000, Some(3), 99)).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(e.lsm_status(t).unwrap().index_trees, 0);
        assert!(matches!(
            e.create_ordered_index("t_team_bad", t, vec![TEAM], false),
            Err(Error::TableExists { .. })
        ));
        assert!(matches!(
            e.drop_column(t, TEAM),
            Err(Error::ColumnInUse { .. })
        ));

        if checkpoint_before_reopen {
            e.checkpoint_flushing().unwrap();
        }
        drop(e);

        // Reopen with faults off: the failed build MUST NOT restart, `wait_index_ready` returns
        // `Error::IndexBuildFailed` immediately, reads report `NotCovered`, and `drop_index`
        // releases the name and column.
        let reopen_cfg = config(RowStorage::Lsm);
        let e = Engine::open(Arc::new(vfs.clone()), reopen_cfg.clone()).unwrap();
        assert!(
            e.index_build_state(failed_ix).is_none(),
            "failed build must not restart on open (checkpoint={checkpoint_before_reopen})"
        );
        assert_eq!(e.lsm_status(t).unwrap().index_trees, 0);
        assert!(!e.begin_read_only().index_readable(failed_ix));
        assert!(matches!(
            e.begin_read_only()
                .index_range(failed_ix, &all_teams(), None),
            Err(Error::NotCovered(_))
        ));
        let reopened_err = e.wait_index_ready(failed_ix, WAIT).unwrap_err();
        assert!(
            matches!(
                reopened_err,
                Error::IndexBuildFailed { index, ref reason }
                    if index == failed_ix && reason.contains("corrupted")
            ),
            "expected IndexBuildFailed after reopen, got {reopened_err:?}"
        );
        assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 41);

        if checkpoint_before_reopen {
            // Exercise `truncate_table` on a table holding both a failed ordered index and a
            // healthy ordered index: only the healthy index is recreated as ready.
            let (good_ix, _) = e
                .create_ordered_index("t_v_good", t, vec![ColumnId::new(2)], false)
                .unwrap();
            e.wait_index_ready(good_ix, WAIT).unwrap();
            let (new_t, _, _) = e.truncate_table(t).unwrap();
            let live_names: Vec<String> = e
                .begin_read_only()
                .indexes_of(new_t)
                .into_iter()
                .map(|d| d.name)
                .collect();
            assert_eq!(live_names, vec!["t_pkey".to_owned(), "t_v_good".to_owned()]);
            drop(e);
            let e = Engine::open(Arc::new(vfs.clone()), reopen_cfg).unwrap();
            let ro = e.begin_read_only();
            let reopened_t = ro.table(&rizzdb_core::ObjectName::in_public("t")).unwrap();
            assert_eq!(ro.indexes_of(reopened_t).len(), 2);
        } else {
            // Exercise explicit `drop_index` cleanup: unblocks `drop_column` and name reuse.
            e.drop_index(failed_ix).unwrap();
            assert!(matches!(
                e.wait_index_ready(failed_ix, WAIT),
                Err(Error::UnknownIndex { index }) if index == failed_ix
            ));
            let (rebuilt, _) = e
                .create_ordered_index("t_team_bad", t, vec![TEAM], false)
                .unwrap();
            e.wait_index_ready(rebuilt, WAIT).unwrap();
            assert_fresh(&e, t, rebuilt);
            e.drop_index(rebuilt).unwrap();
            e.drop_column(t, TEAM).unwrap();
        }
    }

    // Same-session explicit `drop_index` on a failed ordered index must clear `build_failures` so
    // `wait_index_ready` immediately reports `UnknownIndex` without needing a reopen.
    let faults = ReadFaults::new("t");
    let mut cfg = config(RowStorage::Lsm);
    cfg.test.read_faults = Some(faults.clone());
    let e = Engine::create(Arc::new(SimVfs::new(5152)), cfg).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    load(&e, t, 16);
    let (ix, _) = e
        .create_ordered_index("t_same_session", t, vec![TEAM], false)
        .unwrap();
    faults.fail_reads(true);
    assert!(matches!(
        e.wait_index_ready(ix, WAIT),
        Err(Error::StorageCorrupted(_))
    ));
    faults.fail_reads(false);
    e.drop_index(ix).unwrap();
    assert!(matches!(
        e.wait_index_ready(ix, WAIT),
        Err(Error::UnknownIndex { index }) if index == ix
    ));
}

/// ADR-0023 decision 3: an online ordered-index backfill scanning at `scan_ts` that includes
/// unsynced `Durability::Async` commits must make `scan_ts` durable before installing
/// `IndexTreeState::Backfilled` into `MANIFEST`, so a power-loss crash immediately after install
/// never leaves phantom index entries pointing to rolled-back rows.
#[test]
fn backfill_install_makes_async_scan_ts_durable_before_manifest() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(6101);
        let cfg = config(storage);
        let e = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 8);
        e.checkpoint_flushing().unwrap();

        let (ix, _) = e
            .create_ordered_index("t_team_async", t, vec![TEAM], false)
            .unwrap();

        // Commit additional rows asynchronously (`visible_ts > durable_ts`) before the backfill
        // scans, so the backfill captures these rows in its scan snapshot.
        let async_ts = {
            let mut tx = e.begin();
            tx.set_durability(rizzdb_txn::Durability::Async);
            for k in 100..112 {
                tx.insert(t, row(k, Some(k % 5), k * 10)).unwrap();
            }
            tx.commit().unwrap().unwrap()
        };
        assert!(
            e.durable_ts() < async_ts,
            "async commit must start above durable_ts"
        );

        // Advance until Phase::Install persists `Backfilled` (phase moves past 2).
        for _ in 0..200 {
            let _ = e.build_step(ix);
            if e.index_build_state(ix).is_none_or(|s| s.phase >= 3) {
                break;
            }
        }
        assert!(
            e.durable_ts() >= async_ts,
            "install_backfill must sync WAL through scan_ts ({storage:?})"
        );

        // Simulate immediate power loss right after manifest install without clean close.
        let crashed = Arc::new(vfs.crash(0));
        drop(e);

        let reopened = Engine::open(crashed, cfg).unwrap();
        reopened.wait_index_ready(ix, WAIT).unwrap();
        assert_fresh(&reopened, t, ix);
        assert_eq!(reopened.begin_read_only().scan(t).unwrap().len(), 20);
    }
}

/// docs/internals/memory-and-io.md: online ordered-index backfill spills compact in bounded-fan-in multi-pass merges
/// through the shared `RunFiles` FD cache, keeping open run files bounded even when dozens of
/// temporary spills are produced.
#[test]
fn backfill_spills_compact_with_bounded_fanin_and_shared_run_files() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let mut cfg = config(storage);
        cfg.lsm.backfill_buffer_bytes = 256;
        cfg.lsm.max_open_runs = 4;
        cfg.test.work_batch = 16;
        let e = Engine::create(Arc::new(SimVfs::new(6102)), cfg).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 220);

        let (ix, _) = e
            .create_ordered_index("t_team_spills", t, vec![TEAM], false)
            .unwrap();
        for _ in 0..500 {
            if e.build_step(ix) == Step::Done {
                break;
            }
            assert!(
                e.lsm_stats().open_run_files <= 4,
                "open_run_files exceeded max_open_runs during backfill ({storage:?})"
            );
        }
        e.wait_index_ready(ix, WAIT).unwrap();
        assert!(e.lsm_stats().open_run_files <= 4);
        assert_fresh(&e, t, ix);
    }
}

/// `EngineInner::maintain()` must not hold `CloseState::gate` across `build_step()`, so a failing
/// unique ordered-index build running alongside a background executor cleanly drops the index and
/// stops its build task without triggering `assert_not_held` or deadlocking with `Engine::close()`.
#[test]
fn maintain_with_background_executor_and_failing_unique_index_does_not_panic() {
    let mut cfg = config(RowStorage::Lsm);
    cfg.maintenance = rizzdb_txn::Maintenance::Executor(rizzdb_txn::WorkerPool::new(2));
    let e = Engine::create(Arc::new(SimVfs::new(6103)), cfg).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    {
        let mut tx = e.begin();
        tx.insert(t, row(1, Some(7), 10)).unwrap();
        tx.insert(t, row(2, Some(7), 20)).unwrap();
        tx.commit().unwrap();
    }
    let (ix, _) = e
        .create_ordered_index("t_team_uniq_fail", t, vec![TEAM], true)
        .unwrap();
    for _ in 0..64 {
        let _ = e.maintain();
        if e.index_build_state(ix).is_none() {
            break;
        }
    }
    let err = e.wait_index_ready(ix, WAIT).unwrap_err();
    assert!(
        matches!(err, Error::UniqueViolation { .. }),
        "expected UniqueViolation, got {err:?}"
    );
    drop(e);
}

/// ADR-0014: all LSM tables share one engine-wide primary-key `RowCache` carved out of
/// `memory_budget / 2` (capped at `memory_budget / 4`), so creating many tables never multiplies
/// cache memory past `memory_budget`, and dropping tables releases their cached entries.
#[test]
fn shared_row_cache_bounds_memory_across_many_tables() {
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig {
            memory_budget: 2 << 20, // 2 MiB -> dynamic cache_bytes = 90%, max row_cache = cache_bytes / 2
            row_cache_bytes: 32 << 20, // default 32 MiB must clamp to cache_bytes / 2
            ..LsmConfig::standard()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    cfg.lsm.block_bytes = 4 << 10;
    let expected_max_cap = cfg.lsm.effective_row_cache_bytes();
    let e = Engine::create(Arc::new(SimVfs::new(6104)), cfg).unwrap();
    let cap = e.row_cache_effective_capacity();
    assert!(
        cap > 0 && cap <= expected_max_cap,
        "unexpected row cache cap {cap} (expected <= {expected_max_cap})"
    );

    let payload = "p".repeat(2048);
    let mut tables = Vec::new();
    for idx in 0..10 {
        let def = TableDefInput {
            name: rizzdb_core::ObjectName::in_public(format!("rc_t{idx}")),
            columns: vec![
                ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "pad".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        };
        let (tid, _) = e.create_table(def).unwrap();
        let mut tx = e.begin();
        for k in 0..60i64 {
            tx.insert(
                tid,
                Row::new(vec![Value::Int64(k), Value::Text(payload.clone().into())]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        tables.push(tid);
    }

    // Warm point reads across all 10 tables (~1.2 MiB of rows > shared cap).
    let ro = e.begin_read_only();
    for &tid in &tables {
        for k in 0..60i64 {
            let got = ro.get_by_pk(tid, &[Value::Int64(k)]).unwrap().unwrap();
            assert_eq!(got.1.values()[0], Value::Int64(k));
        }
    }
    drop(ro);

    let used = e.row_cache_used_bytes();
    assert!(used > 0, "expected shared row cache to populate");
    assert!(
        used <= cap,
        "shared row cache exceeded cap: used={used} > cap={cap}"
    );
}

/// docs/internals/storage-and-wal.md: stored primary keys and ordered-index keys are capped at `MAX_ENCODED_KEY_BYTES`
/// (16 KiB) across inserts, updates, transactional DDL, and online backfill so valid committed
/// rows can never overflow `MAX_MANIFEST_LEN`, while lookup probes remain permissive.
#[test]
fn oversized_primary_key_and_ordered_index_key_rejected() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let e = Engine::create(Arc::new(SimVfs::new(6105)), config(storage)).unwrap();

        // 1. Oversized TEXT primary key (including NUL-escaping expansion past 16 KiB).
        let (pk_t, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("text_pk"),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                }],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let big_ascii = "a".repeat(rizzdb_core::MAX_ENCODED_KEY_BYTES);
        let big_nuls = "\0".repeat(rizzdb_core::MAX_ENCODED_KEY_BYTES / 2);
        let ok_key =
            "b".repeat(rizzdb_core::MAX_ENCODED_KEY_BYTES - rizzdb_core::key::ROW_SUFFIX - 2);
        {
            let mut tx = e.begin();
            assert!(matches!(
                tx.insert(pk_t, Row::new(vec![Value::Text(big_ascii.clone().into())])),
                Err(Error::InvalidValue { .. })
            ));
            assert!(matches!(
                tx.insert(pk_t, Row::new(vec![Value::Text(big_nuls.into())])),
                Err(Error::InvalidValue { .. })
            ));
            tx.insert(pk_t, Row::new(vec![Value::Text(ok_key.clone().into())]))
                .unwrap();
            tx.commit().unwrap();
        }
        // Lookup probe with an oversized literal cleanly returns None instead of erroring.
        assert!(
            e.begin_read_only()
                .get_by_pk(pk_t, &[Value::Text(big_ascii.clone().into())])
                .unwrap()
                .is_none()
        );

        // 2. Non-indexed large TEXT column succeeds, then online and transactional ordered-index
        // builds reject it cleanly without infinite retry or manifest corruption.
        let (idx_t, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("text_idx"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "body".to_owned(),
                        data_type: DataType::Text,
                        nullable: true,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let rid = {
            let mut tx = e.begin();
            let rid = tx
                .insert(
                    idx_t,
                    Row::new(vec![Value::Int64(1), Value::Text(big_ascii.clone().into())]),
                )
                .unwrap();
            tx.commit().unwrap();
            rid
        };
        // Transactional CREATE INDEX fails immediately with InvalidValue.
        {
            let mut tx = e.begin();
            let err = tx
                .create_index_def(
                    "tx_big_body_idx",
                    idx_t,
                    rizzdb_core::IndexKind::ordered_plain(
                        vec![ColumnId::new(1)],
                        vec![false],
                        false,
                    ),
                    false,
                )
                .unwrap_err();
            assert!(matches!(err, Error::InvalidValue { .. }), "got {err:?}");
        }
        // Online CREATE INDEX fails permanently (non-retryable) during backfill scan.
        let (bad_ix, _) = e
            .create_ordered_index("online_big_body_idx", idx_t, vec![ColumnId::new(1)], false)
            .unwrap();
        let err = e.wait_index_ready(bad_ix, WAIT).unwrap_err();
        assert!(
            matches!(err, Error::InvalidValue { .. }),
            "expected InvalidValue from online backfill, got {err:?}"
        );
        e.drop_index(bad_ix).unwrap();

        // Replace with a small value, build the ordered index, then verify inserts and updates
        // with oversized values are rejected before WAL write.
        {
            let mut tx = e.begin();
            tx.update(
                idx_t,
                rid,
                Row::new(vec![Value::Int64(1), Value::Text("small".into())]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let (good_ix, _) = e
            .create_ordered_index("good_body_idx", idx_t, vec![ColumnId::new(1)], false)
            .unwrap();
        e.wait_index_ready(good_ix, WAIT).unwrap();
        {
            let mut tx = e.begin();
            assert!(matches!(
                tx.insert(
                    idx_t,
                    Row::new(vec![Value::Int64(2), Value::Text(big_ascii.clone().into())])
                ),
                Err(Error::InvalidValue { .. })
            ));
            assert!(matches!(
                tx.update(
                    idx_t,
                    rid,
                    Row::new(vec![Value::Int64(1), Value::Text(big_ascii.into())])
                ),
                Err(Error::InvalidValue { .. })
            ));
        }
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn wait_index_ready_guarantees_immediate_snapshot_visibility() {
    use std::sync::atomic::{AtomicBool, Ordering};

    for storage in STORAGES {
        let mut cfg = EngineConfig {
            row_storage: storage,
            lsm: LsmConfig {
                backfill_buffer_bytes: 2 << 10,
                ..LsmConfig::tiny()
            },
            maintenance: rizzdb_txn::Maintenance::Background { workers: 2 },
            ..EngineConfig::default()
        };
        cfg.test.work_batch = 32;
        let engine = Arc::new(Engine::create(Arc::new(SimVfs::new(0x5670)), cfg).unwrap());
        let (t, _) = engine.create_table(table()).unwrap();
        {
            let mut tx = engine.begin();
            for k in 0..40_i64 {
                tx.insert(t, row(k, Some(k % 7), k)).unwrap();
            }
            tx.commit().unwrap();
        }

        // Concurrent writers keep advancing commit timestamps while background workers commit
        // IndexReady, exercising the visibility fence between ready_ts and visible_ts (docs/internals/indexes-and-segments.md).
        let stop = Arc::new(AtomicBool::new(false));
        let mut writers = Vec::new();
        for wid in 0..2_i64 {
            let eng = Arc::clone(&engine);
            let stop_flag = Arc::clone(&stop);
            writers.push(std::thread::spawn(move || {
                let mut seq = 0_i64;
                while !stop_flag.load(Ordering::Relaxed) {
                    let k = 10_000 + wid * 100_000 + seq;
                    let mut tx = eng.begin();
                    let _ = tx.insert(t, row(k, Some((seq + wid) % 13), seq));
                    let _ = tx.commit();
                    seq += 1;
                    if seq % 8 == 0 {
                        std::thread::yield_now();
                    }
                }
            }));
        }

        for round in 0..8 {
            let name = format!("vis_idx_{round}");
            let (ix, _) = engine
                .create_ordered_index(&name, t, vec![TEAM], false)
                .unwrap();
            let ready_ts = engine.wait_index_ready(ix, WAIT).unwrap();

            // Immediately after wait_index_ready returns, the very next read-only snapshot must
            // observe visible_ts >= ready_ts and read cleanly through the ready index.
            let ro = engine.begin_read_only();
            assert!(
                ro.snapshot().read_ts >= ready_ts,
                "storage={storage:?} round={round}: snapshot read_ts {:?} < ready_ts {:?}",
                ro.snapshot().read_ts,
                ready_ts
            );
            let mut want: Vec<(i64, RowId)> = ro
                .scan(t)
                .unwrap()
                .into_iter()
                .filter_map(|(id, r)| match r.values()[1] {
                    Value::Int64(team) => Some((team, id)),
                    _ => None,
                })
                .collect();
            want.sort_unstable();
            let got: Vec<(i64, RowId)> = ro
                .index_entries(ix, &all_teams(), None)
                .unwrap_or_else(|e| {
                    panic!(
                        "storage={storage:?} round={round}: immediate index read failed after \
                         wait_index_ready (ready_ts={ready_ts:?}, read_ts={:?}): {e:?}",
                        ro.snapshot().read_ts
                    )
                })
                .into_iter()
                .map(|(tuple, id)| match tuple[0] {
                    Value::Int64(team) => (team, id),
                    ref v => panic!("{v:?}"),
                })
                .collect();
            assert_eq!(got, want, "storage={storage:?} round={round}");
            drop(ro);
            engine.drop_index(ix).unwrap();
        }

        stop.store(true, Ordering::Relaxed);
        for w in writers {
            w.join().unwrap();
        }
    }
}
