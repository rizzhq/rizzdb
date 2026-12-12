//! True Transactional DDL tests (`ADR-0060`): torn paired-WAL crash atomicity, mixed DDL+DML
//! updates to bitmap/FTS/JSON-bitmap indexes, snapshot isolation against concurrent future DDL,
//! and savepoint rollback across interleaved DDL and DML.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexKind, Json, Row, TableConstraints, TableDefInput,
    Value,
};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage};

fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    }
}

fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        lsm: LsmConfig::tiny(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

#[test]
fn transactional_ddl_mixed_wal_torn_frame_crash_atomicity_all_storages() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(1));
        let engine = Engine::create(vfs.clone(), config(storage)).unwrap();

        // Commit a baseline table first so WAL has a valid initial segment and manifest.
        let base_t = engine
            .create_table(TableDefInput {
                name: "base".to_owned(),
                columns: vec![col("id", DataType::Int64, false)],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap()
            .0;
        let mut tx0 = engine.begin();
        tx0.insert(base_t, Row::new(vec![Value::Int64(1)])).unwrap();
        tx0.commit().unwrap();

        // Snapshot disk length of WAL segments BEFORE the mixed DDL+DML commit.
        let before_wal_len: Vec<(String, u64)> = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("wal-"))
            .map(|n| {
                let len = vfs.open_read(&n).unwrap().len().unwrap();
                (n, len)
            })
            .collect();

        // Commit CREATE TABLE + INSERT in ONE atomic mixed transaction.
        let mut tx = engine.begin();
        let new_t = tx
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: "atomic_mixed".to_owned(),
                    columns: vec![
                        col("id", DataType::Int64, false),
                        col("v", DataType::Text, false),
                    ],
                    primary_key: vec![ColumnId::ZERO],
                },
                None,
                TableConstraints::default(),
                Vec::new(),
                false,
            )
            .unwrap()
            .unwrap();
        tx.insert(
            new_t,
            Row::new(vec![Value::Int64(99), Value::Text("hello".into())]),
        )
        .unwrap();
        tx.commit().unwrap();

        // Snapshot all files BEFORE `drop(engine)` (simulating SIGKILL / power loss, without
        // clean-shutdown `seal_on_close()` rolling a subsequent WAL segment or updating MANIFEST).
        let live_files: Vec<(String, Vec<u8>)> = vfs
            .list()
            .unwrap()
            .into_iter()
            .map(|n| {
                let f = vfs.open_read(&n).unwrap();
                let len = f.len().unwrap() as usize;
                let buf = f.read_at(0, len).unwrap();
                (n, buf)
            })
            .collect();
        drop(engine);

        let (target_seg, before_len, full_seg) = live_files
            .iter()
            .filter(|(n, _)| n.starts_with("wal-"))
            .find_map(|(name, bytes)| {
                let before = before_wal_len
                    .iter()
                    .find(|(bn, _)| bn == name)
                    .map_or(0, |(_, l)| *l);
                let after = bytes.len() as u64;
                (after > before).then(|| (name.clone(), before, bytes.clone()))
            })
            .expect("WAL segment grew");
        let after_len = full_seg.len() as u64;

        // Sample truncation cuts across the entire paired frame: every partial cut MUST recover
        // NEITHER table nor row; the full frame MUST recover BOTH table and row.
        let frame_bytes = (after_len - before_len) as usize;
        assert!(frame_bytes > 16);
        let cuts: Vec<usize> = [
            1,
            4,
            8,
            16,
            frame_bytes / 4,
            frame_bytes / 2,
            (frame_bytes * 3) / 4,
            frame_bytes - 1,
            frame_bytes,
        ]
        .into_iter()
        .filter(|&delta| delta <= frame_bytes)
        .map(|delta| before_len as usize + delta)
        .collect();

        for cut in cuts {
            let crashed = Arc::new(SimVfs::new(cut as u64));
            for (name, buf) in &live_files {
                let mut out = crashed.create(name).unwrap();
                if name == &target_seg {
                    out.append(&full_seg[..cut]).unwrap();
                } else {
                    out.append(buf).unwrap();
                }
                out.sync_data().unwrap();
            }

            let reopened = Engine::open(crashed, config(storage)).unwrap();
            let ro = reopened.begin_read_only();
            assert_eq!(ro.scan(base_t).unwrap().len(), 1);
            if cut < after_len as usize {
                assert!(
                    matches!(
                        ro.table("atomic_mixed"),
                        Err(Error::UnknownTableName { .. })
                    ),
                    "storage={storage:?} cut={cut}/{after_len}: torn paired frame must not expose table without row"
                );
            } else {
                let tid = ro.table("atomic_mixed").unwrap();
                let rows = ro.scan(tid).unwrap();
                assert_eq!(rows.len(), 1, "full paired frame must recover table + row");
                assert_eq!(
                    rows[0].1,
                    Row::new(vec![Value::Int64(99), Value::Text("hello".into())])
                );
            }
        }
    }
}

#[test]
fn transactional_ddl_mixed_dml_updates_bitmap_fts_and_json_indexes() {
    let vfs = Arc::new(SimVfs::new(2));
    let engine = Engine::create(
        vfs,
        EngineConfig {
            row_storage: RowStorage::Lsm,
            lsm: LsmConfig::tiny(),
            ..EngineConfig::default()
        },
    )
    .unwrap();

    let (t, _) = engine
        .create_table(TableDefInput {
            name: "docs".to_owned(),
            columns: vec![
                col("id", DataType::Int64, false),
                col("cat", DataType::Text, false),
                col("body", DataType::Text, false),
                col("meta", DataType::Json, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (bm_idx, _) = engine.create_index("idx_cat", t, ColumnId::new(1)).unwrap();
    let (_, _) = engine
        .create_fulltext_index("idx_fts", t, vec![ColumnId::new(2)])
        .unwrap();
    let (jbm_idx, _) = engine
        .create_json_bitmap_index("idx_jbm", t, ColumnId::new(3))
        .unwrap();
    // Wait until the background bitmap rep has attached before testing mixed DDL+DML sync apply.
    let mut attached = false;
    for _ in 0..1000 {
        match engine
            .begin_read_only()
            .index_lookup(bm_idx, &Value::Text("seed".into()))
        {
            Ok(_) => {
                attached = true;
                break;
            }
            Err(Error::NotCovered { .. }) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("bitmap index failed to attach: {e:?}"),
        }
    }
    assert!(attached, "bitmap index did not attach in time");

    // Mixed transaction: insert a row into `docs` AND create an unrelated table in one commit.
    let mut tx = engine.begin();
    tx.insert(
        t,
        Row::new(vec![
            Value::Int64(1),
            Value::Text("rust".into()),
            Value::Text("transactional ddl atomicity".into()),
            Value::Json(Json::parse(r#"{"kind":"db"}"#).unwrap()),
        ]),
    )
    .unwrap();
    tx.create_table_with_unique_indexes(
        TableDefInput {
            name: "side".to_owned(),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::ZERO],
        },
        None,
        TableConstraints::default(),
        Vec::new(),
        false,
    )
    .unwrap();
    tx.commit().unwrap();

    let ro = engine.begin_read_only();
    assert!(ro.table("side").is_ok());

    // Verify bitmap index saw the mixed-commit insert.
    let bm_hits = ro
        .index_lookup(bm_idx, &Value::Text("rust".into()))
        .unwrap();
    assert_eq!(bm_hits.len(), 1);

    // Verify FTS index saw the mixed-commit insert.
    let fts_hits = ro.fts_search("idx_fts", "atomicity", None, 10).unwrap();
    assert_eq!(fts_hits.total_hits, 1);

    // Verify JSON-bitmap index saw the mixed-commit insert.
    let vals = [Value::Text("db".into())];
    let jbm_hits = ro
        .json_bitmap_eval(
            jbm_idx,
            &[rizzdb_txn::JsonBitmapPred::Values {
                path: "kind",
                values: &vals,
            }],
        )
        .unwrap();
    assert_eq!(jbm_hits.len(), 1);
}

#[test]
fn transactional_ddl_truncates_future_concurrent_ddl_and_savepoints_roundtrip() {
    let vfs = Arc::new(SimVfs::new(3));
    let engine = Engine::create(vfs, config(RowStorage::Lsm)).unwrap();

    let (t, _) = engine
        .create_table(TableDefInput {
            name: "items".to_owned(),
            columns: vec![
                col("id", DataType::Int64, false),
                col("code", DataType::Int64, false),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let mut seed = engine.begin();
    seed.insert(t, Row::new(vec![Value::Int64(1), Value::Int64(100)]))
        .unwrap();
    seed.commit().unwrap();

    // Start tx1 at catalog version 1, then commit TWO concurrent DDLs before tx1 stages any DDL.
    let mut tx1 = engine.begin();
    let _ = engine
        .create_table(TableDefInput {
            name: "concurrent_a".to_owned(),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let _ = engine
        .create_table(TableDefInput {
            name: "concurrent_b".to_owned(),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    // Staging DDL inside tx1 must remain isolated from concurrent_a / concurrent_b and keep
    // catalog lookups sorted so tx1 sees its own staged table.
    let staged_tid = tx1
        .create_table_with_unique_indexes(
            TableDefInput {
                name: "tx1_local".to_owned(),
                columns: vec![col("id", DataType::Int64, false)],
                primary_key: vec![ColumnId::ZERO],
            },
            None,
            TableConstraints::default(),
            Vec::new(),
            false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(tx1.table("tx1_local").unwrap(), staged_tid);
    assert!(matches!(
        tx1.table("concurrent_a"),
        Err(Error::UnknownTableName { .. })
    ));
    assert!(matches!(
        tx1.table("concurrent_b"),
        Err(Error::UnknownTableName { .. })
    ));
    // Committing tx1 must fail with WriteConflict (FCW catalog version mismatch).
    assert!(matches!(tx1.commit(), Err(Error::WriteConflict { .. })));

    // Now test interleaved savepoints with ALTER ADD/DROP COLUMN, CREATE UNIQUE INDEX, and DROP TABLE.
    let mut tx2 = engine.begin();
    tx2.insert(t, Row::new(vec![Value::Int64(2), Value::Int64(200)]))
        .unwrap();
    let sp1 = tx2.savepoint();
    let c_extra = tx2
        .add_column(t, col("extra", DataType::Int64, true), Value::Int64(7))
        .unwrap();
    assert_eq!(c_extra, ColumnId::new(2));
    // Staged CREATE UNIQUE INDEX enforces uniqueness against both committed and buffered rows.
    let uidx = tx2
        .create_index_def(
            "idx_code_u",
            t,
            IndexKind::Ordered {
                columns: vec![ColumnId::new(1)],
                desc: vec![false],
                unique: true,
            },
            false,
        )
        .unwrap()
        .unwrap();
    // Duplicate of committed row (code=100) must fail immediately.
    assert!(matches!(
        tx2.insert(
            t,
            Row::new(vec![Value::Int64(3), Value::Int64(100), Value::Int64(9)])
        ),
        Err(Error::UniqueViolation { .. })
    ));
    let sp2 = tx2.savepoint();
    tx2.drop_table(t).unwrap();
    assert!(matches!(
        tx2.table("items"),
        Err(Error::UnknownTableName { .. })
    ));
    // Rollback to sp2 restores `items`, `extra` column, `idx_code_u`, and buffered row 2!
    tx2.rollback_to(sp2);
    assert_eq!(tx2.table("items").unwrap(), t);
    assert_eq!(tx2.index("idx_code_u"), Some(uidx));
    assert_eq!(tx2.scan(t).unwrap().len(), 2);
    // Rollback to sp1 removes `extra` and `idx_code_u`, restoring 2-column buffered row 2!
    tx2.rollback_to(sp1);
    assert_eq!(tx2.table_def(t).unwrap().columns.len(), 2);
    assert_eq!(tx2.index("idx_code_u"), None);
    let rows_after_sp1 = tx2.scan(t).unwrap();
    assert_eq!(rows_after_sp1.len(), 2);
    assert_eq!(
        rows_after_sp1[1].1,
        Row::new(vec![Value::Int64(2), Value::Int64(200)])
    );
    // Commit outer row 2 + a fresh unique index on `code`.
    let uidx2 = tx2
        .create_index_def(
            "idx_code_final",
            t,
            IndexKind::Ordered {
                columns: vec![ColumnId::new(1)],
                desc: vec![false],
                unique: true,
            },
            false,
        )
        .unwrap()
        .unwrap();
    tx2.commit().unwrap();

    // Unique index is immediately ready after commit and enforces uniqueness on subsequent txns.
    assert!(
        engine
            .wait_index_ready(uidx2, Duration::from_millis(10))
            .is_ok()
    );
    let mut tx3 = engine.begin();
    assert!(matches!(
        tx3.insert(t, Row::new(vec![Value::Int64(9), Value::Int64(200)])),
        Err(Error::UniqueViolation { .. })
    ));
}
