//! True Transactional DDL tests (`ADR-0060`): torn paired-WAL crash atomicity, mixed DDL+DML
//! updates to bitmap/FTS/JSON-bitmap indexes, snapshot isolation against concurrent future DDL,
//! and savepoint rollback across interleaved DDL and DML.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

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
                name: rizzdb_core::ObjectName::in_public("base"),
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
                    name: rizzdb_core::ObjectName::in_public("atomic_mixed"),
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
                        ro.table(&rizzdb_core::ObjectName::in_public("atomic_mixed")),
                        Err(Error::UnknownTableName { .. })
                    ),
                    "storage={storage:?} cut={cut}/{after_len}: torn paired frame must not expose table without row"
                );
            } else {
                let tid = ro
                    .table(&rizzdb_core::ObjectName::in_public("atomic_mixed"))
                    .unwrap();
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
            name: rizzdb_core::ObjectName::in_public("docs"),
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
            Err(Error::NotCovered(_)) => {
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
            name: rizzdb_core::ObjectName::in_public("side"),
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
    assert!(
        ro.table(&rizzdb_core::ObjectName::in_public("side"))
            .is_ok()
    );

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
            name: rizzdb_core::ObjectName::in_public("items"),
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
            name: rizzdb_core::ObjectName::in_public("concurrent_a"),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let _ = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("concurrent_b"),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    // Staging DDL inside tx1 must remain isolated from concurrent_a / concurrent_b and keep
    // catalog lookups sorted so tx1 sees its own staged table.
    let staged_tid = tx1
        .create_table_with_unique_indexes(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("tx1_local"),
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
    assert_eq!(
        tx1.table(&rizzdb_core::ObjectName::in_public("tx1_local"))
            .unwrap(),
        staged_tid
    );
    assert!(matches!(
        tx1.table(&rizzdb_core::ObjectName::in_public("concurrent_a")),
        Err(Error::UnknownTableName { .. })
    ));
    assert!(matches!(
        tx1.table(&rizzdb_core::ObjectName::in_public("concurrent_b")),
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
            IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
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
        tx2.table(&rizzdb_core::ObjectName::in_public("items")),
        Err(Error::UnknownTableName { .. })
    ));
    // Rollback to sp2 restores `items`, `extra` column, `idx_code_u`, and buffered row 2!
    tx2.rollback_to(sp2);
    assert_eq!(
        tx2.table(&rizzdb_core::ObjectName::in_public("items"))
            .unwrap(),
        t
    );
    assert_eq!(tx2.index("public", "idx_code_u"), Some(uidx));
    assert_eq!(tx2.scan(t).unwrap().len(), 2);
    // Rollback to sp1 removes `extra` and `idx_code_u`, restoring 2-column buffered row 2!
    tx2.rollback_to(sp1);
    assert_eq!(tx2.table_def(t).unwrap().columns.len(), 2);
    assert_eq!(tx2.index("public", "idx_code_u"), None);
    let rows_after_sp1 = tx2.scan(t).unwrap();
    assert_eq!(rows_after_sp1.len(), 2);
    assert_eq!(
        rows_after_sp1[1].1,
        Row::new(vec![Value::Int64(2), Value::Int64(200)])
    );
    // Commit outer row 2 + a fresh unique index on `code`.
    let staged_uidx2 = tx2
        .create_index_def(
            "idx_code_final",
            t,
            IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
            false,
        )
        .unwrap()
        .unwrap();
    assert!(staged_uidx2.is_staged());
    tx2.commit().unwrap();
    let uidx2 = engine
        .begin_read_only()
        .index("public", "idx_code_final")
        .unwrap();
    assert!(!uidx2.is_staged());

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

#[test]
fn transactional_create_index_after_buffered_update_and_delete_preserves_tombstones() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(41));
        let cfg = config(storage);
        let engine = Engine::create(Arc::clone(&vfs), cfg.clone()).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("u", DataType::Int64, true),
                    col("other", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let mut init = engine.begin();
        let r1 = init
            .insert(
                t,
                Row::new(vec![Value::Int64(1), Value::Int64(10), Value::Int64(0)]),
            )
            .unwrap();
        let r2 = init
            .insert(
                t,
                Row::new(vec![Value::Int64(2), Value::Int64(50), Value::Int64(0)]),
            )
            .unwrap();
        init.commit().unwrap();

        // Update r1, delete r2, create UNIQUE index, then update r1 again — all in one txn.
        let mut tx = engine.begin();
        tx.update(
            t,
            r1,
            Row::new(vec![Value::Int64(1), Value::Int64(20), Value::Int64(0)]),
        )
        .unwrap();
        tx.delete(t, r2).unwrap();
        let _staged_uidx = tx
            .create_index_def(
                "idx_u",
                t,
                IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
                false,
            )
            .unwrap()
            .unwrap();
        // Second update on r1 must NOT capture uncommitted u=20 as the committed pre-image.
        tx.update(
            t,
            r1,
            Row::new(vec![Value::Int64(1), Value::Int64(20), Value::Int64(99)]),
        )
        .unwrap();
        // Also test savepoint rollback of a second staged non-unique index over buffered writes.
        let sp = tx.savepoint();
        let _tmp_idx = tx
            .create_index_def(
                "idx_other",
                t,
                IndexKind::ordered_plain(vec![ColumnId::new(2)], vec![false], false),
                false,
            )
            .unwrap()
            .unwrap();
        tx.rollback_to(sp);
        tx.commit().unwrap();
        let uidx = engine.begin_read_only().index("public", "idx_u").unwrap();

        // Duplicate u=20 must fail with UniqueViolation (no missing index entry on Ref/LSM/Col).
        let mut dup = engine.begin();
        assert!(
            matches!(
                dup.insert(
                    t,
                    Row::new(vec![Value::Int64(3), Value::Int64(20), Value::Int64(0)]),
                ),
                Err(Error::UniqueViolation { .. })
            ),
            "[{storage:?}] duplicate u=20 must be rejected"
        );
        drop(dup);

        // Old values u=10 (updated) and u=50 (deleted) must be freed with no phantom entries.
        let mut reuse = engine.begin();
        reuse
            .insert(
                t,
                Row::new(vec![Value::Int64(4), Value::Int64(10), Value::Int64(1)]),
            )
            .unwrap();
        reuse
            .insert(
                t,
                Row::new(vec![Value::Int64(5), Value::Int64(50), Value::Int64(2)]),
            )
            .unwrap();
        reuse.commit().unwrap();

        engine.checkpoint().unwrap();
        engine.close().unwrap();

        // Reopen and verify index still matches rows cleanly.
        let reopened = Engine::open(Arc::clone(&vfs), cfg).unwrap();
        assert!(
            reopened
                .wait_index_ready(uidx, Duration::from_millis(10))
                .is_ok()
        );
        let ro = reopened.begin_read_only();
        assert_eq!(ro.scan(t).unwrap().len(), 3);
        let mut dup2 = reopened.begin();
        assert!(matches!(
            dup2.insert(
                t,
                Row::new(vec![Value::Int64(6), Value::Int64(20), Value::Int64(0)]),
            ),
            Err(Error::UniqueViolation { .. })
        ));
    }
}

#[test]
fn txn_drop_index_enforces_foreign_key_dependency_guard() {
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(42));
    let engine = Engine::create(vfs, config(RowStorage::Lsm)).unwrap();
    let (parent, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("parent"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("u", DataType::Int64, true),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let mut setup_tx = engine.begin();
    let _staged_uidx = setup_tx
        .create_index_def(
            "parent_u_key",
            parent,
            IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
            false,
        )
        .unwrap()
        .unwrap();
    setup_tx.commit().unwrap();
    let uidx = engine
        .begin_read_only()
        .index("public", "parent_u_key")
        .unwrap();
    let mut constraints = TableConstraints::default();
    constraints
        .foreign_keys
        .push(rizzdb_core::ForeignKeyConstraint {
            name: Some("child_pu_fkey".to_owned()),
            columns: vec![ColumnId::new(1)],
            parent_table: parent,
            parent_columns: vec![ColumnId::new(1)],
            on_delete: rizzdb_core::ForeignKeyAction::Restrict,
            on_update: rizzdb_core::ForeignKeyAction::Restrict,
            validated: true,
        });
    engine
        .create_table_with_options(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("child"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("pu", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::new(0)],
            },
            None,
            constraints,
        )
        .unwrap();

    let mut tx = engine.begin();
    assert!(matches!(
        tx.drop_index(uidx),
        Err(Error::ForeignKeyViolation(_))
    ));
}

#[test]
fn concurrent_checkpoint_and_multi_table_commits_never_drop_fts_or_json_bitmap_rows() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(43));
    let engine = Arc::new(Engine::create(Arc::clone(&vfs), config(RowStorage::Lsm)).unwrap());
    let (docs, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("body", DataType::Text, false),
                col("meta", DataType::Json, false),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (aux, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("aux"),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (_fts_id, _) = engine
        .create_fulltext_index("docs_fts", docs, vec![ColumnId::new(1)])
        .unwrap();
    let (jbm_id, _) = engine
        .create_json_bitmap_index("docs_jbm", docs, ColumnId::new(2))
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let ckpt_engine = Arc::clone(&engine);
    let ckpt_stop = Arc::clone(&stop);
    #[allow(clippy::disallowed_methods)]
    let ckpt_thread = std::thread::spawn(move || {
        while !ckpt_stop.load(Ordering::Acquire) {
            let _ = ckpt_engine.checkpoint();
        }
    });

    const ROUNDS: i64 = 25;
    const ROWS_PER_ROUND: i64 = 8;
    for r in 0..ROUNDS {
        let mut tx = engine.begin();
        tx.insert(aux, Row::new(vec![Value::Int64(r)])).unwrap();
        for j in 0..ROWS_PER_ROUND {
            let id = r * ROWS_PER_ROUND + j;
            tx.insert(
                docs,
                Row::new(vec![
                    Value::Int64(id),
                    Value::Text("needle".into()),
                    Value::Json(Json::parse(r#"{"tag":"hit"}"#).unwrap()),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    stop.store(true, Ordering::Release);
    ckpt_thread.join().unwrap();

    let expected = (ROUNDS * ROWS_PER_ROUND) as usize;
    let expected_u64 = expected as u64;
    let vals = [Value::Text("hit".into())];
    {
        let ro = engine.begin_read_only();
        let live_fts = ro
            .fts_search("docs_fts", "needle", None, expected + 10)
            .unwrap();
        assert_eq!(
            live_fts.total_hits, expected_u64,
            "live FTS index must contain all committed docs"
        );
        let live_jbm = ro
            .json_bitmap_eval(
                jbm_id,
                &[rizzdb_txn::JsonBitmapPred::Values {
                    path: "tag",
                    values: &vals,
                }],
            )
            .unwrap();
        assert_eq!(
            live_jbm.len(),
            expected_u64,
            "live JSON bitmap index must contain all committed docs"
        );
    }

    // Clean close & reopen must keep all rows intact in persisted .fts/.jbm sidecars.
    Arc::try_unwrap(engine).ok().unwrap().close().unwrap();
    let reopened = Engine::open(Arc::clone(&vfs), config(RowStorage::Lsm)).unwrap();
    let ro = reopened.begin_read_only();
    let reopened_fts = ro
        .fts_search("docs_fts", "needle", None, expected + 10)
        .unwrap();
    assert_eq!(
        reopened_fts.total_hits, expected_u64,
        "reopened FTS sidecar must contain all committed docs"
    );
    let reopened_jbm = ro
        .json_bitmap_eval(
            jbm_id,
            &[rizzdb_txn::JsonBitmapPred::Values {
                path: "tag",
                values: &vals,
            }],
        )
        .unwrap();
    assert_eq!(
        reopened_jbm.len(),
        expected_u64,
        "reopened JSON bitmap sidecar must contain all committed docs"
    );
}

#[test]
fn skip_index_update_then_staged_create_index_preserves_existing_ordered_index_pre_images() {
    use rizzdb_core::{IndexColumn, KeyRange};
    use std::ops::Bound;

    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(44));
        let engine = Engine::create(vfs, config(storage)).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("a", DataType::Int64, false),
                    col("b", DataType::Int64, false),
                    col("c", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (ix_a, _) = engine
            .create_ordered_index("ix_a", t, vec![ColumnId::new(1)], false)
            .unwrap();
        engine
            .wait_index_ready(ix_a, Duration::from_secs(10))
            .unwrap();

        let mut seed = engine.begin();
        let r1 = seed
            .insert(
                t,
                Row::new(vec![
                    Value::Int64(1),
                    Value::Int64(10),
                    Value::Int64(100),
                    Value::Int64(1),
                ]),
            )
            .unwrap();
        let r2 = seed
            .insert(
                t,
                Row::new(vec![
                    Value::Int64(2),
                    Value::Int64(20),
                    Value::Int64(200),
                    Value::Int64(2),
                ]),
            )
            .unwrap();
        seed.commit().unwrap();

        // Update non-indexed column `c` (`skip_index`), then stage a new ordered index `ix_b`,
        // then DELETE r1 and UPDATE r2's indexed column `a`. Pre-images for `ix_a` must still
        // be captured so `ix_a` emits OldEntry tombstones for a=10 and a=20.
        let mut tx = engine.begin();
        tx.update(
            t,
            r1,
            Row::new(vec![
                Value::Int64(1),
                Value::Int64(10),
                Value::Int64(100),
                Value::Int64(11),
            ]),
        )
        .unwrap();
        tx.update(
            t,
            r2,
            Row::new(vec![
                Value::Int64(2),
                Value::Int64(20),
                Value::Int64(200),
                Value::Int64(22),
            ]),
        )
        .unwrap();
        let _staged_ix_b = tx
            .create_index_def(
                "ix_b",
                t,
                IndexKind::ordered_plain(vec![ColumnId::new(2)], vec![false], false),
                false,
            )
            .unwrap()
            .unwrap();
        tx.delete(t, r1).unwrap();
        tx.update(
            t,
            r2,
            Row::new(vec![
                Value::Int64(2),
                Value::Int64(25),
                Value::Int64(200),
                Value::Int64(22),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();

        let all = KeyRange::index(
            &[IndexColumn {
                data_type: DataType::Int64,
                nullable: false,
                desc: false,
            }],
            &[],
            Bound::Unbounded,
            Bound::Unbounded,
        )
        .unwrap();
        let ro = engine.begin_read_only();
        let ix_b = ro.index("public", "ix_b").unwrap();
        let got_a: Vec<(Vec<Value>, _)> = ro.index_entries(ix_a, &all, None).unwrap();
        assert_eq!(
            got_a,
            vec![(vec![Value::Int64(25)], r2)],
            "[{storage:?}] ix_a must not retain stale entries for deleted/updated rows"
        );
        let range_a = ro.index_range(ix_a, &all, None).unwrap();
        assert_eq!(range_a.len(), 1, "[{storage:?}] ix_a range len");
        assert_eq!(range_a[0].0, r2);
        let got_b: Vec<(Vec<Value>, _)> = ro.index_entries(ix_b, &all, None).unwrap();
        assert_eq!(
            got_b,
            vec![(vec![Value::Int64(200)], r2)],
            "[{storage:?}] ix_b must reflect only surviving row"
        );
    }
}

#[test]
fn online_unique_index_build_and_staged_virtual_index_id_preserve_snapshot_isolation() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(45));
        let engine = Engine::create(vfs, config(storage)).unwrap();

        // Part A: online unique index backfill stamped at T0 from S > T0 must not leak future
        // committed rows into a transaction whose snapshot predates IndexReady.
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t_online"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("u", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let mut init = engine.begin();
        init.insert(t, Row::new(vec![Value::Int64(1), Value::Int64(10)]))
            .unwrap();
        init.commit().unwrap();

        let (u_idx, _) = engine
            .create_ordered_index("t_online_u", t, vec![ColumnId::new(1)], true)
            .unwrap();

        let mut ro_before = engine.begin();
        let mut rw_before = engine.begin();

        let mut future = engine.begin();
        future
            .insert(t, Row::new(vec![Value::Int64(2), Value::Int64(20)]))
            .unwrap();
        future.commit().unwrap();

        // Advance online build past backfill completion (phase >= 4 flips `index_complete`)
        // before committing IndexReady.
        for _ in 0..1_000 {
            if engine.index_build_state(u_idx).is_none_or(|s| s.phase >= 4) {
                break;
            }
            engine.build_step(u_idx);
        }

        let probe_future = Row::new(vec![Value::Int64(99), Value::Int64(20)]);
        assert_eq!(
            ro_before
                .row_id_by_unique_index(t, u_idx, &probe_future)
                .unwrap(),
            None,
            "[{storage:?}] snapshot before T1 must not observe future row via backfilled index"
        );
        assert!(
            !ro_before
                .assert_unique_index_exists(t, u_idx, &probe_future)
                .unwrap(),
            "[{storage:?}] assert_unique_index_exists must respect snapshot isolation"
        );
        // Local insert of u=20 does not prematurely see future T1 row, and conflicts via FCW at
        // commit on all storages.
        rw_before
            .insert(t, Row::new(vec![Value::Int64(3), Value::Int64(20)]))
            .unwrap();
        assert!(
            matches!(
                rw_before.commit(),
                Err(Error::WriteConflict { .. } | Error::UniqueViolation { .. })
            ),
            "[{storage:?}] duplicate unique insert must conflict at commit"
        );

        // A non-conflicting insert opened before `Flag` (read_ts < F) records `complete = false`
        // and must be rejected with `SchemaChanged` on Lsm/Column once `index_complete` flips.
        if storage != RowStorage::Reference {
            let mut rw_clean = ro_before;
            rw_clean
                .insert(t, Row::new(vec![Value::Int64(4), Value::Int64(30)]))
                .unwrap();
            assert_eq!(
                rw_clean.commit().unwrap_err(),
                Error::SchemaChanged { table: t },
                "[{storage:?}] commit must reject pre-Flag probe after index_complete flips"
            );
        } else {
            drop(ro_before);
        }
        engine
            .wait_index_ready(u_idx, Duration::from_secs(10))
            .unwrap();

        // Part B: staged CREATE UNIQUE INDEX uses the disjoint staged IndexId namespace
        // (`STAGED_ID_BIT`), so it can never alias a concurrently committed unique index on the
        // same table; lookups/inserts inside the staging txn never probe the concurrent index.
        let (t2, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t_staged"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("a", DataType::Int64, false),
                    col("b", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let mut s0 = engine.begin();
        s0.insert(
            t2,
            Row::new(vec![Value::Int64(1), Value::Int64(10), Value::Int64(99)]),
        )
        .unwrap();
        s0.commit().unwrap();

        let mut tx_staged = engine.begin();

        // Concurrent committed unique index on column `a` claims the next IndexId in shared Table.
        let (ix_a, _) = engine
            .create_ordered_index("t_staged_a", t2, vec![ColumnId::new(1)], true)
            .unwrap();
        engine
            .wait_index_ready(ix_a, Duration::from_secs(10))
            .unwrap();

        // Stage a unique index on column `b` inside `tx_staged` (disjoint staged IndexId).
        let ix_b = tx_staged
            .create_index_def(
                "t_staged_b",
                t2,
                IndexKind::ordered_plain(vec![ColumnId::new(2)], vec![false], true),
                false,
            )
            .unwrap()
            .unwrap();
        assert!(ix_b.is_staged(), "staged IndexId must carry STAGED_ID_BIT");
        assert_ne!(
            ix_b, ix_a,
            "staged IndexId must be disjoint from committed IndexId"
        );

        // b=10 collides with ix_a's key a=10 on the shared table, NOT with b=99.
        let probe_b10 = Row::new(vec![Value::Int64(2), Value::Int64(20), Value::Int64(10)]);
        assert_eq!(
            tx_staged
                .row_id_by_unique_index(t2, ix_b, &probe_b10)
                .unwrap(),
            None,
            "[{storage:?}] staged unique lookup must not probe concurrent committed index"
        );
        assert!(
            !tx_staged
                .assert_unique_index_exists(t2, ix_b, &probe_b10)
                .unwrap(),
            "[{storage:?}] staged unique existence check must not probe concurrent committed index"
        );
        tx_staged
            .insert(t2, probe_b10)
            .expect("staged unique insert must not falsely collide with concurrent ix_a");
    }
}

#[test]
fn mixed_ddl_and_skip_index_update_with_add_or_drop_column_emits_no_spurious_index_deltas() {
    use rizzdb_core::{IndexColumn, KeyRange};
    use std::ops::Bound;

    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(46));
        let engine = Engine::create(vfs, config(storage)).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t_mix"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("a", DataType::Int64, false),
                    col("b", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (ix_a, _) = engine
            .create_ordered_index("t_mix_a", t, vec![ColumnId::new(1)], false)
            .unwrap();
        engine
            .wait_index_ready(ix_a, Duration::from_secs(10))
            .unwrap();
        let mut seed = engine.begin();
        let r1 = seed
            .insert(
                t,
                Row::new(vec![Value::Int64(1), Value::Int64(10), Value::Int64(100)]),
            )
            .unwrap();
        seed.commit().unwrap();

        // Case 1: skip_index update on non-indexed col `b` + ADD COLUMN `c` + COMMIT.
        let mut tx1 = engine.begin();
        tx1.update_columns(t, r1, &[(ColumnId::new(2), Value::Int64(200))])
            .unwrap();
        tx1.add_column(t, col("c", DataType::Int64, true), Value::Int64(0))
            .unwrap();
        tx1.commit().unwrap();
        assert!(
            !engine.poisoned(),
            "[{storage:?}] engine poisoned on ADD COLUMN"
        );

        // Case 2: skip_index update on non-indexed col `b` + DROP COLUMN `b` + COMMIT.
        let mut tx2 = engine.begin();
        tx2.update_columns(t, r1, &[(ColumnId::new(2), Value::Int64(300))])
            .unwrap();
        tx2.drop_column(t, ColumnId::new(2)).unwrap();
        tx2.commit().unwrap();
        assert!(
            !engine.poisoned(),
            "[{storage:?}] engine poisoned on DROP COLUMN"
        );

        let all = KeyRange::index(
            &[IndexColumn {
                data_type: DataType::Int64,
                nullable: false,
                desc: false,
            }],
            &[],
            Bound::Unbounded,
            Bound::Unbounded,
        )
        .unwrap();
        let ro = engine.begin_read_only();
        assert_eq!(
            ro.index_entries(ix_a, &all, None).unwrap(),
            vec![(vec![Value::Int64(10)], r1)],
            "[{storage:?}] ix_a must remain exact after mixed DDL+skip_index commits"
        );
    }
}

#[test]
fn staged_inline_unique_visible_to_ready_unique_indexes_and_dropped_bitmap_rejected() {
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(47));
    let engine = Engine::create(vfs, config(RowStorage::Lsm)).unwrap();

    // 1. Staged CREATE TABLE with inline unique index must be visible in `ready_unique_indexes_of`.
    let mut tx = engine.begin();
    let parent = tx
        .create_table_with_unique_indexes(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("p_inline"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("u", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::new(0)],
            },
            None,
            TableConstraints::default(),
            vec![("p_inline_u_key".to_owned(), vec![ColumnId::new(1)])],
            false,
        )
        .unwrap()
        .unwrap();
    let ready = tx.ready_unique_indexes_of(parent);
    assert_eq!(ready.len(), 2);
    assert_eq!(ready[0].name, "p_inline_pkey");
    assert_eq!(ready[1].name, "p_inline_u_key");
    tx.commit().unwrap();

    // 2. Staged DROP INDEX on a bitmap index must prevent reads via index_lookup and facet_counts.
    let (bt, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("bt"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("cat", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (bmp, _) = engine.create_index("bt_cat", bt, ColumnId::new(1)).unwrap();
    let mut ins = engine.begin();
    ins.insert(bt, Row::new(vec![Value::Int64(1), Value::text("books")]))
        .unwrap();
    ins.commit().unwrap();

    let mut dtx = engine.begin();
    dtx.drop_index(bmp).unwrap();
    assert!(matches!(
        dtx.index_lookup(bmp, &Value::text("books")),
        Err(Error::NotCovered(_))
    ));
    assert!(matches!(dtx.facet_counts(bmp), Err(Error::NotCovered(_))));

    // 3. WalReader rejects Timestamp::new(u64::MAX) without panicking.
    let vfs2 = SimVfs::new(48);
    assert!(matches!(
        rizzdb_log::wal::WalReader::new(&vfs2, rizzdb_core::Timestamp::new(u64::MAX)),
        Err(Error::WalCorrupted(_))
    ));
}

#[test]
fn staged_unique_index_with_fk_fences_writers_under_zero_workers_and_across_reopen() {
    use rizzdb_core::{ForeignKeyAction, ForeignKeyConstraint};
    use rizzdb_txn::{Executor, Step, TaskHandle, TaskName};

    struct PausedExecutor;
    impl Executor for PausedExecutor {
        fn spawn(&self, _name: TaskName, _task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
            TaskHandle::new(|| {})
        }
        fn shutdown(&self) {}
    }

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(49));
        let zero_worker_cfg = |s: RowStorage| EngineConfig {
            row_storage: s,
            lsm: LsmConfig::tiny(),
            maintenance: rizzdb_txn::Maintenance::Executor(Arc::new(PausedExecutor)),
            ..EngineConfig::default()
        };

        let engine = Engine::create(vfs.clone(), zero_worker_cfg(storage)).unwrap();
        let (parent, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("parent"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("u", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let mut seed = engine.begin();
        seed.insert(parent, Row::new(vec![Value::Int64(1), Value::Int64(10)]))
            .unwrap();
        seed.commit().unwrap();

        // Commit transactional CREATE UNIQUE INDEX on existing `parent(u)` + child FK referencing
        // it in one transaction while `workers == 0` (so the build cannot finish during commit).
        let mut tx = engine.begin();
        let _staged_idx_u = tx
            .create_index_def(
                "parent_u_uniq",
                parent,
                IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
                false,
            )
            .unwrap()
            .unwrap();
        let child_constraints = TableConstraints {
            foreign_keys: vec![ForeignKeyConstraint {
                name: Some("child_pu_fkey".to_owned()),
                columns: vec![ColumnId::new(1)],
                parent_table: parent,
                parent_columns: vec![ColumnId::new(1)],
                on_delete: ForeignKeyAction::Restrict,
                on_update: ForeignKeyAction::Restrict,
                validated: true,
            }],
            ..TableConstraints::default()
        };
        tx.create_table_with_unique_indexes(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("child"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("pu", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            },
            None,
            child_constraints,
            vec![],
            false,
        )
        .unwrap();
        tx.commit().unwrap();
        let idx_u = engine
            .begin_read_only()
            .index("public", "parent_u_uniq")
            .unwrap();

        // 1. Before `idx_u` reaches IndexReady under `workers == 0`, concurrent duplicate writes
        // to `parent` MUST be fenced with SchemaChanged and `idx_u` cannot be dropped.
        let mut dup = engine.begin();
        dup.insert(parent, Row::new(vec![Value::Int64(2), Value::Int64(10)]))
            .unwrap();
        assert!(
            matches!(dup.commit(), Err(Error::SchemaChanged { .. })),
            "[{storage:?}] writer must be fenced while staged unique index builds under workers=0"
        );
        assert!(
            matches!(engine.drop_index(idx_u), Err(Error::ForeignKeyViolation(_))),
            "[{storage:?}] FK-referenced unique index must not be droppable"
        );

        // 2. Crash and reopen before `idx_u` becomes ready: Engine::open must restore the fence.
        drop(engine);
        let reopened = Engine::open(vfs.clone(), zero_worker_cfg(storage)).unwrap();
        let mut dup2 = reopened.begin();
        dup2.insert(parent, Row::new(vec![Value::Int64(2), Value::Int64(10)]))
            .unwrap();
        assert!(
            matches!(dup2.commit(), Err(Error::SchemaChanged { .. })),
            "[{storage:?}] writer must remain fenced after reopen before IndexReady"
        );
        assert!(
            matches!(
                reopened.drop_index(idx_u),
                Err(Error::ForeignKeyViolation(_))
            ),
            "[{storage:?}] FK-referenced unique index must not be droppable after reopen"
        );

        // 3. Reopen with Manual maintenance, drive `idx_u` to IndexReady, and verify the fence
        // lifts cleanly while uniqueness is enforced.
        drop(reopened);
        let manual = Engine::open(vfs, config(storage)).unwrap();
        manual
            .wait_index_ready(idx_u, Duration::from_secs(10))
            .unwrap();

        let mut ok_tx = manual.begin();
        ok_tx
            .insert(parent, Row::new(vec![Value::Int64(2), Value::Int64(20)]))
            .unwrap();
        ok_tx.commit().unwrap();

        let mut bad_tx = manual.begin();
        let bad_res = bad_tx
            .insert(parent, Row::new(vec![Value::Int64(3), Value::Int64(10)]))
            .and_then(|_| bad_tx.commit());
        assert!(
            matches!(bad_res, Err(Error::UniqueViolation { .. })),
            "[{storage:?}] unique index must enforce uniqueness once ready, got {bad_res:?}"
        );
    }
}

#[test]
fn row_id_by_unique_index_preserves_snapshot_after_concurrent_drop_and_truncate() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(50));
        let engine = Engine::create(vfs, config(storage)).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t_snap_u"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("u", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (u_idx, _) = engine
            .create_ordered_index("t_snap_u_idx", t, vec![ColumnId::new(1)], true)
            .unwrap();
        engine
            .wait_index_ready(u_idx, Duration::from_secs(10))
            .unwrap();

        let mut seed = engine.begin();
        let rid = seed
            .insert(t, Row::new(vec![Value::Int64(1), Value::Int64(100)]))
            .unwrap();
        seed.commit().unwrap();

        let probe = Row::new(vec![Value::Int64(99), Value::Int64(100)]);

        // 1. Concurrent DROP INDEX after snapshot `s_drop` opens must fall back to snapshot scan.
        let mut s_drop = engine.begin_read_only();
        engine.drop_index(u_idx).unwrap();
        assert_eq!(
            s_drop.row_id_by_unique_index(t, u_idx, &probe).unwrap(),
            Some(rid),
            "[{storage:?}] row_id_by_unique_index must see row in snapshot after concurrent DROP INDEX"
        );
        assert!(
            s_drop.assert_unique_index_exists(t, u_idx, &probe).unwrap(),
            "[{storage:?}] assert_unique_index_exists must see row in snapshot after concurrent DROP INDEX"
        );
        drop(s_drop);

        // 2. Concurrent TRUNCATE TABLE (which swaps the underlying table/index storage) must
        // likewise fall back to snapshot scan rather than returning false None.
        let (u_idx2, _) = engine
            .create_ordered_index("t_snap_u_idx2", t, vec![ColumnId::new(1)], true)
            .unwrap();
        engine
            .wait_index_ready(u_idx2, Duration::from_secs(10))
            .unwrap();
        let s_trunc = engine.begin_read_only();
        engine.truncate_table(t).unwrap();
        assert_eq!(
            s_trunc.row_id_by_unique_index(t, u_idx2, &probe).unwrap(),
            Some(rid),
            "[{storage:?}] row_id_by_unique_index must see row in snapshot after concurrent TRUNCATE"
        );
        drop(s_trunc);
    }

    // 3. Inline unique_indexes count > u16::MAX is rejected cleanly before WAL encoding.
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(51));
    let engine = Engine::create(vfs, config(RowStorage::Lsm)).unwrap();
    let too_many: Vec<(String, Vec<ColumnId>)> = (0..=usize::from(u16::MAX))
        .map(|i| (format!("u_{i}"), vec![ColumnId::new(1)]))
        .collect();
    let mut tx = engine.begin();
    let err = tx
        .create_table_with_unique_indexes(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("too_many_uniques"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("u", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::new(0)],
            },
            None,
            TableConstraints::default(),
            too_many,
            false,
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::InvalidSchema { .. }),
        "expected InvalidSchema for >u16::MAX inline unique indexes, got {err:?}"
    );
}

/// Transactional `CREATE INDEX` on an existing table's `TEXT` column must:
/// 1. Register the table in FCW 2 so a concurrent transaction inserting an oversized (>16 KiB)
///    string causes `WriteConflict` *before* WAL commit (never partially committing DML + DDL and
///    returning a post-commit `IndexBuildFailed`).
/// 2. Stream projected columns in $O(1)$ memory for non-unique variable-key checks (succeeding
///    under a tight `memory_budget`) while rejecting a staged `CREATE UNIQUE INDEX` with
///    `MemoryBudgetExceeded` once unique keys exceed the configured budget.
#[test]
fn transactional_non_unique_text_index_fcw_and_streaming_budget_bounds() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(61);
        let engine = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("notes"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("body", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut seed = engine.begin();
            seed.insert(t, Row::new(vec![Value::Int64(1), Value::Text("ok".into())]))
                .unwrap();
            seed.commit().unwrap();
        }

        // T1 stages DML + non-unique TEXT ordered index over existing table `t`.
        let mut t1 = engine.begin();
        t1.insert(
            t,
            Row::new(vec![Value::Int64(2), Value::Text("from_t1".into())]),
        )
        .unwrap();
        t1.create_index_def(
            "idx_notes_body",
            t,
            IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], false),
            false,
        )
        .unwrap();

        // Concurrent T2 commits a >16 KiB TEXT row before T1 commits.
        let mut t2 = engine.begin();
        let huge = "x".repeat(rizzdb_core::MAX_ENCODED_KEY_BYTES + 256);
        t2.insert(t, Row::new(vec![Value::Int64(3), Value::Text(huge.into())]))
            .unwrap();
        t2.commit().unwrap();

        // T1 must abort cleanly with WriteConflict BEFORE committing to WAL.
        let err = t1.commit().unwrap_err();
        assert!(
            matches!(err, Error::WriteConflict { table, .. } if table == t),
            "[{storage:?}] expected WriteConflict before commit, got {err:?}"
        );
        // Neither T1's row (id=2) nor `idx_notes_body` may exist in the database.
        let ro = engine.begin_read_only();
        assert_eq!(ro.index("public", "idx_notes_body"), None);
        let ids: Vec<Value> = ro
            .scan(t)
            .unwrap()
            .into_iter()
            .map(|(_, r)| r.values()[0].clone())
            .collect();
        assert_eq!(ids, vec![Value::Int64(1), Value::Int64(3)]);
        drop(ro);
        engine.close().unwrap();

        // Part 2: tight `memory_budget` (64 KiB -> 16 KiB unique validation cap).
        let vfs_tight = SimVfs::new(62);
        let mut tight_cfg = config(storage);
        tight_cfg.lsm.memory_budget = 64 << 10;
        let engine_tight = Engine::create(Arc::new(vfs_tight), tight_cfg).unwrap();
        let (t_tight, _) = engine_tight
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("tight_notes"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("tag", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut seed = engine_tight.begin();
            for i in 0..40i64 {
                let s = format!("k{i:04}-{}", "a".repeat(1024));
                seed.insert(
                    t_tight,
                    Row::new(vec![Value::Int64(i), Value::Text(s.into())]),
                )
                .unwrap();
            }
            seed.commit().unwrap();
        }

        // Staged non-unique TEXT index streams in O(1) memory and succeeds under the tight budget.
        let mut tx_non_unique = engine_tight.begin();
        tx_non_unique
            .create_index_def(
                "idx_tight_non_unique",
                t_tight,
                IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], false),
                false,
            )
            .unwrap();
        tx_non_unique.commit().unwrap();

        // Staged UNIQUE TEXT index exceeds the 16 KiB unique validation budget and fails cleanly
        // with `MemoryBudgetExceeded`.
        let mut tx_unique = engine_tight.begin();
        let err = tx_unique
            .create_index_def(
                "idx_tight_unique",
                t_tight,
                IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
                false,
            )
            .unwrap_err();
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "[{storage:?}] expected MemoryBudgetExceeded under tight budget, got {err:?}"
        );
        drop(tx_unique);
        engine_tight.close().unwrap();
    }
}

#[test]
fn auto_commit_fts_jbm_backfill_fault_reopened_unique_fence_and_dollar_facet() {
    use rizzdb_txn::testing::ReadFaults;
    use rizzdb_txn::{Executor, Step, TaskHandle, TaskName, TestHooks};

    struct PausedExecutor;
    impl Executor for PausedExecutor {
        fn spawn(&self, _name: TaskName, _task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
            TaskHandle::new(|| {})
        }
        fn shutdown(&self) {}
    }

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        // Part A: Auto-commit `create_fulltext_index` and `create_json_bitmap_index` must return
        // `Ok((id, commit_ts))` once the catalog DDL is durably committed in WAL, even if a
        // transient table read fault fails the post-commit backfill (degrading to scan fallback
        // and rebuilding cleanly on reopen).
        let vfs = Arc::new(SimVfs::new(63));
        let faults = ReadFaults::new("docs");
        let mut cfg = config(storage);
        cfg.test = TestHooks {
            read_faults: Some(faults.clone()),
            ..TestHooks::default()
        };
        let engine = Engine::create(vfs.clone(), cfg.clone()).unwrap();
        let (docs, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("docs"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("body", DataType::Text, false),
                    col("meta", DataType::Json, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut seed = engine.begin();
            seed.insert(
                docs,
                Row::new(vec![
                    Value::Int64(1),
                    Value::text("quantum entanglement"),
                    Value::Json(rizzdb_core::Json::parse(r#"{"$":{"x":"alpha"}}"#).unwrap()),
                ]),
            )
            .unwrap();
            seed.commit().unwrap();
        }

        // Inject read fault on `docs` before creating FTS and JBM indexes.
        faults.fail_reads(true);
        let (fts_id, _) = engine
            .create_fulltext_index("docs_fts", docs, vec![ColumnId::new(1)])
            .expect(
                "committed auto-commit FTS DDL must not return Err on post-commit backfill I/O",
            );
        let (jbm_id, _) = engine
            .create_json_bitmap_index("docs_jbm", docs, ColumnId::new(2))
            .expect(
                "committed auto-commit JBM DDL must not return Err on post-commit backfill I/O",
            );
        {
            let ro = engine.begin_read_only();
            assert_eq!(ro.index("public", "docs_fts"), Some(fts_id));
            assert_eq!(ro.index("public", "docs_jbm"), Some(jbm_id));
        }

        // Clear fault: both FTS and JBM signal NotCovered cleanly (no table-scan fallback,
        // `ADR-0083`) until reopen rebuilds both segmented indexes from the table authority.
        faults.fail_reads(false);
        assert!(
            matches!(
                engine.fts_search("docs_fts", "quantum", 10),
                Err(Error::NotCovered(_))
            ),
            "[{storage:?}] failed FTS backfill must return NotCovered until reopen"
        );
        {
            let ro = engine.begin_read_only();
            assert!(matches!(
                ro.json_bitmap_facet_counts(jbm_id, None, None, &[], &[], &["$.$.x".to_owned()]),
                Err(Error::NotCovered(_))
            ));
        }

        engine.close().unwrap();
        let reopened = Engine::open(vfs.clone(), config(storage)).unwrap();
        assert_eq!(
            reopened
                .fts_search("docs_fts", "quantum", 10)
                .unwrap()
                .total_hits,
            1,
            "[{storage:?}] rebuilt FTS after reopen"
        );
        // Part C: `json_bitmap_facet_counts` with literal `$` key (`"$.$.x"`) must strip `"$."`
        // only once.
        {
            let ro = reopened.begin_read_only();
            let facets = ro
                .json_bitmap_facet_counts(jbm_id, None, None, &[], &[], &["$.$.x".to_owned()])
                .unwrap();
            assert_eq!(
                facets.columns,
                vec![vec![(Value::text("alpha"), 1)]],
                "[{storage:?}] live json_bitmap_facet_counts must preserve literal `$` key"
            );
        }
        reopened.close().unwrap();

        // Part B: Non-FK transactional `CREATE UNIQUE INDEX` that closes/crashes before
        // `IndexReady` must retain its `staged_unique_building` write fence across reopen so a
        // concurrent writer cannot commit a duplicate and cause `build_step` to drop the index.
        let vfs_u = Arc::new(SimVfs::new(64));
        let manual_cfg = || EngineConfig {
            row_storage: storage,
            lsm: LsmConfig::tiny(),
            maintenance: rizzdb_txn::Maintenance::Executor(Arc::new(PausedExecutor)),
            ..EngineConfig::default()
        };
        let e1 = Engine::create(vfs_u.clone(), manual_cfg()).unwrap();
        let (u_tbl, _) = e1
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("u_tbl"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("code", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut s = e1.begin();
            s.insert(u_tbl, Row::new(vec![Value::Int64(1), Value::Int64(42)]))
                .unwrap();
            s.commit().unwrap();
        }
        let u_idx = {
            let mut tx = e1.begin();
            let _staged_id = tx
                .create_index_def(
                    "u_tbl_code",
                    u_tbl,
                    IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
                    false,
                )
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            e1.begin_read_only().index("public", "u_tbl_code").unwrap()
        };
        // Checkpoint before close to prove transactional unique provenance survives checkpoints too.
        e1.checkpoint().unwrap();
        // Close before `IndexReady` (PausedExecutor keeps the index Building) and reopen.
        e1.close().unwrap();

        let e2 = Engine::open(vfs_u, manual_cfg()).unwrap();
        let mut dup = e2.begin();
        dup.insert(u_tbl, Row::new(vec![Value::Int64(2), Value::Int64(42)]))
            .unwrap();
        assert_eq!(
            dup.commit().unwrap_err(),
            Error::SchemaChanged { table: u_tbl },
            "[{storage:?}] reopened building unique index must fence concurrent writers"
        );
        for _ in 0..1_000 {
            if e2.build_step(u_idx) == Step::Done {
                break;
            }
        }
        assert_eq!(
            e2.begin_read_only().index("public", "u_tbl_code"),
            Some(u_idx),
            "[{storage:?}] committed unique index must finish Ready and survive reopen"
        );
        let mut dup2 = e2.begin();
        let res = dup2
            .insert(u_tbl, Row::new(vec![Value::Int64(3), Value::Int64(42)]))
            .and_then(|_| dup2.commit());
        assert!(
            matches!(res, Err(Error::UniqueViolation { .. })),
            "[{storage:?}] ready unique index must enforce uniqueness, got {res:?}"
        );
        e2.close().unwrap();

        // Part C: Standalone online `create_ordered_index(..., unique = true)` (docs/internals/indexes-and-segments.md) must
        // stay non-blocking for concurrent DML across crash/reopen (never fenced as transactional).
        let vfs_o = Arc::new(SimVfs::new(65));
        let o1 = Engine::create(vfs_o.clone(), manual_cfg()).unwrap();
        let (o_tbl, _) = o1
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("o_tbl"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("code", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut s = o1.begin();
            s.insert(o_tbl, Row::new(vec![Value::Int64(1), Value::Int64(10)]))
                .unwrap();
            s.commit().unwrap();
        }
        let (o_idx, _) = o1
            .create_ordered_index("o_tbl_code", o_tbl, vec![ColumnId::new(1)], true)
            .unwrap();
        o1.close().unwrap();

        let o2 = Engine::open(vfs_o, manual_cfg()).unwrap();
        let mut w = o2.begin();
        w.insert(o_tbl, Row::new(vec![Value::Int64(2), Value::Int64(20)]))
            .unwrap();
        w.commit().unwrap_or_else(|e| {
            panic!("[{storage:?}] reopened online unique build must not fence DML, got {e:?}")
        });
        for _ in 0..1_000 {
            if o2.build_step(o_idx) == Step::Done {
                break;
            }
        }
        assert_eq!(
            o2.begin_read_only().index("public", "o_tbl_code"),
            Some(o_idx)
        );
        o2.close().unwrap();
    }
}

#[test]
fn jbm_and_fts_memory_budget_bounds_and_streaming_persist() {
    use rizzdb_core::Json;
    use rizzdb_txn::{LsmConfig, Maintenance};

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(
            0x6100 + if storage == RowStorage::Column { 1 } else { 0 },
        ));
        let make_cfg = || EngineConfig {
            row_storage: storage,
            maintenance: Maintenance::Manual,
            wal_preallocation: rizzdb_txn::WalPreallocation::Off,
            lsm: LsmConfig {
                memory_budget: 256 * 1024, // 256 KiB -> max_index_bytes = 64 KiB, max_build_bytes = 256 KiB
                ..LsmConfig::tiny()
            },
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::clone(&vfs), make_cfg()).unwrap();

        // 1. JsonBitmapIndex under tight memory_budget + >1 KiB text scalars: stays strictly
        //    bounded in RAM, returns 100% exact facet counts & lookups, and round-trips via
        //    streaming `.jbm` persistence across checkpoint + reopen.
        let (jt, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("jbm_bounded"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("meta", DataType::Json, true),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (jbm_idx, _) = e
            .create_json_bitmap_index("jbm_bounded_idx", jt, ColumnId::new(1))
            .unwrap();

        let big_bio = "b".repeat(2048);
        {
            let mut tx = e.begin();
            for i in 0..100i64 {
                let hot_val = format!("val_{i:04}_{}", "x".repeat(700));
                let cat = if i % 4 == 0 { "alpha" } else { "beta" };
                let doc = Json::parse(&format!(
                    r#"{{"hot":"{hot_val}","bio":"{big_bio}","cat":"{cat}"}}"#
                ))
                .unwrap();
                tx.insert(jt, Row::new(vec![Value::Int64(i), Value::Json(doc)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }

        let rep = e.representation_bytes();
        assert!(
            rep.json_bitmap <= 96 * 1024,
            "[{storage:?}] JsonBitmapIndex RAM must stay bounded near 64 KiB cap, got {}",
            rep.json_bitmap
        );

        let verify_jbm = |eng: &Engine, phase: &str| {
            let ro = eng.begin_read_only();
            let facets = ro
                .json_bitmap_facet_counts(
                    jbm_idx,
                    None,
                    None,
                    &[],
                    &[],
                    &["$.cat".to_owned(), "$.hot".to_owned()],
                )
                .unwrap();
            assert_eq!(facets.matched, 100, "[{storage:?}] {phase} matched");
            assert_eq!(
                facets.columns[0],
                vec![(Value::text("alpha"), 25), (Value::text("beta"), 75)],
                "[{storage:?}] {phase} cat facets must be exact"
            );
            assert_eq!(
                facets.columns[1].len(),
                100,
                "[{storage:?}] {phase} spilled hot path facets must still be 100% exact"
            );
            let probe = Value::text(&format!("val_0042_{}", "x".repeat(700)));
            let matched = ro
                .json_bitmap_facet_counts(
                    jbm_idx,
                    None,
                    None,
                    &[],
                    &[("$.hot".to_owned(), vec![probe])],
                    &["$.cat".to_owned()],
                )
                .unwrap();
            assert_eq!(
                matched.matched, 1,
                "[{storage:?}] {phase} spilled hot lookup must match exactly 1 row"
            );
            let bio_probe = Value::text(&big_bio);
            let bio_matched = ro
                .json_bitmap_facet_counts(
                    jbm_idx,
                    None,
                    None,
                    &[],
                    &[("$.bio".to_owned(), vec![bio_probe])],
                    &["$.cat".to_owned()],
                )
                .unwrap();
            assert_eq!(
                bio_matched.matched, 100,
                "[{storage:?}] {phase} >1 KiB text scalar lookup must match all 100 rows"
            );
        };
        verify_jbm(&e, "before-checkpoint");

        // 2. FtsBulkBuilder under tight 256 KiB build budget: inserting enough distinct terms to
        //    exceed max_build_bytes causes CREATE FULLTEXT INDEX to succeed and degrade cleanly
        //    to scan_fallback with exact fts_search results before and after reopen.
        let (ft, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("fts_bounded"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("title", DataType::Text, false),
                    col("body", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        {
            let mut tx = e.begin();
            for i in 0..120i64 {
                let mut body = String::with_capacity(640);
                for k in 0..55 {
                    use std::fmt::Write;
                    let _ = write!(&mut body, "tok{i}x{k} ");
                }
                if i == 77 {
                    body.push_str("needleword");
                }
                tx.insert(
                    ft,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::text(&format!("doc{i}")),
                        Value::text(&body),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let (fts_idx, _) = e
            .create_fulltext_index(
                "fts_bounded_idx",
                ft,
                vec![ColumnId::new(1), ColumnId::new(2)],
            )
            .unwrap();
        // Segmented FTS (`ADR-0083`) spills and streaming-merges its base `.seg` under tiny
        // budgets with zero size cap and zero table-scan fallback; resident memory stays tiny
        // (segment directory metadata only).
        assert!(
            e.representation_bytes().fts < 128 * 1024,
            "[{storage:?}] segmented FTS resident memory must stay bounded, got {} bytes",
            e.representation_bytes().fts
        );
        let hits = e.fts_search("fts_bounded_idx", "needleword", 10).unwrap();
        assert_eq!(hits.total_hits, 1, "[{storage:?}] FTS search before reopen");
        assert_eq!(hits.rows[0].1.values()[0], Value::Int64(77));

        e.checkpoint_flushing().unwrap();
        e.close().unwrap();

        let reopened = Engine::open(Arc::clone(&vfs), make_cfg()).unwrap();
        verify_jbm(&reopened, "after-reopen");
        assert!(
            reopened
                .recovery_report()
                .derived_loaded
                .contains(&rizzdb_log::manifest::RepKey::Index(fts_idx)),
            "[{storage:?}] reopened FTS must load from manifest without rebuild"
        );
        assert!(
            reopened.representation_bytes().fts < 128 * 1024,
            "[{storage:?}] reopened segmented FTS resident memory must stay bounded, got {} bytes",
            reopened.representation_bytes().fts
        );
        let hits2 = reopened
            .fts_search("fts_bounded_idx", "needleword", 10)
            .unwrap();
        assert_eq!(hits2.total_hits, 1, "[{storage:?}] FTS search after reopen");
        assert_eq!(hits2.rows[0].1.values()[0], Value::Int64(77));
        reopened.close().unwrap();
    }
}

#[test]
fn fts_manual_delta_cap_and_bounded_scan_fallback() {
    use rizzdb_txn::{LsmConfig, Maintenance};

    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(
            0x6200 + if storage == RowStorage::Column { 1 } else { 0 },
        ));
        let cfg = EngineConfig {
            row_storage: storage,
            maintenance: Maintenance::Manual,
            wal_preallocation: rizzdb_txn::WalPreallocation::Off,
            lsm: LsmConfig {
                memory_budget: 512 * 1024,
                ..LsmConfig::tiny()
            },
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::clone(&vfs), cfg).unwrap();
        let (t, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("ft_live_cap"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("title", DataType::Text, false),
                    col("body", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (_idx, _) = e
            .create_fulltext_index("ft_live_idx", t, vec![ColumnId::new(1), ColumnId::new(2)])
            .unwrap();

        // Commit batches of distinct terms plus a ubiquitous term across 240 rows under
        // Maintenance::Manual, then run `maintain_storage()` so frozen FTS deltas flush and merge
        // into manifest-registered `.seg` files (`ADR-0083`), keeping resident memory bounded with
        // zero size cap and zero table-scan fallback.
        let mut common_chunk = String::new();
        for _ in 0..30 {
            common_chunk.push_str("ubiquitous ");
        }
        for batch in 0..4i64 {
            let mut tx = e.begin();
            for j in 0..60i64 {
                let id = batch * 60 + j;
                let mut body = String::with_capacity(900);
                body.push_str(&common_chunk);
                for k in 0..35 {
                    use std::fmt::Write;
                    let _ = write!(&mut body, "u{id}z{k} ");
                }
                if id == 133 {
                    body.push_str("rarefinding");
                }
                tx.insert(
                    t,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::text(&format!("row{id}")),
                        Value::text(&body),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let before_maint = e.representation_bytes().fts;
        while e.maintain_storage() {}
        let after_maint = e.representation_bytes().fts;
        assert!(
            after_maint < before_maint / 2 && after_maint < 128 * 1024,
            "[{storage:?}] segmented FTS maintenance must flush frozen deltas to disk ({before_maint} -> {after_maint})"
        );

        let hits = e.fts_search("ft_live_idx", "rarefinding", 10).unwrap();
        assert_eq!(
            hits.total_hits, 1,
            "[{storage:?}] selective segmented FTS search"
        );
        assert_eq!(hits.rows[0].1.values()[0], Value::Int64(133));

        // High-volume term (`ubiquitous` across all 750 rows) answers directly from segments
        // without MemoryBudgetExceeded or table-scan fallback (`ADR-0083`).
        {
            let mut tx = e.begin();
            let mut dense = String::with_capacity(1800);
            for _ in 0..150 {
                dense.push_str("ubiquitous ");
            }
            for id in 240..750i64 {
                tx.insert(
                    t,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::text("h"),
                        Value::text(&dense),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        while e.maintain_storage() {}
        let ubiquitous_hits = e.fts_search("ft_live_idx", "ubiquitous", 10).unwrap();
        assert_eq!(
            ubiquitous_hits.total_hits, 750,
            "[{storage:?}] segmented FTS must answer high-volume term without MemoryBudgetExceeded"
        );
        assert_eq!(ubiquitous_hits.rows.len(), 10);
        e.close().unwrap();
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn unified_autocommit_ddl_retries_and_txn_truncate_table_roundtrips() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(64));
        let engine = Arc::new(Engine::create(vfs.clone(), config(storage)).unwrap());

        // 1. Concurrent autocommit DDL (`create_table` + `add_column`) across 4 threads must
        //    serialize cleanly via `run_autocommit_ddl` retries without leaking `WriteConflict`.
        let mut handles = Vec::new();
        for worker in 0..4usize {
            let eng = Arc::clone(&engine);
            handles.push(std::thread::spawn(move || {
                for j in 0..6usize {
                    let name = format!("conc_{worker}_{j}");
                    let (tid, _) = eng
                        .create_table(TableDefInput {
                            name: rizzdb_core::ObjectName::in_public(name),
                            columns: vec![
                                col("id", DataType::Int64, false),
                                col("v", DataType::Int64, false),
                            ],
                            primary_key: vec![ColumnId::ZERO],
                        })
                        .expect("concurrent autocommit create_table must succeed");
                    eng.add_column(tid, col("extra", DataType::Text, true), Value::Null)
                        .expect("concurrent autocommit add_column must succeed");
                }
            }));
        }
        for h in handles {
            h.join().expect("DDL worker thread");
        }
        {
            let ro = engine.begin_read_only();
            for worker in 0..4usize {
                for j in 0..6usize {
                    let tid = ro
                        .table(&rizzdb_core::ObjectName::in_public(format!(
                            "conc_{worker}_{j}"
                        )))
                        .unwrap();
                    assert_eq!(ro.table_def(tid).unwrap().columns.len(), 3);
                }
            }
        }

        // 2. Transactional `Txn::truncate_table` supports savepoint rollback, recreated unique +
        //    FTS indexes, post-truncate inserts, and clean reopen.
        let (items, _) = engine
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("items"),
                    columns: vec![
                        col("id", DataType::Int64, false),
                        col("sku", DataType::Text, false),
                        col("title", DataType::Text, false),
                    ],
                    primary_key: vec![ColumnId::ZERO],
                },
                None,
                TableConstraints::default(),
                vec![("items_sku_u".to_owned(), vec![ColumnId::new(1)])],
                false,
            )
            .unwrap()
            .unwrap();
        engine
            .create_fulltext_index("items_fts", items, vec![ColumnId::new(2)])
            .unwrap();
        {
            let mut tx = engine.begin();
            tx.insert(
                items,
                Row::new(vec![
                    Value::Int64(1),
                    Value::text("SKU-1"),
                    Value::text("nebula telescope"),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        // Savepoint rollback undoes `truncate_table` and preserves committed + buffered rows.
        {
            let mut tx = engine.begin();
            let sp = tx.savepoint();
            let new_tid = tx.truncate_table(items).unwrap();
            assert_ne!(new_tid, items);
            tx.rollback_to(sp);
            let ro_rows = tx.get_by_pk(items, &[Value::Int64(1)]).unwrap();
            assert!(
                ro_rows.is_some(),
                "[{storage:?}] rollback_to restores pre-truncate table"
            );
            tx.abort();
        }
        // Committed transactional `truncate_table` empties old rows and recreates unique + FTS.
        let new_items = {
            let mut tx = engine.begin();
            let tid = tx.truncate_table(items).unwrap();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(2),
                    Value::text("SKU-1"),
                    Value::text("pulsar camera"),
                ]),
            )
            .unwrap();
            // Unique index on truncated replacement rejects duplicate SKU immediately.
            let dup = tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(3),
                    Value::text("SKU-1"),
                    Value::text("duplicate"),
                ]),
            );
            assert!(
                matches!(dup, Err(Error::UniqueViolation { .. })),
                "[{storage:?}] truncated unique index must reject duplicate: {dup:?}"
            );
            tx.commit().unwrap();
            tid
        };
        assert_eq!(
            engine
                .fts_search("items_fts", "nebula", 10)
                .unwrap()
                .total_hits,
            0
        );
        assert_eq!(
            engine
                .fts_search("items_fts", "pulsar", 10)
                .unwrap()
                .total_hits,
            1
        );

        // 3. Close and reopen cleanly, verifying truncated table + indexes survive recovery.
        let owned = Arc::try_unwrap(engine).expect("sole engine owner");
        owned.close().unwrap();

        let reopened = Engine::open(vfs, config(storage)).unwrap();
        let ro = reopened.begin_read_only();
        let tid = ro
            .table(&rizzdb_core::ObjectName::in_public("items"))
            .unwrap();
        assert!(new_items.is_staged());
        assert!(!tid.is_staged());
        assert_ne!(tid, items);
        assert_eq!(new_items.remap_staged(items.get() + 1), Some(tid));
        assert!(ro.get_by_pk(tid, &[Value::Int64(1)]).unwrap().is_none());
        assert!(ro.get_by_pk(tid, &[Value::Int64(2)]).unwrap().is_some());
        drop(ro);
        assert_eq!(
            reopened
                .fts_search("items_fts", "pulsar", 10)
                .unwrap()
                .total_hits,
            1
        );
        reopened.close().unwrap();
    }
}

#[test]
fn prepared_fts_and_json_deltas_work_across_dml_and_run_in_prepare() {
    let vfs = Arc::new(SimVfs::new(42));
    let mut cfg = config(RowStorage::Lsm);
    cfg.lock_stats = true;
    let engine = Engine::create(vfs, cfg).unwrap();

    let (t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("articles"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("views", DataType::Int64, false),
                col("title", DataType::Text, false),
                col("body", DataType::Text, false),
                col("meta", DataType::Json, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    engine
        .create_fulltext_index("articles_fts", t, vec![ColumnId::new(2), ColumnId::new(3)])
        .unwrap();
    let (jbm_idx, _) = engine
        .create_json_bitmap_index("articles_jbm", t, ColumnId::new(4))
        .unwrap();

    // Build a ~48 KiB body + nested JSON document so tokenization/flattening cost is clearly
    // visible in `prepare` while publish stays light.
    let mut big_body = String::with_capacity(48 * 1024);
    for i in 0..3_000 {
        if i > 0 {
            big_body.push(' ');
        }
        big_body.push_str(if i == 1_500 {
            "quantumneedle"
        } else {
            "ordinaryword"
        });
    }
    let meta_v1 =
        Json::parse(r#"{"category":"physics","tags":["quantum","optics"],"score":95}"#).unwrap();

    // Clear prior DDL timings before measuring the large-document commit.
    let _ = engine.take_slow_commits();
    let _ = engine.take_anatomy_window();

    let mut tx = engine.begin();
    let r1 = tx
        .insert(
            t,
            Row::new(vec![
                Value::Int64(1),
                Value::Int64(0),
                Value::text("Introductory Paper"),
                Value::text(&big_body),
                Value::Json(meta_v1),
            ]),
        )
        .unwrap();
    tx.commit().unwrap();

    let slow = engine.take_slow_commits();
    assert!(
        slow.slowest.expect("recorded commit").prepare > Duration::ZERO,
        "prepare phase must run tokenization and JSON flattening outside the commit lock"
    );

    assert_eq!(
        engine
            .fts_search("articles_fts", "quantumneedle", 10)
            .unwrap()
            .total_hits,
        1
    );
    let ro = engine.begin_read_only();
    let jbm_hits = ro
        .json_bitmap_eval(
            jbm_idx,
            &[rizzdb_txn::JsonBitmapPred::Values {
                path: "category",
                values: &[Value::text("physics")],
            }],
        )
        .unwrap();
    assert_eq!(jbm_hits.len(), 1);
    drop(ro);

    // Patching an unindexed column (`views`) must preserve both FTS and JSON bitmap entries.
    let mut tx = engine.begin();
    tx.update_columns(t, r1, &[(ColumnId::new(1), Value::Int64(42))])
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        engine
            .fts_search("articles_fts", "quantumneedle", 10)
            .unwrap()
            .total_hits,
        1
    );

    // Patching indexed columns updates both FTS and JSON bitmap indexes cleanly.
    let meta_v2 = Json::parse(r#"{"category":"chemistry","score":88}"#).unwrap();
    let mut tx = engine.begin();
    tx.update_columns(
        t,
        r1,
        &[
            (ColumnId::new(3), Value::text("updated synthesis body")),
            (ColumnId::new(4), Value::Json(meta_v2)),
        ],
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        engine
            .fts_search("articles_fts", "quantumneedle", 10)
            .unwrap()
            .total_hits,
        0
    );
    assert_eq!(
        engine
            .fts_search("articles_fts", "synthesis", 10)
            .unwrap()
            .total_hits,
        1
    );
    let ro = engine.begin_read_only();
    assert_eq!(
        ro.json_bitmap_eval(
            jbm_idx,
            &[rizzdb_txn::JsonBitmapPred::Values {
                path: "category",
                values: &[Value::text("physics")],
            }],
        )
        .unwrap()
        .len(),
        0
    );
    assert_eq!(
        ro.json_bitmap_eval(
            jbm_idx,
            &[rizzdb_txn::JsonBitmapPred::Values {
                path: "category",
                values: &[Value::text("chemistry")],
            }],
        )
        .unwrap()
        .len(),
        1
    );
    drop(ro);

    // Deleting removes the row from both FTS and JSON bitmap indexes.
    let mut tx = engine.begin();
    tx.delete(t, r1).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        engine
            .fts_search("articles_fts", "synthesis", 10)
            .unwrap()
            .total_hits,
        0
    );
    let ro = engine.begin_read_only();
    assert_eq!(
        ro.json_bitmap_eval(
            jbm_idx,
            &[rizzdb_txn::JsonBitmapPred::Values {
                path: "category",
                values: &[Value::text("chemistry")],
            }],
        )
        .unwrap()
        .len(),
        0
    );
    drop(ro);

    engine.close().unwrap();
}

#[test]
fn staged_ddl_truncates_future_views_schemas_and_sequences() {
    let vfs = Arc::new(SimVfs::new(7741));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // Base table so snapshots start at CatalogVersion(1).
    let base_schema = TableDefInput {
        name: rizzdb_core::ObjectName::in_public("base_t"),
        columns: vec![ColumnDef {
            name: "id".into(),
            data_type: DataType::Int64,
            nullable: false,
        }],
        primary_key: vec![ColumnId::new(0)],
    };
    engine.create_table(base_schema).unwrap();

    // T1 starts before T2 commits a view, schema, and sequence.
    let mut t1 = engine.begin();

    // T2 commits a new schema, view, and sequence after T1's snapshot.
    {
        let mut t2 = engine.begin();
        t2.create_schema("future_schema", false).unwrap();
        t2.create_view(
            rizzdb_core::ViewDef {
                name: rizzdb_core::ObjectName::in_public("future_view"),
                sql: "SELECT id FROM base_t".into(),
                columns: vec![("id".into(), DataType::Int64)],
                deps: vec![],
            },
            false,
        )
        .unwrap();
        t2.create_sequence(
            rizzdb_core::SequenceDef::new_default(
                rizzdb_core::ObjectName::in_public("future_seq"),
                DataType::Int64,
                None,
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        t2.commit().unwrap();
    }

    // Trigger T1's `ensure_staged_ddl` AFTER T2 committed. T1's staged catalog MUST truncate
    // T2's newer view/schema/sequence entries so T1 never sees T2's objects AND T1's own staged
    // objects remain visible inside T1.
    t1.create_schema("own_schema", false).unwrap();
    t1.create_view(
        rizzdb_core::ViewDef {
            name: rizzdb_core::ObjectName::in_public("own_view"),
            sql: "SELECT id FROM base_t".into(),
            columns: vec![("id".into(), DataType::Int64)],
            deps: vec![],
        },
        false,
    )
    .unwrap();
    t1.create_sequence(
        rizzdb_core::SequenceDef::new_default(
            rizzdb_core::ObjectName::in_public("own_seq"),
            DataType::Int64,
            None,
            None,
        )
        .unwrap(),
        false,
    )
    .unwrap();

    // T2's post-snapshot objects must NOT leak into T1.
    assert!(
        !t1.schema_exists("future_schema"),
        "future schema leaked into T1 staged DDL"
    );
    assert!(
        t1.view(&rizzdb_core::ObjectName::in_public("future_view"))
            .is_none(),
        "future view leaked into T1 staged DDL"
    );
    assert!(
        t1.sequence_def(&rizzdb_core::ObjectName::in_public("future_seq"))
            .is_none(),
        "future sequence leaked into T1 staged DDL"
    );

    // T1's own staged objects MUST remain visible (not shadowed by out-of-order versions).
    assert!(
        t1.schema_exists("own_schema"),
        "T1's own staged schema vanished"
    );
    assert!(
        t1.view(&rizzdb_core::ObjectName::in_public("own_view"))
            .is_some(),
        "T1's own staged view vanished"
    );
    assert!(
        t1.sequence_def(&rizzdb_core::ObjectName::in_public("own_seq"))
            .is_some(),
        "T1's own staged sequence vanished"
    );

    drop(t1);
    engine.close().unwrap();
}

#[test]
fn staged_unique_index_enforces_txn_spill_budget_and_cancellation() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(0x57A6_E001));
        let mut cfg = config(storage);
        // Tight TxnSpill share (2 KiB) inside a 1 MiB engine so staging a unique index over a
        // table with ~200 rows trips MemoryClass::TxnSpill and releases 100% on error/rollback.
        cfg.memory_shares =
            Some(rizzdb_core::MemoryShares::from_budget(1 << 20).with_txn_spill(2 * 1024));
        let engine = Engine::create(vfs, cfg).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("u_items"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("code", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut tx = engine.begin();
            for id in 0..200i64 {
                tx.insert(
                    t,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::text(&format!("code-{id:04}-{}", "x".repeat(40))),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        // 1. Tight TxnSpill budget rejects staged unique index with MemoryBudgetExceeded and zero leak.
        {
            let mut tx = engine.begin();
            let err = tx
                .create_index_def(
                    "u_code",
                    t,
                    rizzdb_core::IndexKind::ordered_plain(
                        vec![ColumnId::new(1)],
                        vec![false],
                        true,
                    ),
                    false,
                )
                .unwrap_err();
            assert!(
                matches!(err, Error::MemoryBudgetExceeded { .. }),
                "[{storage:?}] expected MemoryBudgetExceeded on tight TxnSpill, got {err:?}"
            );
            drop(tx);
        }
        assert_eq!(
            engine
                .memory_manager()
                .used(rizzdb_core::MemoryClass::TxnSpill),
            0,
            "[{storage:?}] TxnSpill leaked after rejected staged CREATE UNIQUE INDEX"
        );

        // 2. Cooperative cancellation interrupts staged CREATE UNIQUE INDEX scan cleanly.
        struct AlwaysCancelled;
        impl rizzdb_core::ctx::Resources for AlwaysCancelled {
            fn check_cancel(&self) -> rizzdb_core::Result<()> {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            }
            fn reserve(&self, _bytes: usize) -> rizzdb_core::Result<()> {
                Ok(())
            }
            fn release(&self, _bytes: usize) {}
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &rizzdb_core::TimeZone {
                &rizzdb_core::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(
                &self,
                _id: rizzdb_core::EnumTypeId,
            ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                rizzdb_core::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }
        {
            let mut tx = engine.begin();
            let _stmt = tx.enter_statement(rizzdb_core::ctx::SharedResources::new(Arc::new(
                AlwaysCancelled,
            )));
            let err = tx
                .create_index_def(
                    "u_code_cancel",
                    t,
                    rizzdb_core::IndexKind::ordered_plain(
                        vec![ColumnId::new(1)],
                        vec![false],
                        true,
                    ),
                    false,
                )
                .unwrap_err();
            assert!(
                matches!(err, Error::QueryCancelled { .. }),
                "[{storage:?}] expected QueryCancelled on cancelled staged CREATE UNIQUE INDEX, got {err:?}"
            );
            drop(_stmt);
            drop(tx);
        }
        assert_eq!(
            engine
                .memory_manager()
                .used(rizzdb_core::MemoryClass::TxnSpill),
            0,
            "[{storage:?}] TxnSpill leaked after cancelled staged CREATE UNIQUE INDEX"
        );
        engine.close().unwrap();
    }
}

#[test]
fn concurrent_add_check_and_validate_constraint_fence_dml_both_directions() {
    use rizzdb_core::CheckConstraint;

    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(71));
        let engine = Engine::create(vfs, config(storage)).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("items"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("x", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut seed = engine.begin();
            seed.insert(t, Row::new(vec![Value::Int64(1), Value::Int64(10)]))
                .unwrap();
            seed.commit().unwrap();
        }

        let gt_zero = || rizzdb_core::CatalogExpr::Cmp {
            op: rizzdb_core::ast::CmpOp::Gt,
            lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::new(1))),
            rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(0))),
        };
        let lt_hundred = || rizzdb_core::CatalogExpr::Cmp {
            op: rizzdb_core::ast::CmpOp::Lt,
            lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::new(1))),
            rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(100))),
        };

        // 1A: DML begins before validated ADD CHECK; DDL commits first -> DML must abort with SchemaChanged.
        {
            let mut dml = engine.begin();
            dml.insert(t, Row::new(vec![Value::Int64(2), Value::Int64(-5)]))
                .unwrap();

            let mut ddl = engine.begin();
            ddl.add_check_constraint(
                t,
                CheckConstraint {
                    name: Some("x_pos".to_owned()),
                    expr: gt_zero(),
                    validated: true,
                },
            )
            .unwrap();
            ddl.commit().unwrap();

            assert_eq!(
                dml.commit().unwrap_err(),
                Error::SchemaChanged { table: t },
                "[{storage:?}] DML predating validated ADD CHECK must abort"
            );
        }

        // 1B: Reverse order — DML commits first, concurrent validated ADD CHECK must abort with WriteConflict.
        {
            let mut dml = engine.begin();
            let mut ddl = engine.begin();
            ddl.add_check_constraint(
                t,
                CheckConstraint {
                    name: Some("x_small".to_owned()),
                    expr: lt_hundred(),
                    validated: true,
                },
            )
            .unwrap();

            dml.insert(t, Row::new(vec![Value::Int64(3), Value::Int64(500)]))
                .unwrap();
            dml.commit().unwrap();

            assert!(
                matches!(ddl.commit(), Err(Error::WriteConflict { table, .. }) if table == t),
                "[{storage:?}] validated ADD CHECK racing committed DML must abort with WriteConflict"
            );
        }

        // 1C: ADD CHECK NOT VALID commits first -> concurrent DML predating it must abort with SchemaChanged.
        {
            let mut dml = engine.begin();
            dml.insert(t, Row::new(vec![Value::Int64(4), Value::Int64(-99)]))
                .unwrap();

            let mut ddl = engine.begin();
            ddl.add_check_constraint(
                t,
                CheckConstraint {
                    name: Some("x_not_valid".to_owned()),
                    expr: gt_zero(),
                    validated: false,
                },
            )
            .unwrap();
            ddl.commit().unwrap();

            assert_eq!(
                dml.commit().unwrap_err(),
                Error::SchemaChanged { table: t },
                "[{storage:?}] DML predating ADD CHECK NOT VALID must abort"
            );
        }

        // 1D: VALIDATE CONSTRAINT racing DML in both commit orders.
        {
            // Order 1: VALIDATE commits first -> DML aborts with SchemaChanged.
            let mut dml = engine.begin();
            dml.insert(t, Row::new(vec![Value::Int64(5), Value::Int64(-1)]))
                .unwrap();
            let mut ddl = engine.begin();
            ddl.validate_constraint(t, "x_not_valid").unwrap();
            ddl.commit().unwrap();
            assert_eq!(
                dml.commit().unwrap_err(),
                Error::SchemaChanged { table: t },
                "[{storage:?}] DML predating VALIDATE CONSTRAINT must abort"
            );
        }
        {
            // Add another NOT VALID check, then test Order 2: DML commits first -> VALIDATE aborts.
            let mut add = engine.begin();
            add.add_check_constraint(
                t,
                CheckConstraint {
                    name: Some("x_nv2".to_owned()),
                    expr: gt_zero(),
                    validated: false,
                },
            )
            .unwrap();
            add.commit().unwrap();

            let mut dml = engine.begin();
            let mut ddl = engine.begin();
            ddl.validate_constraint(t, "x_nv2").unwrap();

            dml.insert(t, Row::new(vec![Value::Int64(6), Value::Int64(42)]))
                .unwrap();
            dml.commit().unwrap();

            assert!(
                matches!(ddl.commit(), Err(Error::WriteConflict { table, .. }) if table == t),
                "[{storage:?}] VALIDATE CONSTRAINT racing committed DML must abort with WriteConflict"
            );
        }

        engine.close().unwrap();
    }
}

#[test]
fn concurrent_add_fk_validate_fk_and_parent_truncate_fence_dml_both_directions() {
    use rizzdb_core::{CheckConstraint, ForeignKeyAction, ForeignKeyConstraint};

    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(72));
        let mut cfg = config(storage);
        cfg.write_set_spill_bytes = 256;
        let engine = Engine::create(vfs, cfg).unwrap();

        let (parent, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("parent"),
                columns: vec![col("id", DataType::Int64, false)],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let (child, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("child"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("pid", DataType::Int64, true),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();

        let (p1, p2) = {
            let mut seed = engine.begin();
            let p1 = seed
                .insert(parent, Row::new(vec![Value::Int64(1)]))
                .unwrap();
            let p2 = seed
                .insert(parent, Row::new(vec![Value::Int64(2)]))
                .unwrap();
            seed.insert(child, Row::new(vec![Value::Int64(10), Value::Int64(1)]))
                .unwrap();
            seed.commit().unwrap();
            (p1, p2)
        };

        let make_fk = |name: &str, validated: bool| ForeignKeyConstraint {
            name: Some(name.to_owned()),
            columns: vec![ColumnId::new(1)],
            parent_table: parent,
            parent_columns: vec![ColumnId::ZERO],
            on_delete: ForeignKeyAction::Restrict,
            on_update: ForeignKeyAction::Restrict,
            validated,
        };

        // 1. Validated ADD FOREIGN KEY fences BOTH child INSERT and parent DELETE (delete-only!).
        {
            let mut child_ins = engine.begin();
            child_ins
                .insert(child, Row::new(vec![Value::Int64(11), Value::Int64(999)]))
                .unwrap();
            let mut parent_del = engine.begin();
            parent_del.delete(parent, p1).unwrap();

            let mut ddl = engine.begin();
            ddl.add_foreign_key_constraint(child, make_fk("fk_1", true))
                .unwrap();
            ddl.commit().unwrap();

            assert_eq!(
                child_ins.commit().unwrap_err(),
                Error::SchemaChanged { table: child },
                "[{storage:?}] child INSERT predating ADD FK must abort"
            );
            assert_eq!(
                parent_del.commit().unwrap_err(),
                Error::SchemaChanged { table: parent },
                "[{storage:?}] parent DELETE predating ADD FK must abort"
            );
        }

        // 2. Reverse order: parent DELETE commits first -> concurrent validated ADD FK aborts with WriteConflict.
        {
            let mut parent_del = engine.begin();
            let mut ddl = engine.begin();
            ddl.add_foreign_key_constraint(child, make_fk("fk_2", true))
                .unwrap();

            parent_del.delete(parent, p2).unwrap();
            parent_del.commit().unwrap();

            assert!(
                matches!(ddl.commit(), Err(Error::WriteConflict { table, .. }) if table == parent),
                "[{storage:?}] validated ADD FK racing committed parent DELETE must abort"
            );
        }

        // 3. ADD FOREIGN KEY NOT VALID fences parent DELETE & child INSERT; then VALIDATE CONSTRAINT
        //    fences both in both commit orders (including parent DELETE!).
        {
            let mut parent_del = engine.begin();
            parent_del.delete(parent, p1).unwrap();

            let mut add_nv = engine.begin();
            add_nv
                .add_foreign_key_constraint(child, make_fk("fk_nv", false))
                .unwrap();
            add_nv.commit().unwrap();

            assert_eq!(
                parent_del.commit().unwrap_err(),
                Error::SchemaChanged { table: parent },
                "[{storage:?}] parent DELETE predating ADD FK NOT VALID must abort"
            );
        }
        {
            // VALIDATE CONSTRAINT commits first -> parent DELETE aborts with SchemaChanged.
            let mut parent_del = engine.begin();
            parent_del.delete(parent, p1).unwrap();
            let mut val = engine.begin();
            val.validate_constraint(child, "fk_nv").unwrap();
            val.commit().unwrap();
            assert_eq!(
                parent_del.commit().unwrap_err(),
                Error::SchemaChanged { table: parent },
                "[{storage:?}] parent DELETE predating VALIDATE FK must abort"
            );
        }
        {
            // Add another NOT VALID FK, then commit parent INSERT before VALIDATE -> VALIDATE aborts.
            let mut add_nv2 = engine.begin();
            add_nv2
                .add_foreign_key_constraint(child, make_fk("fk_nv2", false))
                .unwrap();
            add_nv2.commit().unwrap();

            let mut parent_ins = engine.begin();
            let mut val = engine.begin();
            val.validate_constraint(child, "fk_nv2").unwrap();

            parent_ins
                .insert(parent, Row::new(vec![Value::Int64(3)]))
                .unwrap();
            parent_ins.commit().unwrap();

            assert!(
                matches!(val.commit(), Err(Error::WriteConflict { table, .. }) if table == parent),
                "[{storage:?}] VALIDATE FK racing committed parent mutation must abort"
            );
        }

        // 4. CREATE TABLE child2 REFERENCES parent fences concurrent parent DELETE.
        {
            let mut parent_del = engine.begin();
            parent_del.delete(parent, p1).unwrap();

            let mut c2 = engine.begin();
            c2.create_table_with_unique_indexes(
                TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("child2"),
                    columns: vec![
                        col("id", DataType::Int64, false),
                        col("pid", DataType::Int64, true),
                    ],
                    primary_key: vec![ColumnId::ZERO],
                },
                None,
                TableConstraints {
                    foreign_keys: vec![make_fk("child2_fk", true)],
                    ..TableConstraints::default()
                },
                vec![],
                false,
            )
            .unwrap();
            c2.commit().unwrap();

            assert_eq!(
                parent_del.commit().unwrap_err(),
                Error::SchemaChanged { table: parent },
                "[{storage:?}] parent DELETE predating CREATE TABLE ... REFERENCES parent must abort"
            );
        }

        // 5. Concurrent TRUNCATE / DROP TABLE on a separate parent2 racing child INSERT `key_refs`
        //    in BOTH commit orders.
        let (p_trunc, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("p_trunc"),
                columns: vec![col("id", DataType::Int64, false)],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let (c_trunc, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("c_trunc"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("pid", DataType::Int64, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        {
            let mut s = engine.begin();
            s.insert(p_trunc, Row::new(vec![Value::Int64(100)]))
                .unwrap();
            s.commit().unwrap();
        }
        // Order A: child INSERT asserts parent key exists (`key_refs`), then TRUNCATE commits first ->
        // child commit MUST abort with UnknownTable (parent dropped).
        {
            let mut child_tx = engine.begin();
            assert!(
                child_tx
                    .assert_pk_exists(p_trunc, &[Value::Int64(100)])
                    .unwrap()
            );
            child_tx
                .insert(c_trunc, Row::new(vec![Value::Int64(1), Value::Int64(100)]))
                .unwrap();

            let mut trunc_tx = engine.begin();
            trunc_tx.truncate_table(p_trunc).unwrap();
            trunc_tx.commit().unwrap();

            assert!(
                matches!(child_tx.commit(), Err(Error::UnknownTable { table }) if table == p_trunc),
                "[{storage:?}] child INSERT with key_ref on truncated parent must abort"
            );
        }
        // Order B: TRUNCATE begins before child INSERT commits `key_refs`; child commits first ->
        // TRUNCATE MUST abort with WriteConflict via `any_index_referenced_after`.
        let p_trunc2 = engine
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("p_trunc"))
            .unwrap();
        {
            let mut s = engine.begin();
            s.insert(p_trunc2, Row::new(vec![Value::Int64(200)]))
                .unwrap();
            s.commit().unwrap();
        }
        {
            let mut trunc_tx = engine.begin();
            trunc_tx.truncate_table(p_trunc2).unwrap();

            let mut child_tx = engine.begin();
            assert!(
                child_tx
                    .assert_pk_exists(p_trunc2, &[Value::Int64(200)])
                    .unwrap()
            );
            child_tx
                .insert(c_trunc, Row::new(vec![Value::Int64(2), Value::Int64(200)]))
                .unwrap();
            child_tx.commit().unwrap();

            assert!(
                matches!(trunc_tx.commit(), Err(Error::WriteConflict { table, .. }) if table == p_trunc2),
                "[{storage:?}] TRUNCATE racing committed child key_ref must abort with WriteConflict"
            );
        }

        // 6. Chunked/spilled DML commit (write_set_spill_bytes = 256) racing ADD CHECK must also abort.
        {
            let mut big_dml = engine.begin();
            for k in 100..140i64 {
                big_dml
                    .insert(child, Row::new(vec![Value::Int64(k), Value::Int64(1)]))
                    .unwrap();
            }

            let mut ddl = engine.begin();
            ddl.add_check_constraint(
                child,
                CheckConstraint {
                    name: Some("child_id_pos".to_owned()),
                    expr: rizzdb_core::CatalogExpr::Cmp {
                        op: rizzdb_core::ast::CmpOp::Gt,
                        lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::ZERO)),
                        rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(0))),
                    },
                    validated: true,
                },
            )
            .unwrap();
            ddl.commit().unwrap();

            assert_eq!(
                big_dml.commit().unwrap_err(),
                Error::SchemaChanged { table: child },
                "[{storage:?}] chunked/spilled DML predating ADD CHECK must abort"
            );
        }

        engine.close().unwrap();
    }
}

#[test]
fn staged_table_disjoint_id_never_aliases_concurrent_committed_table_or_row_locks() {
    use rizzdb_core::{LockMode, LockOutcome, LockWait, TableId};

    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(73));
        let engine = Engine::create(vfs.clone(), config(storage)).unwrap();

        // Create an initial committed table so `base_table_count == 1`.
        let (t0, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("base_tbl"),
                columns: vec![col("id", DataType::Int64, false)],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        assert_eq!(t0, TableId::new(0));

        // Session A begins at `base_table_count == 1` and stages a private table.
        let mut tx_a = engine.begin();
        let staged_t = tx_a
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("staged_a"),
                    columns: vec![
                        col("id", DataType::Int64, false),
                        col("val", DataType::Text, false),
                    ],
                    primary_key: vec![ColumnId::ZERO],
                },
                None,
                TableConstraints::default(),
                vec![],
                false,
            )
            .unwrap()
            .unwrap();
        assert!(
            staged_t.is_staged(),
            "[{storage:?}] staged table must carry STAGED_ID_BIT"
        );
        let r_staged = tx_a
            .insert(
                staged_t,
                Row::new(vec![Value::Int64(1), Value::text("private")]),
            )
            .unwrap();

        // Session B concurrently creates & commits table `t_b` claiming committed `TableId(1)`
        // (the exact slot `base_table_count` that used to collide with `staged_t`).
        let (t_b, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("committed_b"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("val", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        assert_eq!(t_b, TableId::new(1));
        assert_ne!(staged_t, t_b);
        let r_b = {
            let mut tx_b = engine.begin();
            let rid = tx_b
                .insert(
                    t_b,
                    Row::new(vec![Value::Int64(1), Value::text("committed")]),
                )
                .unwrap();
            tx_b.commit().unwrap();
            rid
        };
        assert_eq!(r_staged, r_b, "both rows share RowId(0) on their tables");

        // Session C holds an Exclusive row lock on committed `t_b` row 0.
        let tx_c = engine.begin();
        assert_eq!(
            tx_c.lock_row(t_b, r_b, LockMode::Exclusive, LockWait::NoWait)
                .unwrap(),
            LockOutcome::Acquired
        );

        // Session A locks, reads, updates, and savepoints its staged table row 0 — MUST NOT
        // panic in `Txn::guarded`, MUST NOT skip or block on Session C's lock on `t_b`.
        assert_eq!(
            tx_a.lock_row(
                staged_t,
                r_staged,
                LockMode::Exclusive,
                LockWait::SkipLocked
            )
            .unwrap(),
            LockOutcome::Acquired
        );
        assert_eq!(
            tx_a.lock_row(staged_t, r_staged, LockMode::Exclusive, LockWait::NoWait)
                .unwrap(),
            LockOutcome::Acquired
        );
        assert_eq!(
            tx_a.lock_row(staged_t, r_staged, LockMode::Shared, LockWait::Wait)
                .unwrap(),
            LockOutcome::Acquired
        );
        let sp = tx_a.savepoint();
        tx_a.update(
            staged_t,
            r_staged,
            Row::new(vec![Value::Int64(1), Value::text("updated")]),
        )
        .unwrap();
        tx_a.rollback_to(sp);
        assert_eq!(
            tx_a.get_by_pk(staged_t, &[Value::Int64(1)])
                .unwrap()
                .unwrap()
                .1,
            Row::new(vec![Value::Int64(1), Value::text("private")])
        );

        // Session A's commit cleanly rejects via FCW (catalog changed) without poisoning.
        assert!(
            matches!(tx_a.commit(), Err(Error::WriteConflict { .. })),
            "[{storage:?}] concurrent staged CREATE TABLE must fail cleanly with WriteConflict"
        );
        tx_c.abort();
        assert!(!engine.poisoned());

        // Non-conflicting staged CREATE TABLE + lock_row + COMMIT remaps cleanly and survives reopen.
        {
            let mut tx_ok = engine.begin();
            let st_ok = tx_ok
                .create_table_with_unique_indexes(
                    TableDefInput {
                        name: rizzdb_core::ObjectName::in_public("staged_ok"),
                        columns: vec![
                            col("id", DataType::Int64, false),
                            col("val", DataType::Text, false),
                        ],
                        primary_key: vec![ColumnId::ZERO],
                    },
                    None,
                    TableConstraints::default(),
                    vec![],
                    false,
                )
                .unwrap()
                .unwrap();
            assert!(st_ok.is_staged());
            let r_ok = tx_ok
                .insert(st_ok, Row::new(vec![Value::Int64(7), Value::text("ok")]))
                .unwrap();
            assert_eq!(
                tx_ok
                    .lock_row(st_ok, r_ok, LockMode::Exclusive, LockWait::NoWait)
                    .unwrap(),
                LockOutcome::Acquired
            );
            tx_ok.commit().unwrap();
        }
        let ok_tid = engine
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("staged_ok"))
            .unwrap();
        assert!(!ok_tid.is_staged());
        assert_eq!(ok_tid, TableId::new(2));

        engine.close().unwrap();
        let reopened = Engine::open(vfs, config(storage)).unwrap();
        let ro = reopened.begin_read_only();
        assert_eq!(
            ro.table(&rizzdb_core::ObjectName::in_public("staged_ok"))
                .unwrap(),
            ok_tid
        );
        assert_eq!(
            ro.get_by_pk(ok_tid, &[Value::Int64(7)]).unwrap().unwrap().1,
            Row::new(vec![Value::Int64(7), Value::text("ok")])
        );
        drop(ro);
        reopened.close().unwrap();
    }
}

#[test]
fn staged_view_deps_key_ref_overflow_validate_rename_and_derived_index_isolation() {
    use rizzdb_core::{ForeignKeyAction, ForeignKeyConstraint, TableId, ViewDef, ViewDep};

    let vfs = Arc::new(SimVfs::new(74));
    let mut cfg = config(RowStorage::Lsm);
    cfg.lsm.memory_budget = 512 * 1024;
    let engine = Engine::create(vfs.clone(), cfg.clone()).unwrap();

    // 1. Transactional CREATE TABLE + CREATE VIEW must remap ViewDep::Table to committed TableId
    //    (and TRUNCATE must keep remapping it cleanly without leaving STAGED_ID_BIT in WAL/catalog).
    let (base_t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("base_existing"),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    {
        let mut tx = engine.begin();
        let st = tx
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("v_src"),
                    columns: vec![
                        col("id", DataType::Int64, false),
                        col("v", DataType::Int64, false),
                    ],
                    primary_key: vec![ColumnId::ZERO],
                },
                None,
                TableConstraints::default(),
                vec![],
                false,
            )
            .unwrap()
            .unwrap();
        assert!(st.is_staged());
        tx.create_view(
            ViewDef {
                name: rizzdb_core::ObjectName::in_public("vw_src"),
                sql: "SELECT id, v FROM v_src".to_owned(),
                columns: vec![
                    ("id".to_owned(), DataType::Int64),
                    ("v".to_owned(), DataType::Int64),
                ],
                deps: vec![
                    ViewDep::Table {
                        table_id: st,
                        column_id: Some(ColumnId::ZERO),
                    },
                    ViewDep::Table {
                        table_id: st,
                        column_id: Some(ColumnId::new(1)),
                    },
                ],
            },
            false,
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let committed_v_src = engine
        .begin_read_only()
        .table(&rizzdb_core::ObjectName::in_public("v_src"))
        .unwrap();
    assert!(!committed_v_src.is_staged());
    {
        let ro = engine.begin_read_only();
        let vw = ro
            .view(&rizzdb_core::ObjectName::in_public("vw_src"))
            .unwrap();
        assert!(
            vw.deps.iter().all(|d| matches!(
                d,
                ViewDep::Table { table_id, .. } if *table_id == committed_v_src && !table_id.is_staged()
            )),
            "committed view deps must carry remapped committed TableId: {:?}",
            vw.deps
        );
    }
    // Truncating v_src must also remap the updated view's ViewDep::Table to the new committed ID.
    let (trunc_v_src, _, _) = engine.truncate_table(committed_v_src).unwrap();
    assert!(!trunc_v_src.is_staged());
    assert_ne!(trunc_v_src, committed_v_src);
    {
        let ro = engine.begin_read_only();
        let vw = ro
            .view(&rizzdb_core::ObjectName::in_public("vw_src"))
            .unwrap();
        assert!(
            vw.deps.iter().all(|d| matches!(
                d,
                ViewDep::Table { table_id, .. } if *table_id == trunc_v_src && !table_id.is_staged()
            )),
            "post-truncate view deps must carry new committed TableId: {:?}",
            vw.deps
        );
    }

    // 2. Staged table assert_pk_exists inside a rolled-back savepoint must never leave staged
    //    entries in key_refs / key_ref_overflow that panic CommittedTableId on commit.
    {
        let mut tx = engine.begin();
        tx.insert(base_t, Row::new(vec![Value::Int64(1)])).unwrap();
        let sp = tx.savepoint();
        let st_p = tx
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("tmp_p"),
                    columns: vec![col("id", DataType::Int64, false)],
                    primary_key: vec![ColumnId::ZERO],
                },
                None,
                TableConstraints::default(),
                vec![],
                false,
            )
            .unwrap()
            .unwrap();
        for k in 0..32i64 {
            tx.insert(st_p, Row::new(vec![Value::Int64(k)])).unwrap();
            assert!(tx.assert_pk_exists(st_p, &[Value::Int64(k)]).unwrap());
        }
        tx.rollback_to(sp);
        // Must commit cleanly without panicking in CommittedTableId::assert_committed.
        tx.commit().unwrap();
    }

    // 3. VALIDATE CONSTRAINT followed by RENAME CONSTRAINT in the same txn must still conflict
    //    with a concurrent parent DELETE committed after read_ts.
    let (p_ren, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("p_ren"),
            columns: vec![col("id", DataType::Int64, false)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (c_ren, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("c_ren"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("pid", DataType::Int64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let p_row = {
        let mut seed = engine.begin();
        let r = seed.insert(p_ren, Row::new(vec![Value::Int64(1)])).unwrap();
        seed.insert(c_ren, Row::new(vec![Value::Int64(10), Value::Int64(1)]))
            .unwrap();
        seed.commit().unwrap();
        r
    };
    {
        let mut ddl = engine.begin();
        ddl.add_foreign_key_constraint(
            c_ren,
            ForeignKeyConstraint {
                name: Some("fk_old".to_owned()),
                columns: vec![ColumnId::new(1)],
                parent_table: p_ren,
                parent_columns: vec![ColumnId::ZERO],
                on_delete: ForeignKeyAction::Restrict,
                on_update: ForeignKeyAction::Restrict,
                validated: false,
            },
        )
        .unwrap();
        ddl.validate_constraint(c_ren, "fk_old").unwrap();
        ddl.rename_constraint(c_ren, "fk_old", "fk_new").unwrap();

        let mut del = engine.begin();
        del.delete(p_ren, p_row).unwrap();
        del.commit().unwrap();

        assert!(
            matches!(ddl.commit(), Err(Error::WriteConflict { table, .. }) if table == p_ren),
            "VALIDATE + RENAME CONSTRAINT in same txn must still abort on concurrent parent DELETE"
        );
    }

    // 4. Staged CREATE TABLE + INSERT racing a concurrent committed CREATE TABLE with a derived
    //    bitmap index at the same speculative TableId must return WriteConflict (FCW 1), NOT
    //    SchemaChanged from prepare_derived_indexes aliasing the concurrent table.
    {
        let mut tx_a = engine.begin();
        let st_a = tx_a
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("staged_alias_a"),
                    columns: vec![col("id", DataType::Int64, false)],
                    primary_key: vec![ColumnId::ZERO],
                },
                None,
                TableConstraints::default(),
                vec![],
                false,
            )
            .unwrap()
            .unwrap();
        tx_a.insert(st_a, Row::new(vec![Value::Int64(1)])).unwrap();

        // Concurrently commit table `b` with an extra column + bitmap index on column 1.
        let (t_b, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("committed_alias_b"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("tag", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        engine
            .create_index("committed_alias_b_tag_bmp", t_b, ColumnId::new(1))
            .unwrap();
        assert_eq!(st_a.remap_staged(t_b.get()), Some(t_b));

        // Must reach FCW 1 and return WriteConflict (NOT SchemaChanged { table: t_b }).
        assert!(
            matches!(tx_a.commit(), Err(Error::WriteConflict { .. })),
            "staged CREATE TABLE + INSERT racing concurrent table with derived index must fail with WriteConflict"
        );
    }

    // Reopen to verify WAL replay & persisted view deps have zero staged IDs.
    let _ = TableId::ZERO;
    engine.close().unwrap();
    let reopened = Engine::open(vfs, cfg).unwrap();
    let ro = reopened.begin_read_only();
    let vw = ro
        .view(&rizzdb_core::ObjectName::in_public("vw_src"))
        .unwrap();
    assert!(vw.deps.iter().all(|d| matches!(
        d,
        ViewDep::Table { table_id, .. } if *table_id == trunc_v_src && !table_id.is_staged()
    )));
    drop(ro);
    reopened.close().unwrap();
}
