//! Phase 26 item 26a/3 (exit 1): the manifest edit log through the engine. No install or
//! cleanup lists the directory after `create`/`open` returns, and a flush install writes the
//! same manifest bytes whatever the other tables hold.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use nexdb_log::{DurableConfig, SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, TestHooks};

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
                name: "g".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::Int64(k % 7),
        Value::text(&format!("value-{k:08}")),
    ])
}

fn tiny(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 4_096,
            ..DurableConfig::default()
        },
        lsm: LsmConfig::tiny(),
        test: TestHooks {
            work_batch: 3,
            ..TestHooks::default()
        },
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &Engine, t: TableId, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap();
}

fn delete(e: &Engine, t: TableId, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        if let Some((rid, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
            tx.delete(t, rid).unwrap();
        }
    }
    tx.commit().unwrap();
}

/// The maintenance of a working database: flushes, compactions (merges, trivial moves, GC
/// rewrites), an ordered index's backfill install, checkpoints, `gc()` rounds, lease
/// extensions and their cleanups.
fn work(e: &Engine, t: TableId, u: TableId, from: i64) {
    for round in 0..6 {
        let base = from + round * 200;
        insert(e, t, base..base + 150);
        insert(e, u, base..base + 40);
        delete(e, t, base..base + 60);
        e.gc();
        while e.maintain_storage() {}
        if round % 2 == 0 {
            e.checkpoint().unwrap();
        } else {
            e.checkpoint_flushing().unwrap();
        }
        while e.lsm_compact(t).unwrap() {}
    }
    // Disjoint key ranges: trivial moves.
    for round in 0..4 {
        let base = from + 10_000 + round * 1_000;
        insert(e, u, base..base + 30);
        e.lsm_freeze(u).unwrap();
        e.lsm_flush(u).unwrap();
        while e.lsm_compact(u).unwrap() {}
    }
    assert!(e.use_up_file_id_lease().unwrap() > 0);
    insert(e, t, from + 50_000..from + 50_100);
    e.checkpoint_flushing().unwrap();
    e.gc();
    while e.maintain_storage() {}
    e.checkpoint().unwrap();
}

/// `installs_and_cleanups_list_nothing` (exit 1; fails before item 26a/3): after `create` and
/// after `open`, flushes, compactions, trivial moves, GC rewrites, a backfill install, lease
/// extensions, checkpoints and their cleanups make no `Vfs::list` call, on row and
/// column-primary tables under tiny settings.
#[test]
fn installs_and_cleanups_list_nothing() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(11);
        let e = Engine::create(shared(&vfs), tiny(storage)).unwrap();
        let lists = e.lsm_stats().vfs_lists;
        let (t, _) = e.create_table(table("t")).unwrap();
        let (u, _) = e.create_table(table("u")).unwrap();
        e.checkpoint().unwrap();
        work(&e, t, u, 0);
        let (i, _) = e
            .create_ordered_index("t_g", t, vec![ColumnId::new(1)], false)
            .unwrap();
        while e.maintain() == nexdb_txn::Step::Progress {}
        e.wait_index_ready(i, std::time::Duration::from_secs(30))
            .unwrap();
        work(&e, t, u, 100_000);
        let stats = e.lsm_stats();
        assert!(
            stats.flushes > 10 && stats.compactions > 5,
            "{storage:?}: {stats:?}"
        );
        let c = e.checkpoint_stats();
        assert!(c.lease_extensions > 0 && c.rolls > 1, "{storage:?}: {c:?}");
        assert!(c.deleted > 0, "{storage:?}: cleanups deleted files");
        assert_eq!(stats.vfs_lists, lists, "{storage:?}: listings after create");
        drop(e);

        let e = Engine::open(shared(&vfs), tiny(storage)).unwrap();
        let lists = e.lsm_stats().vfs_lists;
        let deleted = e.checkpoint_stats().deleted;
        work(&e, t, u, 200_000);
        assert!(e.checkpoint_stats().deleted > deleted);
        assert_eq!(
            e.lsm_stats().vfs_lists,
            lists,
            "{storage:?}: listings after open"
        );
    }
}

/// A database with `others` other LSM tables holding `flushes` one-row runs each (no
/// executor: nothing compacts on its own), then table `target`'s one-row flush install: the
/// manifest bytes it wrote.
fn flush_bytes(others: usize, flushes: usize) -> (u64, usize) {
    let config = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig {
            // The volume rule never rolls in this test: the measured install appends.
            manifest_roll_min: 1 << 30,
            ..LsmConfig::standard()
        },
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(5)), config).unwrap();
    let tables: Vec<TableId> = (0..others)
        .map(|i| e.create_table(table(&format!("o{i}"))).unwrap().0)
        .collect();
    let (target, _) = e.create_table(table("target")).unwrap();
    e.checkpoint().unwrap();
    let mut k = 0;
    for _ in 0..flushes {
        for &t in &tables {
            insert(&e, t, k..k + 1);
            k += 1;
            assert!(e.lsm_freeze(t).unwrap());
            assert!(e.lsm_flush(t).unwrap());
        }
    }
    let runs = tables
        .iter()
        .map(|&t| {
            let s = e.lsm_status(t).unwrap();
            s.row_runs.iter().chain(&s.key_runs).sum::<usize>()
        })
        .sum();
    insert(&e, target, 1_000_000..1_000_001);
    assert!(e.lsm_freeze(target).unwrap());
    let (bytes, rolls) = (
        e.checkpoint_stats().manifest_bytes,
        e.checkpoint_stats().rolls,
    );
    assert!(e.lsm_flush(target).unwrap());
    assert_eq!(e.checkpoint_stats().rolls, rolls, "an append");
    (e.checkpoint_stats().manifest_bytes - bytes, runs)
}

/// `flush_edit_bytes_ignore_other_runs` (exit 1; fails before item 26a/3): a flush install of
/// one table writes the same manifest bytes whether other tables hold 10 or 2 000 runs.
#[test]
fn flush_edit_bytes_ignore_other_runs() {
    let (few, few_runs) = flush_bytes(1, 5);
    let (many, many_runs) = flush_bytes(100, 10);
    assert_eq!((few_runs, many_runs), (10, 2_000));
    assert_eq!(few, many, "{few} bytes with 10 runs, {many} with 2 000");
    assert!(few < 1_000, "{few} bytes: one edit frame");
}
