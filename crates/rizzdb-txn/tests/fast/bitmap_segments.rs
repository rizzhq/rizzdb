//! End-to-end integration tests for manifest-registered segmented bitmap and facet indexes
//! (`ADR-0083`): bounded delta freeze/flush, delta and base merge policy, WAL-tail-only crash
//! recovery across all three row storages, MVCC historical dirty rechecks across flushes and
//! merges, online backup/restore, `DROP INDEX` segment retirement, and composite/banded facets.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{
    Bands, BitmapColumn, ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, Value,
};
use rizzdb_log::files::{FileKind, file_name};
use rizzdb_log::manifest::RepKey;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::testing::{check_engine_indexes_vs_scan, check_txn_indexes_vs_scan};
use rizzdb_txn::{BackupOptions, Engine, EngineConfig, LsmConfig, Maintenance, RowStorage, Step};

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    }
}

fn catalog_table() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("products"),
        columns: vec![
            col("id", DataType::Int64, false),
            col("cat", DataType::Int64, false),
            col("price", DataType::Int64, false),
            col("tag", DataType::Text, false),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn product_row(id: i64, cat: i64, price: i64, tag: &str) -> Row {
    Row::new(vec![
        Value::Int64(id),
        Value::Int64(cat),
        Value::Int64(price),
        Value::text(tag),
    ])
}

fn tiny_cfg(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        maintenance: Maintenance::Manual,
        lsm: LsmConfig {
            memory_budget: 2 << 20,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(16 << 10),
        ..EngineConfig::default()
    }
}

/// Bounded delta auto-freeze and flush, 4-delta merge policy, and 2% base-merge compaction.
#[test]
fn bounded_delta_flush_delta_merge_and_base_merge() {
    let vfs = SimVfs::new(0xB170);
    let e = Engine::create(shared(&vfs), tiny_cfg(RowStorage::Lsm)).unwrap();
    let (t, _) = e.create_table(catalog_table()).unwrap();

    // Seed 500 base rows so 2% base-merge threshold is 10 row entries.
    {
        let mut tx = e.begin();
        for id in 0..500i64 {
            tx.insert(t, product_row(id, id % 10, (id % 5) * 100, "base"))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let (idx, _) = e.create_index("prod_cat", t, ColumnId::new(1)).unwrap();
    let initial = e.current_manifest().index_segments[&idx].clone();
    assert!(
        initial.base.is_some(),
        "CREATE INDEX builds initial base segment"
    );
    assert!(initial.deltas.is_empty());

    // Push 5 tiny checkpoints (1 new row each -> 5 rows = 1% of 500, below 2% base merge).
    // After 5 delta flushes, `MAX_DELTA_SEGMENTS = 4` triggers delta-to-delta merge.
    for step in 0..5i64 {
        let mut tx = e.begin();
        tx.insert(t, product_row(500 + step, step % 10, 100, "d"))
            .unwrap();
        tx.commit().unwrap();
        e.checkpoint().unwrap();
        let entry = e.current_manifest().index_segments[&idx].clone();
        assert!(
            entry.deltas.len() <= 4,
            "step {step}: deltas bounded at <= 4, got {}",
            entry.deltas.len()
        );
    }
    let after_deltas = e.current_manifest().index_segments[&idx].clone();
    assert_eq!(
        after_deltas.base, initial.base,
        "below 2% threshold keeps original base segment"
    );
    assert!(
        !after_deltas.deltas.is_empty() && after_deltas.deltas.len() <= 4,
        "merged delta count stays in 1..=4: {}",
        after_deltas.deltas.len()
    );

    // Push > 2% updates (30 rows updated -> 60 add/del entries >> 2% of 505) to trigger base merge.
    {
        let mut tx = e.begin();
        for id in 0..30i64 {
            let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
            tx.update(t, rid, product_row(id, (id + 1) % 10, 200, "upd"))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    e.gc();
    e.checkpoint().unwrap();
    while e.maintain() == Step::Progress {}
    let after_base_merge = e.current_manifest().index_segments[&idx].clone();
    assert_ne!(
        after_base_merge.base, initial.base,
        "exceeding 2% delta share merges into a fresh base segment"
    );
    assert!(
        after_base_merge.deltas.is_empty(),
        "deltas cleared after base merge: {:?}",
        after_base_merge.deltas
    );
    e.check_bitmap_index_fresh(idx).unwrap();
    check_engine_indexes_vs_scan(&e, 1);
}

/// Historical MVCC snapshots remain exact across delta flushes, base merges, and uncommitted
/// writes while fresh snapshots stay clean.
#[test]
fn mvcc_historical_snapshots_stay_exact_across_flushes_and_merges() {
    let vfs = SimVfs::new(0xB171);
    let e = Engine::create(shared(&vfs), tiny_cfg(RowStorage::Lsm)).unwrap();
    let (t, _) = e.create_table(catalog_table()).unwrap();
    {
        let mut tx = e.begin();
        for id in 0..40i64 {
            tx.insert(t, product_row(id, id % 4, (id % 3) * 50, "v0"))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let price_bands =
        Bands::new(DataType::Int64, vec![Value::Int64(50), Value::Int64(100)]).unwrap();
    let (idx, _) = e
        .create_bitmap_index(
            "prod_facets",
            t,
            &[
                BitmapColumn::plain(ColumnId::new(1)),
                BitmapColumn {
                    column: ColumnId::new(2),
                    bands: Some(price_bands),
                },
                BitmapColumn::plain(ColumnId::new(3)),
            ],
        )
        .unwrap();

    // Pin snapshot S0 before any mutations.
    let s0 = e.begin_read_only();
    let s0_facets = s0.facet_counts(idx).unwrap();

    // Round 1: update + delete + insert, then flush delta.
    {
        let mut tx = e.begin();
        for id in 0..10i64 {
            let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
            tx.update(t, rid, product_row(id, 9, 150, "u1")).unwrap();
        }
        for id in 10..15i64 {
            let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
            tx.delete(t, rid).unwrap();
        }
        for id in 40..50i64 {
            tx.insert(t, product_row(id, 8, 25, "v1")).unwrap();
        }
        tx.commit().unwrap();
    }
    e.checkpoint().unwrap();

    // Pin snapshot S1 between delta flush and base merge.
    let s1 = e.begin_read_only();
    let s1_facets = s1.facet_counts(idx).unwrap();

    // Round 2: trigger a base merge while S0 and S1 are still open!
    {
        let mut tx = e.begin();
        for id in 15..35i64 {
            let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
            tx.update(t, rid, product_row(id, 7, 75, "v2")).unwrap();
        }
        tx.commit().unwrap();
    }
    e.checkpoint().unwrap();
    while e.maintain() == Step::Progress {}

    // Both historical snapshots MUST still match their original facet counts AND table scans.
    assert_eq!(
        s0.facet_counts(idx).unwrap(),
        s0_facets,
        "S0 facets exact after delta flush and base merge"
    );
    assert_eq!(
        s1.facet_counts(idx).unwrap(),
        s1_facets,
        "S1 facets exact after base merge"
    );
    check_txn_indexes_vs_scan(&s0, 2);
    check_txn_indexes_vs_scan(&s1, 3);

    // Own uncommitted writes inside a read-write txn also match scan.
    let mut rw = e.begin();
    rw.insert(t, product_row(99, 7, 10, "uncommitted")).unwrap();
    let (rid, _) = rw.get_by_pk(t, &[Value::Int64(15)]).unwrap().unwrap();
    rw.delete(t, rid).unwrap();
    check_txn_indexes_vs_scan(&rw, 4);
    drop(rw);
    drop(s0);
    drop(s1);
    e.gc();
    check_engine_indexes_vs_scan(&e, 5);
}

/// Crash recovery across Reference, Lsm, and Column storages loads segments without any rebuild
/// and replays only the WAL tail (including online backup restore).
#[test]
fn crash_recovery_and_backup_load_segments_without_rebuild() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(0xB172);
        let cfg = tiny_cfg(storage);
        let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
        let (t, _) = e.create_table(catalog_table()).unwrap();
        {
            let mut tx = e.begin();
            for id in 0..30i64 {
                tx.insert(t, product_row(id, id % 5, (id % 4) * 50, "init"))
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        let (idx, _) = e
            .create_bitmap_index(
                "cat_price",
                t,
                &[
                    BitmapColumn::plain(ColumnId::new(1)),
                    BitmapColumn::plain(ColumnId::new(2)),
                ],
            )
            .unwrap();
        e.checkpoint_flushing().unwrap();

        // Take an online backup while segments are live.
        let backup_vfs = SimVfs::new(0xB173);
        e.backup(shared(&backup_vfs), BackupOptions::default())
            .unwrap();

        // Write WAL tail (insert, update, patch, delete) without checkpointing.
        {
            let mut tx = e.begin();
            tx.insert(t, product_row(30, 4, 250, "tail")).unwrap();
            let (rid1, _) = tx.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap();
            tx.update_columns(t, rid1, &[(ColumnId::new(1), Value::Int64(9))])
                .unwrap();
            let (rid2, _) = tx.get_by_pk(t, &[Value::Int64(2)]).unwrap().unwrap();
            tx.delete(t, rid2).unwrap();
            tx.commit().unwrap();
        }
        let crashed = vfs.crash(0x55);
        drop(e);

        // Reopen crashed database: zero rebuilds, exact oracle match.
        let reopened = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        let r = reopened.recovery_report();
        assert_eq!(r.derived_loaded, [RepKey::Index(idx)], "{storage:?}");
        assert!(
            r.derived_rebuilt.is_empty(),
            "{storage:?}: unexpected rebuild {:?}",
            r.derived_rebuilt
        );
        check_engine_indexes_vs_scan(&reopened, 6);
        reopened.check_bitmap_index_fresh(idx).unwrap();
        drop(reopened);

        // Reopen online backup: zero rebuilds, exact oracle match.
        let restored = Engine::open(shared(&backup_vfs), cfg).unwrap();
        let rb = restored.recovery_report();
        assert_eq!(
            rb.derived_loaded,
            [RepKey::Index(idx)],
            "{storage:?} backup"
        );
        assert!(
            rb.derived_rebuilt.is_empty(),
            "{storage:?} backup: unexpected rebuild {:?}",
            rb.derived_rebuilt
        );
        check_engine_indexes_vs_scan(&restored, 7);
        restored.check_bitmap_index_fresh(idx).unwrap();
    }
}

/// `DROP INDEX` leaves `.seg` files crash-safe before the next checkpoint and removes them from
/// both the manifest and the directory once checkpointed.
#[test]
fn drop_index_retires_segment_files_on_next_checkpoint() {
    let vfs = SimVfs::new(0xB174);
    let cfg = tiny_cfg(RowStorage::Lsm);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(catalog_table()).unwrap();
    {
        let mut tx = e.begin();
        for id in 0..20i64 {
            tx.insert(t, product_row(id, id % 3, 100, "x")).unwrap();
        }
        tx.commit().unwrap();
    }
    let (idx, _) = e.create_index("drop_me", t, ColumnId::new(1)).unwrap();
    e.checkpoint_flushing().unwrap();
    let base_file = file_name(
        e.current_manifest().index_segments[&idx]
            .base
            .unwrap()
            .file
            .id,
        FileKind::IndexSegment,
    );
    assert!(vfs.list().unwrap().contains(&base_file));

    e.drop_index(idx).unwrap();
    // Crash BEFORE checkpoint: reopen must still succeed cleanly with the index dropped.
    let pre_ckpt_crash = vfs.crash(1);
    {
        let reopened = Engine::open(shared(&pre_ckpt_crash), cfg.clone()).unwrap();
        assert!(
            reopened
                .begin_read_only()
                .index("public", "drop_me")
                .is_none()
        );
        check_engine_indexes_vs_scan(&reopened, 8);
    }

    // Checkpoint AFTER drop: manifest drops the entry and retires the `.seg` file.
    e.checkpoint_flushing().unwrap();
    assert!(!e.current_manifest().index_segments.contains_key(&idx));
    assert!(
        !vfs.list().unwrap().contains(&base_file),
        "dropped index segment file {base_file} must be retired"
    );
    drop(e);

    let reopened = Engine::open(shared(&vfs), cfg).unwrap();
    assert!(
        reopened
            .begin_read_only()
            .index("public", "drop_me")
            .is_none()
    );
    assert!(reopened.recovery_report().derived_rebuilt.is_empty());
    let _: IndexId = idx;
}
