//! Phase 23 item 7a (ADR 0030): online builds of non-unique ordered indexes on every storage.
//!
//! `create_ordered_index` returns at `T0`; the backfill runs as maintenance (driven here by
//! `build_step`, `wait_index_ready` or a thread executor); the ready index equals a fresh
//! build (a filtered, sorted scan) after writes during the build, compactions of the building
//! tree, spills of the sort buffer and restarts from each persisted build state.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexColumn, IndexId, KeyRange, Row, RowId,
    TableDefInput, TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, Step};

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
        name: "t".to_owned(),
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
        assert!(t0 > nexdb_core::Timestamp::ZERO);
        assert!(matches!(
            e.begin_read_only().index_entries(i, &all_teams(), None),
            Err(Error::NotCovered { .. })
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

/// Tombstones survive the build (ADR 0030 decision 3): rows the scan has seen are deleted and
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

/// Recovery (ADR 0030 decision 6): a crash while `Building` (some of the tree flushed, the
/// scan half done) restarts the build at a new snapshot; one after the install and before
/// `IndexReady` (`Backfilled`) commits `IndexReady`. Both equal a fresh build.
#[test]
fn a_build_restarts_from_each_persisted_state() {
    for storage in STORAGES {
        for stop_phase in [1u8, 3] {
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

/// Item 7a: unique builds are item 7b's; the columnar test authority has no ordered indexes;
/// a writer whose snapshot predates the create is refused (`index_version`).
#[test]
fn refusals() {
    let e = Engine::create(Arc::new(SimVfs::new(4)), config(RowStorage::Lsm)).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    assert!(matches!(
        e.create_ordered_index("u", t, vec![TEAM], true),
        Err(Error::Unsupported { .. })
    ));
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
/// the table's commits: 1 000 writes commit while it is held, and the ready index equals a
/// fresh build.
#[test]
fn commits_proceed_during_a_held_backfill() {
    for storage in [RowStorage::Lsm, RowStorage::Reference] {
        let vfs = SimVfs::new(5);
        let e = Engine::create(
            Arc::new(vfs.clone()),
            EngineConfig {
                executor: Some(nexdb_txn::ThreadExecutor::new()),
                ..config(storage)
            },
        )
        .unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 3_000);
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
        for k in 0..1_000 {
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
