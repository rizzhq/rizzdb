//! Shuttle deterministic concurrency & crash-recovery tests directly over `EngineInner` +
//! `SimVfs` (ADR-0011).
//!
//! Unlike `loom` models (which exhaustively explore extracted atomic/lock protocols under weak
//! memory orderings), these tests run the full production engine (`CommitPipeline`,
//! `ConflictTable`, `SnapshotRegistry`, `LsmAuthority`, `Wal`, `Checkpointer`, `SimVfs`) under
//! Shuttle's deterministic PCT scheduler with zero artificial test hooks or sleeps.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_sync::sync::check_pct;
use shuttle::thread;

use crate::{
    BackupOptions, BulkLoadMode, BulkLoadPath, Engine, EngineConfig, EngineInner, LsmConfig,
    Maintenance, RowStorage,
};

fn kv_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn kv_row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn lsm_config(lsm: LsmConfig) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        durable: DurableConfig {
            segment_size: 4096,
            ..DurableConfig::default()
        },
        lsm,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn scan_kv(e: &EngineInner, t: TableId) -> BTreeMap<i64, i64> {
    let r = e.begin_read_only();
    scan_tx(&r, t)
}

fn scan_tx(tx: &crate::Txn<'_>, t: TableId) -> BTreeMap<i64, i64> {
    let rows = tx.scan(t).unwrap();
    let mut map = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for (row_id, row) in rows {
        assert!(
            ids.insert(row_id),
            "duplicate RowId {row_id:?} in table {t}"
        );
        let Value::Int64(k) = row.values()[0] else {
            panic!("expected Int64 key");
        };
        let Value::Int64(v) = row.values()[1] else {
            panic!("expected Int64 val");
        };
        assert!(
            map.insert(k, v).is_none(),
            "duplicate primary key {k} in table {t}"
        );
    }
    map
}

/// 1. MVCC First-Committer-Wins + Two-Horizon GC + Crash Recovery (ADR-0005, ADR-0017, ADR-0023).
#[test]
fn shuttle_mvcc_fcw_two_horizons_and_crash() {
    check_pct("mvcc_fcw_two_horizons_and_crash", 3, 150, || {
        let cfg = lsm_config(LsmConfig::default());
        let vfs = SimVfs::new(11);
        let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
        let (t, _) = engine.create_table(kv_table("t")).unwrap();

        {
            let mut tx = engine.begin();
            tx.insert(t, kv_row(0, 1)).unwrap();
            tx.commit().unwrap();
        }

        let e1 = Arc::clone(&engine);
        let h1 = thread::spawn(move || {
            let mut tx = e1.begin();
            let _ = tx.scan(t).unwrap();
            if tx.insert(t, kv_row(1, 100)).is_err() {
                return false;
            }
            match tx.commit() {
                Ok(Some(_)) => true,
                Err(Error::WriteConflict { .. }) => false,
                other => panic!("unexpected commit outcome for writer 1: {other:?}"),
            }
        });

        let e2 = Arc::clone(&engine);
        let h2 = thread::spawn(move || {
            let mut tx = e2.begin();
            let _ = tx.scan(t).unwrap();
            if tx.insert(t, kv_row(1, 200)).is_err() {
                return false;
            }
            tx.insert(t, kv_row(2, 200)).unwrap();
            match tx.commit() {
                Ok(Some(_)) => true,
                Err(Error::WriteConflict { .. }) => false,
                other => panic!("unexpected commit outcome for writer 2: {other:?}"),
            }
        });

        let e3 = Arc::clone(&engine);
        let h3 = thread::spawn(move || {
            let ro = e3.begin_read_only();
            let snap = scan_tx(&ro, t);
            assert_eq!(snap.get(&0), Some(&1));
            let _ = e3.gc();
            drop(ro);
            let _ = e3.gc();
        });

        let c1 = h1.join().unwrap();
        let c2 = h2.join().unwrap();
        h3.join().unwrap();

        assert!(
            !(c1 && c2),
            "FCW violated: both concurrent writers committed PK=1"
        );
        assert!(c1 || c2, "at least one concurrent writer must commit PK=1");

        let live = scan_kv(&engine, t);
        if c1 {
            assert_eq!(live.get(&1), Some(&100));
            assert!(!live.contains_key(&2));
        } else {
            assert_eq!(live.get(&1), Some(&200));
            assert_eq!(live.get(&2), Some(&200));
        }

        let crashed = vfs.crash(99);
        let recovered = Engine::open(shared(&crashed), cfg).unwrap();
        assert_eq!(
            scan_kv(&recovered, t),
            live,
            "recovered state after crash disagrees with acknowledged Sync commits"
        );
    });
}

/// 2. Direct `bulk_load` racing a concurrent MVCC writer on the same table and a concurrent
///    writer + checkpoint on a second table, checked with a `SimVfs` crash oracle (docs/internals/storage-and-wal.md).
#[test]
fn shuttle_bulk_load_races_mvcc_writer_and_checkpoint_crash() {
    let direct_hits = Arc::new(AtomicUsize::new(0));
    let direct_hits_inner = Arc::clone(&direct_hits);
    check_pct(
        "bulk_load_races_mvcc_writer_and_checkpoint_crash",
        3,
        150,
        move || {
            let cfg = lsm_config(LsmConfig::default());
            let vfs = SimVfs::new(22);
            let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
            let (t1, _) = engine.create_table(kv_table("t1")).unwrap();
            let (t2, _) = engine.create_table(kv_table("t2")).unwrap();
            // Advance manifest checkpoint_ts to current assigned_ts so `t1` is eligible for
            // `BulkLoadPath::DirectAtomic` (docs/internals/storage-and-wal.md).
            engine.checkpoint().unwrap();

            let e1 = Arc::clone(&engine);
            let h_bulk = thread::spawn(move || {
                e1.bulk_load_with_mode(t1, [kv_row(1, 10), kv_row(2, 20)], BulkLoadMode::BestEffort)
            });

            let e2 = Arc::clone(&engine);
            let h_writer = thread::spawn(move || {
                let mut tx = e2.begin();
                let _ = tx.scan(t1).unwrap();
                match tx.insert(t1, kv_row(1, 999)) {
                    Ok(_) => tx.commit(),
                    Err(e) => Err(e),
                }
            });

            let e3 = Arc::clone(&engine);
            let h_other = thread::spawn(move || {
                let mut tx = e3.begin();
                tx.insert(t2, kv_row(7, 77)).unwrap();
                tx.commit().unwrap();
                let _ = e3.checkpoint();
            });

            let bulk_res = h_bulk.join().unwrap();
            let writer_res = h_writer.join().unwrap();
            h_other.join().unwrap();

            if let Ok(report) = &bulk_res
                && report.path == BulkLoadPath::DirectAtomic
            {
                direct_hits_inner.fetch_add(1, Ordering::Relaxed);
            }

            let t1_live = scan_kv(&engine, t1);
            let t2_live = scan_kv(&engine, t2);
            assert_eq!(t2_live.get(&7), Some(&77));

            if bulk_res.is_ok() {
                assert!(t1_live.contains_key(&1));
                assert!(t1_live.contains_key(&2));
            }
            if let Ok(Some(_)) = writer_res {
                assert!(t1_live.contains_key(&1));
            }

            let crashed = vfs.crash(123);
            let recovered = Engine::open(shared(&crashed), cfg).unwrap();
            assert_eq!(
                scan_kv(&recovered, t1),
                t1_live,
                "t1 diverged after crash recovery"
            );
            assert_eq!(
                scan_kv(&recovered, t2),
                t2_live,
                "t2 acknowledged Sync commit lost after crash recovery"
            );
        },
    );
    assert!(
        direct_hits.load(Ordering::Relaxed) > 0,
        "expected BulkLoadPath::DirectAtomic to execute in at least one Shuttle schedule"
    );
}

/// 3. Online `backup` racing direct `bulk_load` and concurrent MVCC writes (docs/internals/storage-and-wal.md).
#[test]
fn shuttle_online_backup_races_direct_bulk_load_and_writer() {
    let direct_hits = Arc::new(AtomicUsize::new(0));
    let direct_hits_inner = Arc::clone(&direct_hits);
    check_pct(
        "online_backup_races_direct_bulk_load_and_writer",
        3,
        150,
        move || {
            let cfg = lsm_config(LsmConfig::default());
            let vfs = SimVfs::new(33);
            let dest = SimVfs::new(44);
            let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
            let (t1, _) = engine.create_table(kv_table("t1")).unwrap();
            let (t2, _) = engine.create_table(kv_table("t2")).unwrap();
            engine.checkpoint().unwrap();
            // Keep historical snapshots pinned so the oracle can call `read_at(report.backup_ts)`.
            let _anchor = engine.begin_read_only();

            let e1 = Arc::clone(&engine);
            let dest_ref = dest.clone();
            let h_backup =
                thread::spawn(move || e1.backup(shared(&dest_ref), BackupOptions::default()));

            let e2 = Arc::clone(&engine);
            let h_bulk = thread::spawn(move || {
                e2.bulk_load_with_mode(t1, [kv_row(1, 10), kv_row(2, 20)], BulkLoadMode::BestEffort)
                    .unwrap()
            });

            let e3 = Arc::clone(&engine);
            let h_writer = thread::spawn(move || {
                let mut tx = e3.begin();
                tx.insert(t2, kv_row(10, 100)).unwrap();
                tx.commit().unwrap();
            });

            let report = h_backup.join().unwrap().unwrap();
            let bulk = h_bulk.join().unwrap();
            h_writer.join().unwrap();
            if bulk.path == BulkLoadPath::DirectAtomic {
                direct_hits_inner.fetch_add(1, Ordering::Relaxed);
            }

            let expected_snap = engine.read_at(report.backup_ts).unwrap();
            let expected_t1 = scan_tx(&expected_snap, t1);
            let expected_t2 = scan_tx(&expected_snap, t2);
            drop(expected_snap);

            let restored = Engine::open(shared(&dest), cfg).unwrap();
            assert_eq!(
                scan_kv(&restored, t1),
                expected_t1,
                "backup restore t1 diverged from backup_ts={}",
                report.backup_ts
            );
            assert_eq!(
                scan_kv(&restored, t2),
                expected_t2,
                "backup restore t2 diverged from backup_ts={}",
                report.backup_ts
            );
        },
    );
    assert!(
        direct_hits.load(Ordering::Relaxed) > 0,
        "expected BulkLoadPath::DirectAtomic to execute in at least one backup Shuttle schedule"
    );
}

/// 4. `DROP INDEX` racing storage maintenance (flush + compaction) and concurrent MVCC writers
///    over tiny LSM thresholds (ADR-0029, docs/internals/storage-and-wal.md).
#[test]
fn shuttle_drop_index_races_compaction_and_writers() {
    check_pct("drop_index_races_compaction_and_writers", 3, 100, || {
        let cfg = lsm_config(LsmConfig::tiny());
        let vfs = SimVfs::new(55);
        let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
        let (t, _) = engine.create_table(kv_table("t")).unwrap();
        let (ix, _) = engine
            .create_ordered_index("idx_v", t, vec![ColumnId::new(1)], false)
            .unwrap();
        engine.maintain();

        // Seed enough rows across commits so `LsmConfig::tiny()` triggers L0 flushes and
        // index-tree compaction work.
        for batch in 0..4i64 {
            let mut tx = engine.begin();
            for j in 0..8i64 {
                let k = batch * 8 + j;
                tx.insert(t, kv_row(k, k * 3)).unwrap();
            }
            tx.commit().unwrap();
            let _ = engine.maintain_storage();
        }

        let e1 = Arc::clone(&engine);
        let h_drop = thread::spawn(move || {
            e1.drop_index(ix).unwrap();
        });

        let e2 = Arc::clone(&engine);
        let h_compact = thread::spawn(move || {
            for _ in 0..3 {
                let _ = e2.maintain_storage();
            }
        });

        let e3 = Arc::clone(&engine);
        let h_writer = thread::spawn(move || {
            let mut tx = e3.begin();
            tx.insert(t, kv_row(100, 300)).unwrap();
            match tx.commit() {
                Ok(Some(_)) => true,
                Err(Error::SchemaChanged { .. }) => false,
                other => panic!("unexpected writer outcome racing DROP INDEX: {other:?}"),
            }
        });

        h_drop.join().unwrap();
        h_compact.join().unwrap();
        let committed = h_writer.join().unwrap();

        let live = scan_kv(&engine, t);
        assert_eq!(live.len(), if committed { 33 } else { 32 });
        if committed {
            assert_eq!(live.get(&100), Some(&300));
        }

        let crashed = vfs.crash(456);
        let recovered = Engine::open(shared(&crashed), cfg).unwrap();
        assert_eq!(
            scan_kv(&recovered, t),
            live,
            "state diverged after crash following DROP INDEX vs compaction race"
        );
    });
}

/// 5. `Engine::close_shared` racing concurrent `Sync` commits and online `backup` (docs/internals/mvcc-and-transactions.md,
///    docs/internals/storage-and-wal.md): every acknowledged commit survives WAL seal and clean reopen, and every
///    completed backup restores to its exact `backup_ts`.
#[test]
fn shuttle_close_races_commits_and_backup() {
    check_pct("close_races_commits_and_backup", 3, 150, || {
        let cfg = lsm_config(LsmConfig::default());
        let vfs = SimVfs::new(77);
        let dest = SimVfs::new(88);
        let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
        let (t, _) = engine.create_table(kv_table("t")).unwrap();
        {
            let mut tx = engine.begin();
            tx.insert(t, kv_row(0, 1)).unwrap();
            tx.commit().unwrap();
        }

        let e1 = Arc::clone(&engine);
        let h_close = thread::spawn(move || {
            e1.close_shared().unwrap();
        });

        let e2 = Arc::clone(&engine);
        let h_writer = thread::spawn(move || {
            let mut tx = e2.begin();
            if tx.insert(t, kv_row(1, 42)).is_err() {
                return false;
            }
            match tx.commit() {
                Ok(Some(_)) => true,
                Err(Error::Closed) => false,
                other => panic!("unexpected commit outcome racing close: {other:?}"),
            }
        });

        let e3 = Arc::clone(&engine);
        let dest_ref = dest.clone();
        let h_backup =
            thread::spawn(
                move || match e3.backup(shared(&dest_ref), BackupOptions::default()) {
                    Ok(report) => Some(report),
                    Err(Error::Closed) => None,
                    Err(e) => panic!("unexpected backup error racing close: {e:?}"),
                },
            );

        h_close.join().unwrap();
        let committed = h_writer.join().unwrap();
        let backup = h_backup.join().unwrap();
        drop(engine);

        // Clean reopen after close must preserve every acknowledged Sync commit.
        let reopened = Engine::open(shared(&vfs), cfg.clone()).unwrap();
        let reopened_rows = scan_kv(&reopened, t);
        assert_eq!(reopened_rows.get(&0), Some(&1));
        if committed {
            assert_eq!(
                reopened_rows.get(&1),
                Some(&42),
                "acknowledged Sync commit lost across Engine::close_shared"
            );
        }

        if let Some(report) = backup {
            let restored = Engine::open(shared(&dest), cfg).unwrap();
            let restored_rows = scan_kv(&restored, t);
            assert_eq!(restored_rows.get(&0), Some(&1));
            assert!(
                report.backup_ts.get() >= 1,
                "backup_ts must cover seeded table"
            );
            if restored_rows.contains_key(&1) {
                assert_eq!(restored_rows.get(&1), Some(&42));
            }
        }
    });
}

/// 6. Concurrent parent delete / unique-key update vs. child existence assertion + insert under
///    Snapshot Isolation (ADR-0017): neither commit order may leave an orphaned child row.
#[test]
fn shuttle_concurrent_fk_parent_delete_and_child_insert() {
    check_pct(
        "concurrent_fk_parent_delete_and_child_insert",
        3,
        120,
        || {
            let cfg = lsm_config(LsmConfig::default());
            let vfs = SimVfs::new(71);
            let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
            let (parent, _) = engine.create_table(kv_table("parent")).unwrap();
            let (child, _) = engine.create_table(kv_table("child")).unwrap();
            let (uniq_ix, _) = engine
                .create_ordered_index("parent_v_uniq", parent, vec![ColumnId::new(1)], true)
                .unwrap();
            assert!(engine.settle(std::time::Duration::from_secs(30)).unwrap());

            {
                let mut tx = engine.begin();
                tx.insert(parent, kv_row(1, 10)).unwrap();
                tx.insert(parent, kv_row(2, 20)).unwrap();
                tx.commit().unwrap();
            }

            // Pair 1 (PK): T1 deletes parent(1) while T2 asserts parent PK(1) exists and inserts child(101, 1).
            let e1 = Arc::clone(&engine);
            let t_del = thread::spawn(move || {
                let mut tx = e1.begin();
                if scan_tx(&tx, child).values().any(|&v| v == 1) {
                    return false;
                }
                let rid = tx
                    .row_id_by_pk(parent, &[Value::Int64(1)])
                    .unwrap()
                    .unwrap();
                tx.delete(parent, rid).unwrap();
                match tx.commit() {
                    Ok(Some(_)) => true,
                    Err(Error::WriteConflict { .. }) => false,
                    other => panic!("unexpected parent delete outcome: {other:?}"),
                }
            });
            let e2 = Arc::clone(&engine);
            let t_child_pk = thread::spawn(move || {
                let mut tx = e2.begin();
                if !tx.assert_pk_exists(parent, &[Value::Int64(1)]).unwrap() {
                    return false;
                }
                tx.insert(child, kv_row(101, 1)).unwrap();
                match tx.commit() {
                    Ok(Some(_)) => true,
                    Err(Error::WriteConflict { .. }) => false,
                    other => panic!("unexpected child PK insert outcome: {other:?}"),
                }
            });

            // Pair 2 (UNIQUE index): T3 updates parent(2) v: 20 -> 21 while T4 asserts parent unique v=20 and inserts child(102, 20).
            let e3 = Arc::clone(&engine);
            let t_upd = thread::spawn(move || {
                let mut tx = e3.begin();
                if scan_tx(&tx, child).values().any(|&v| v == 20) {
                    return false;
                }
                let rid = tx
                    .row_id_by_pk(parent, &[Value::Int64(2)])
                    .unwrap()
                    .unwrap();
                tx.update(parent, rid, kv_row(2, 21)).unwrap();
                match tx.commit() {
                    Ok(Some(_)) => true,
                    Err(Error::WriteConflict { .. }) => false,
                    other => panic!("unexpected parent unique update outcome: {other:?}"),
                }
            });
            let e4 = Arc::clone(&engine);
            let t_child_uniq = thread::spawn(move || {
                let mut tx = e4.begin();
                let probe = Row::new(vec![Value::Null, Value::Int64(20)]);
                if !tx
                    .assert_unique_index_exists(parent, uniq_ix, &probe)
                    .unwrap()
                {
                    return false;
                }
                tx.insert(child, kv_row(102, 20)).unwrap();
                match tx.commit() {
                    Ok(Some(_)) => true,
                    Err(Error::WriteConflict { .. }) => false,
                    other => panic!("unexpected child unique insert outcome: {other:?}"),
                }
            });

            let del_ok = t_del.join().unwrap();
            let child_pk_ok = t_child_pk.join().unwrap();
            let upd_ok = t_upd.join().unwrap();
            let child_uniq_ok = t_child_uniq.join().unwrap();

            assert!(
                !(del_ok && child_pk_ok),
                "both parent PK delete and concurrent child insert committed!"
            );
            assert!(
                !(upd_ok && child_uniq_ok),
                "both parent unique-key update and concurrent child insert committed!"
            );
            let parents = scan_kv(&engine, parent);
            let children = scan_kv(&engine, child);
            if let Some(&pid) = children.get(&101) {
                assert!(
                    parents.contains_key(&pid),
                    "orphaned PK child: {children:?} vs {parents:?}"
                );
            }
            if let Some(&uval) = children.get(&102) {
                assert!(
                    parents.values().any(|&v| v == uval),
                    "orphaned unique-key child: {children:?} vs {parents:?}"
                );
            }
        },
    );
}

/// Concurrent online `CREATE FULLTEXT INDEX` / `CREATE INDEX ... USING BITMAP`, row mutations,
/// and `checkpoint()` persistence must never lose a committed document or leave stale sidecar
/// results after reopen (`docs/internals/indexes-and-segments.md`).
#[test]
fn shuttle_sidecar_fts_and_jbm_concurrent_commits_persist_and_drop() {
    check_pct("sidecar_fts_jbm_concurrent_commits_persist", 3, 16, || {
        let vfs = SimVfs::new(0x51DE_CA20);
        let engine =
            Arc::new(Engine::create(shared(&vfs), lsm_config(LsmConfig::default())).unwrap());
        let (tid, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("docs"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "title".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "meta".to_owned(),
                        data_type: DataType::Json,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();

        let mut tx = engine.begin();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(1),
                Value::text("rust engine"),
                Value::Json(rizzdb_core::Json::parse(r#"{"tag":"alpha"}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();

        let (drop_fts_id, _) = engine
            .create_fulltext_index("idx_docs_fts_drop", tid, vec![ColumnId::new(1)])
            .unwrap();

        let e_fts = Arc::clone(&engine);
        let t_fts = thread::spawn(move || {
            e_fts
                .create_fulltext_index("idx_docs_fts", tid, vec![ColumnId::new(1)])
                .unwrap();
        });
        let e_jbm = Arc::clone(&engine);
        let t_jbm = thread::spawn(move || {
            e_jbm
                .create_json_bitmap_index("idx_docs_jbm", tid, ColumnId::new(2))
                .unwrap();
        });
        let e_drop = Arc::clone(&engine);
        let t_drop = thread::spawn(move || {
            let _ = e_drop.drop_index(drop_fts_id);
        });
        let e_w = Arc::clone(&engine);
        let t_writer = thread::spawn(move || {
            for id in 2..=4i64 {
                let mut tx = e_w.begin();
                tx.insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::text("rust sidecar"),
                        Value::Json(rizzdb_core::Json::parse(r#"{"tag":"alpha"}"#).unwrap()),
                    ]),
                )
                .unwrap();
                let _ = tx.commit();
            }
        });
        let e_cp = Arc::clone(&engine);
        let t_cp = thread::spawn(move || {
            e_cp.checkpoint().unwrap();
        });

        t_fts.join().unwrap();
        t_jbm.join().unwrap();
        t_drop.join().unwrap();
        t_writer.join().unwrap();
        t_cp.join().unwrap();

        // Verify FTS and JSON bitmap match exact table scan at the same snapshot, and the
        // concurrently dropped FTS index left no manifest entry or orphaned `.seg` file after
        // checkpoint.
        let ro = engine.begin_read_only();
        let expected_rows = ro.scan(tid).unwrap().len();
        let hits = ro.fts_search("idx_docs_fts", "rust", None, 100).unwrap();
        assert_eq!(hits.total_hits as usize, expected_rows);
        let jbm_id = ro.index("public", "idx_docs_jbm").unwrap();
        let cands = ro
            .json_bitmap_eval(
                jbm_id,
                &[crate::JsonBitmapPred::Values {
                    path: "tag",
                    values: &[Value::text("alpha")],
                }],
            )
            .unwrap();
        assert_eq!(cands.len() as usize, expected_rows);
        drop(ro);

        // Checkpoint and reopen must preserve exact segmented parity.
        engine.checkpoint().unwrap();
        let live_seg_files: std::collections::BTreeSet<String> = {
            let cp = crate::authority::lock_manifest(&engine.checkpoint.manifest);
            let m = cp.current();
            assert!(
                !m.index_segments.contains_key(&drop_fts_id),
                "dropped FTS index still registered in manifest"
            );
            m.index_segments
                .values()
                .flat_map(|entry| entry.files())
                .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
                .collect()
        };
        for name in vfs.list().unwrap() {
            if name.ends_with(".seg") {
                assert!(
                    live_seg_files.contains(&name),
                    "orphaned .seg file {name} after drop + checkpoint"
                );
            }
        }
        drop(engine);
        let reopened = Engine::open(shared(&vfs), lsm_config(LsmConfig::default())).unwrap();
        let ro2 = reopened.begin_read_only();
        let hits2 = ro2.fts_search("idx_docs_fts", "rust", None, 100).unwrap();
        assert_eq!(hits2.total_hits as usize, expected_rows);
        let jbm_id2 = ro2.index("public", "idx_docs_jbm").unwrap();
        let cands2 = ro2
            .json_bitmap_eval(
                jbm_id2,
                &[crate::JsonBitmapPred::Values {
                    path: "tag",
                    values: &[Value::text("alpha")],
                }],
            )
            .unwrap();
        assert_eq!(cands2.len() as usize, expected_rows);
    });
}

fn items_table() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("items"),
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

/// Concurrent out-of-row `.blb` blob overwrites + `checkpoint()` + `gc()` must never delete or
/// corrupt a blob file still referenced by an active pinned snapshot (`ADR-0089`).
#[test]
fn shuttle_blob_gc_races_active_snapshots_and_reopen() {
    check_pct("blob_gc_races_active_snapshots", 3, 20, || {
        let vfs = SimVfs::new(0xB10B_6C01);
        let cfg = EngineConfig {
            inline_value_threshold: 32,
            ..lsm_config(LsmConfig::tiny())
        };
        let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
        let (tid, _) = engine.create_table(items_table()).unwrap();

        let v0 = format!("v0-{}", "a".repeat(120));
        let mut tx = engine.begin();
        let rid = tx
            .insert(tid, Row::new(vec![Value::Int64(1), Value::text(&v0)]))
            .unwrap();
        tx.commit().unwrap();
        engine.checkpoint().unwrap();

        // Pin a snapshot holding the v0 out-of-row blob across concurrent overwrites and GC.
        let e_snap = Arc::clone(&engine);
        let t_snap = thread::spawn(move || {
            let ro = e_snap.begin_read_only();
            let got = ro.get_by_pk(tid, &[Value::Int64(1)]).unwrap().unwrap().1;
            let got2 = ro.scan(tid).unwrap();
            assert_eq!(got2.len(), 1);
            assert_eq!(got.values()[1], got2[0].1.values()[1]);
        });
        let e_w = Arc::clone(&engine);
        let t_writer = thread::spawn(move || {
            for rev in 1..=4usize {
                let mut tx = e_w.begin();
                let payload = format!("v{rev}-{}", "b".repeat(120));
                if tx
                    .update(
                        tid,
                        rid,
                        Row::new(vec![Value::Int64(1), Value::text(&payload)]),
                    )
                    .is_ok()
                {
                    let _ = tx.commit();
                }
            }
        });
        let e_gc = Arc::clone(&engine);
        let t_gc = thread::spawn(move || {
            let _ = e_gc.checkpoint();
            let _ = e_gc.gc();
        });

        t_snap.join().unwrap();
        t_writer.join().unwrap();
        t_gc.join().unwrap();

        let expected = engine
            .begin_read_only()
            .get_by_pk(tid, &[Value::Int64(1)])
            .unwrap()
            .unwrap()
            .1;
        drop(engine);
        let reopened = Engine::open(shared(&vfs), cfg).unwrap();
        let got = reopened
            .begin_read_only()
            .get_by_pk(tid, &[Value::Int64(1)])
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(got, expected);
    });
}

/// Concurrent chunked multi-row transactions (`write_set_spill_bytes = 256`) competing over
/// explicit row locks (`ADR-0081`, `ADR-0082`) must never deadlock/corrupt and must survive crash.
#[test]
fn shuttle_chunked_txn_races_row_locks_and_crash() {
    check_pct("chunked_txn_races_row_locks_and_crash", 3, 20, || {
        let vfs = SimVfs::new(0xC40C_10CC);
        let cfg = EngineConfig {
            write_set_spill_bytes: 256,
            durable: DurableConfig {
                segment_size: 512,
                preallocate: false,
                ..DurableConfig::default()
            },
            ..lsm_config(LsmConfig::tiny())
        };
        let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
        let (tid, _) = engine.create_table(items_table()).unwrap();
        let mut rids = Vec::new();
        {
            let mut tx = engine.begin();
            for k in 0..6i64 {
                let id = tx
                    .insert(tid, Row::new(vec![Value::Int64(k), Value::text("init")]))
                    .unwrap();
                rids.push((k, id));
            }
            tx.commit().unwrap();
        }
        let rids = Arc::new(rids);
        let committed = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let mut threads = Vec::new();
        for w in 0..2usize {
            let e = Arc::clone(&engine);
            let rids = Arc::clone(&rids);
            let committed = Arc::clone(&committed);
            threads.push(thread::spawn(move || {
                let mut tx = e.begin();
                let mut locked = true;
                for &(_, rid) in rids.iter() {
                    match tx.lock_row(
                        tid,
                        rid,
                        rizzdb_core::LockMode::Update,
                        rizzdb_core::LockWait::NoWait,
                    ) {
                        Ok(_) => {}
                        Err(_) => {
                            locked = false;
                            break;
                        }
                    }
                }
                if !locked {
                    tx.abort();
                    return;
                }
                for &(k, rid) in rids.iter() {
                    let val = format!("w{w}-k{k}-{}", "z".repeat(90));
                    if tx
                        .update(tid, rid, Row::new(vec![Value::Int64(k), Value::text(&val)]))
                        .is_err()
                    {
                        tx.abort();
                        return;
                    }
                }
                if tx.commit().is_ok() {
                    committed.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert!(committed.load(std::sync::atomic::Ordering::Acquire) >= 1);
        let expected = engine.begin_read_only().scan(tid).unwrap();
        engine.abort_without_shutdown();
        drop(engine);

        for mode in [
            rizzdb_log::CrashMode::Kill9,
            rizzdb_log::CrashMode::PowerLossSparseSectors,
        ] {
            let crashed = vfs.crash_with(0x5EED_C40C, mode);
            let recovered = Engine::open(shared(&crashed), cfg.clone()).unwrap();
            let got = recovered.begin_read_only().scan(tid).unwrap();
            assert_eq!(got.len(), expected.len());
            assert_eq!(got, expected);
        }
    });
}

/// Concurrent readers, writers, and compactions under `max_open_runs = 2` (forcing run-file and
/// metadata cache eviction/reopen; `docs/internals/memory-and-io.md`) must always return exact committed rows.
#[test]
fn shuttle_run_metadata_cache_eviction_races_readers_and_compaction() {
    check_pct("run_metadata_cache_eviction_races", 3, 20, || {
        let vfs = SimVfs::new(0x09E1_E71C);
        let cfg = lsm_config(LsmConfig {
            max_open_runs: 2,
            l0_trigger: 2,
            ..LsmConfig::tiny()
        });
        let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
        let (tid, _) = engine.create_table(items_table()).unwrap();

        for batch in 0..4i64 {
            let mut tx = engine.begin();
            for j in 0..4i64 {
                let k = batch * 4 + j;
                tx.insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(k),
                        Value::text(&format!("seed-{k}-{}", "p".repeat(64))),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
            engine.checkpoint().unwrap();
        }

        let e_r1 = Arc::clone(&engine);
        let t_r1 = thread::spawn(move || {
            let ro = e_r1.begin_read_only();
            let rows = ro.scan(tid).unwrap();
            assert!(rows.len() >= 16);
            for k in 0..16i64 {
                assert!(ro.get_by_pk(tid, &[Value::Int64(k)]).unwrap().is_some());
            }
        });
        let e_w = Arc::clone(&engine);
        let t_w = thread::spawn(move || {
            for k in 16..22i64 {
                let mut tx = e_w.begin();
                tx.insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(k),
                        Value::text(&format!("live-{k}-{}", "q".repeat(64))),
                    ]),
                )
                .unwrap();
                let _ = tx.commit();
            }
        });
        let e_m = Arc::clone(&engine);
        let t_m = thread::spawn(move || {
            let _ = e_m.maintain_storage();
            let _ = e_m.checkpoint();
        });

        t_r1.join().unwrap();
        t_w.join().unwrap();
        t_m.join().unwrap();

        let ro = engine.begin_read_only();
        for k in 0..22i64 {
            assert!(
                ro.get_by_pk(tid, &[Value::Int64(k)]).unwrap().is_some(),
                "key {k} missing after max_open_runs=2 eviction + compaction race"
            );
        }
    });
}

/// 4-thread Shuttle concurrency test over `Engine` with `max_row_locks_per_transaction = 2`
/// exercising `Wait`/`NoWait`/`SkipLocked`, `Shared -> Exclusive` upgrades, `SimClock`
/// `lock_timeout`, cancellation, and `SAVEPOINT` + `DELETE` (`ADR-0082`).
#[test]
fn shuttle_row_lock_table_escalation_upgrades_timeouts_and_savepoints() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use rizzdb_core::ctx::{Resources, SharedResources};
    use rizzdb_core::{Error, LockMode, LockWait};

    #[derive(Debug)]
    struct CancelFlag(AtomicBool);
    impl Resources for CancelFlag {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            if self.0.load(Ordering::Acquire) {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            } else {
                Ok(())
            }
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

    check_pct(
        "row_lock_table_escalation_upgrades_timeouts_and_savepoints",
        3,
        20,
        || {
            let vfs = SimVfs::new(0x10CC_5407);
            let clock = crate::SimClock::new();
            let cfg = EngineConfig {
                max_row_locks_per_transaction: 2,
                clock: clock.clone(),
                ..lsm_config(LsmConfig::tiny())
            };
            let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
            let (tid, _) = engine.create_table(items_table()).unwrap();
            let mut rids = Vec::new();
            {
                let mut tx = engine.begin();
                for k in 0..4i64 {
                    let id = tx
                        .insert(tid, Row::new(vec![Value::Int64(k), Value::text("init")]))
                        .unwrap();
                    rids.push((k, id));
                }
                tx.commit().unwrap();
            }
            let rids = Arc::new(rids);
            let cancel_flag = std::sync::Arc::new(CancelFlag(AtomicBool::new(false)));

            let is_expected_err = |e: &Error| {
                matches!(
                    e,
                    Error::LockNotAvailable { .. }
                        | Error::DeadlockDetected
                        | Error::WriteConflict { .. }
                        | Error::QueryCancelled { .. }
                )
            };

            // Thread 0: escalates past max_row_locks_per_transaction = 2 (`Shared` -> `Exclusive`),
            // exercises `SAVEPOINT` + `DELETE` + rollback to savepoint, then commits an update to row 0.
            let e0 = Arc::clone(&engine);
            let r0 = Arc::clone(&rids);
            let t0 = thread::spawn(move || {
                let mut tx = e0.begin();
                tx.set_lock_timeout(Some(Duration::from_millis(50)));
                for &(_, rid) in &r0[..3] {
                    if let Err(e) = tx.lock_row(tid, rid, LockMode::Share, LockWait::Wait) {
                        assert!(is_expected_err(&e), "t0 unexpected shared lock err: {e:?}");
                        tx.abort();
                        return;
                    }
                }
                // Re-escalate Shared table lock to Exclusive on row 0.
                if let Err(e) = tx.lock_row(tid, r0[0].1, LockMode::Update, LockWait::Wait) {
                    assert!(is_expected_err(&e), "t0 unexpected escalate err: {e:?}");
                    tx.abort();
                    return;
                }
                let sp = tx.savepoint();
                if let Err(e) = tx.delete(tid, r0[0].1) {
                    assert!(is_expected_err(&e), "t0 unexpected delete err: {e:?}");
                    tx.abort();
                    return;
                }
                tx.rollback_to(sp);
                if let Err(e) = tx.update(
                    tid,
                    r0[0].1,
                    Row::new(vec![Value::Int64(0), Value::text("t0-updated")]),
                ) {
                    assert!(is_expected_err(&e), "t0 unexpected update err: {e:?}");
                    tx.abort();
                    return;
                }
                if let Err(e) = tx.commit() {
                    assert!(is_expected_err(&e), "t0 unexpected commit err: {e:?}");
                }
            });

            // Thread 1: acquires Shared on row 1, then upgrades Shared -> Exclusive with `lock_timeout`
            // and tests `SkipLocked` on remaining rows.
            let e1 = Arc::clone(&engine);
            let r1 = Arc::clone(&rids);
            let t1 = thread::spawn(move || {
                let mut tx = e1.begin();
                tx.set_lock_timeout(Some(Duration::from_millis(30)));
                if let Err(e) = tx.lock_row(tid, r1[1].1, LockMode::Share, LockWait::SkipLocked) {
                    assert!(is_expected_err(&e), "t1 unexpected err: {e:?}");
                }
                if let Err(e) = tx.lock_row(tid, r1[1].1, LockMode::Update, LockWait::Wait) {
                    assert!(is_expected_err(&e), "t1 unexpected upgrade err: {e:?}");
                }
                if let Err(e) = tx.lock_row(tid, r1[2].1, LockMode::Update, LockWait::SkipLocked) {
                    assert!(is_expected_err(&e), "t1 unexpected skip err: {e:?}");
                }
                if let Err(e) = tx.commit() {
                    assert!(is_expected_err(&e), "t1 unexpected commit err: {e:?}");
                }
            });

            // Thread 2: contends on row 0 (written by t0) under a cancellable statement context,
            // exercising `NoWait`, `Wait`, `WriteConflict` -> `rollback_to_fresh_snapshot` retry.
            let e2 = Arc::clone(&engine);
            let r2 = Arc::clone(&rids);
            let cf2 = std::sync::Arc::clone(&cancel_flag);
            let t2 = thread::spawn(move || {
                let mut tx = e2.begin();
                tx.set_lock_timeout(Some(Duration::from_millis(40)));
                let _g = tx.enter_statement(SharedResources::new(cf2));
                if let Err(e) = tx.lock_row(tid, r2[1].1, LockMode::Update, LockWait::NoWait) {
                    assert!(is_expected_err(&e), "t2 unexpected nowait err: {e:?}");
                }
                match tx.lock_row(tid, r2[0].1, LockMode::Update, LockWait::Wait) {
                    Ok(_) => {
                        if let Err(e) = tx.update(
                            tid,
                            r2[0].1,
                            Row::new(vec![Value::Int64(0), Value::text("t2-updated")]),
                        ) {
                            assert!(is_expected_err(&e), "t2 unexpected update err: {e:?}");
                            tx.abort();
                            return;
                        }
                        if let Err(e) = tx.commit() {
                            assert!(is_expected_err(&e), "t2 unexpected commit err: {e:?}");
                        }
                    }
                    Err(Error::WriteConflict { .. }) => {
                        tx.rollback_to_fresh_snapshot().unwrap();
                        if let Err(e) = tx.commit() {
                            assert!(is_expected_err(&e), "t2 unexpected retry commit err: {e:?}");
                        }
                    }
                    Err(e) => {
                        assert!(is_expected_err(&e), "t2 unexpected lock err: {e:?}");
                        tx.abort();
                    }
                }
            });

            // Thread 3: advances `SimClock` and toggles cancel so every waiting thread wakes cleanly.
            let c3 = clock.clone();
            let cf3 = std::sync::Arc::clone(&cancel_flag);
            let e3 = Arc::clone(&engine);
            let r3 = Arc::clone(&rids);
            let t3 = thread::spawn(move || {
                let tx = e3.begin();
                let _ = tx.lock_row(tid, r3[2].1, LockMode::Share, LockWait::NoWait);
                c3.advance(Duration::from_millis(60));
                cf3.0.store(true, Ordering::Release);
                tx.abort();
            });

            t0.join().unwrap();
            t1.join().unwrap();
            t2.join().unwrap();
            t3.join().unwrap();

            // Every transaction finished: lock table must be completely drained and all 4 rows intact.
            assert!(
                engine.inner_row_locks_is_empty(),
                "RowLockTable must have zero leaked locks or waiters after all transactions end"
            );
            let rows = engine.begin_read_only().scan(tid).unwrap();
            assert_eq!(rows.len(), 4);
        },
    );
}

/// Exercises chunked-publish (`publish_chunked_unlocked` + leader drain) interleaved with
/// concurrent ordinary commits waiting in `EngineInner::await_visible` (`wait_chunked_publish_done`).
/// Verifies zero deadlocks, zero lost visibility, and exact post-commit row state.
#[test]
fn shuttle_chunked_publish_interleaved_with_ordinary_commits() {
    check_pct(
        "shuttle_chunked_publish_interleaved_with_ordinary_commits",
        2,
        24,
        || {
            let vfs = SimVfs::new(0x47C4_0001);
            let mut cfg = lsm_config(LsmConfig {
                memory_budget: 2 << 20,
                ..LsmConfig::standard()
            });
            // Small spill threshold so the chunked writer spills and publishes via
            // `publish_chunked_unlocked`.
            cfg.write_set_spill_bytes = 256;
            let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
            let (t1, _) = engine.create_table(kv_table("kv1")).unwrap();
            let (t2, _) = engine.create_table(kv_table("kv2")).unwrap();

            let e_chunked = Arc::clone(&engine);
            let h_chunked = thread::spawn(move || {
                let mut tx = e_chunked.begin();
                for k in 0..40_i64 {
                    tx.insert(t1, kv_row(k, k * 10)).unwrap();
                }
                tx.commit().unwrap();
            });

            let e_ord1 = Arc::clone(&engine);
            let h_ord1 = thread::spawn(move || {
                for k in 100..104_i64 {
                    let mut tx = e_ord1.begin();
                    tx.insert(t2, kv_row(k, k)).unwrap();
                    tx.commit().unwrap();
                }
            });

            let e_ord2 = Arc::clone(&engine);
            let h_ord2 = thread::spawn(move || {
                for k in 200..204_i64 {
                    let mut tx = e_ord2.begin();
                    tx.insert(t2, kv_row(k, k)).unwrap();
                    tx.commit().unwrap();
                }
            });

            h_chunked.join().unwrap();
            h_ord1.join().unwrap();
            h_ord2.join().unwrap();

            let got1 = scan_kv(&engine.inner, t1);
            let got2 = scan_kv(&engine.inner, t2);
            assert_eq!(got1.len(), 40);
            assert_eq!(got2.len(), 8);
            for k in 0..40_i64 {
                assert_eq!(got1.get(&k), Some(&(k * 10)));
            }
            for k in 100..104_i64 {
                assert_eq!(got2.get(&k), Some(&k));
            }
            for k in 200..204_i64 {
                assert_eq!(got2.get(&k), Some(&k));
            }
        },
    );
}

/// Exercises `wait_index_ready` racing a concurrent builder thread that auto-drops a unique
/// ordered index on `UniqueViolation` (`apply_ddl_drops` + `swap_for_ddl` + `visible_ts`).
/// Verifies `wait_index_ready` never returns spurious `UnknownIndex` and never returns
/// `UniqueViolation` before the auto-drop is visible in the catalog.
#[test]
fn shuttle_unique_index_auto_drop_reports_unique_violation() {
    check_pct(
        "shuttle_unique_index_auto_drop_reports_unique_violation",
        2,
        24,
        || {
            let vfs = SimVfs::new(0x55AA_0001);
            let cfg = lsm_config(LsmConfig {
                memory_budget: 2 << 20,
                ..LsmConfig::standard()
            });
            let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
            let (t, _) = engine.create_table(kv_table("uq_race")).unwrap();
            {
                let mut tx = engine.begin();
                for k in 0..8_i64 {
                    tx.insert(t, kv_row(k, k)).unwrap();
                }
                tx.commit().unwrap();
            }
            // Insert a duplicate value before creating the unique index so the builder's
            // backfill/validation deterministically hits `UniqueViolation` and auto-drops.
            {
                let mut tx = engine.begin();
                tx.insert(t, kv_row(99, 0)).unwrap();
                tx.commit().unwrap();
            }

            let (idx_id, _) = engine
                .create_ordered_index("uq_v", t, vec![rizzdb_core::ColumnId::new(1)], true)
                .unwrap();

            let e_build = Arc::clone(&engine);
            let h_build = thread::spawn(move || {
                while e_build.inner.build_step(idx_id) != crate::Step::Done {
                    shuttle::thread::yield_now();
                }
            });

            let res = engine
                .inner
                .wait_index_ready(idx_id, std::time::Duration::from_secs(10));
            h_build.join().unwrap();

            assert!(
                matches!(res, Err(rizzdb_core::Error::UniqueViolation { .. })),
                "expected UniqueViolation from auto-dropped unique index, got: {res:?}"
            );
            // The auto-drop must already be visible in the catalog once `wait_index_ready`
            // returns `UniqueViolation`.
            assert!(
                engine.begin_read_only().index("public", "uq_v").is_none(),
                "auto-dropped index still visible after wait_index_ready returned UniqueViolation"
            );
        },
    );
}

/// Concurrent `ADD CHECK` / `ADD FOREIGN KEY` / `TRUNCATE` racing DML `INSERT` and parent
/// `DELETE` must never allow both conflicting transactions to commit (`ADR-0017`, `ADR-0060`).
#[test]
fn shuttle_concurrent_constraint_ddl_and_dml_preserve_invariants() {
    use rizzdb_core::{CheckConstraint, ForeignKeyAction, ForeignKeyConstraint};

    check_pct(
        "shuttle_concurrent_constraint_ddl_and_dml_preserve_invariants",
        3,
        24,
        || {
            let vfs = SimVfs::new(0xF101_0001);
            let cfg = lsm_config(LsmConfig::tiny());
            let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
            let (parent, _) = engine.create_table(kv_table("parent")).unwrap();
            let (child, _) = engine.create_table(kv_table("child")).unwrap();
            let p1 = {
                let mut tx = engine.begin();
                let rid = tx.insert(parent, kv_row(1, 10)).unwrap();
                tx.insert(child, kv_row(100, 1)).unwrap();
                tx.commit().unwrap();
                rid
            };

            let dml_del_committed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let fk_committed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let check_dml_committed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let check_ddl_committed = Arc::new(std::sync::atomic::AtomicBool::new(false));

            // Thread 1: deletes parent row 1 (if FK is not yet visible in its snapshot) and
            // inserts a negative value into child (if CHECK is not yet visible in its snapshot),
            // mirroring SQL-layer constraint enforcement at the transaction's snapshot.
            let e1 = Arc::clone(&engine);
            let d1 = Arc::clone(&dml_del_committed);
            let c1 = Arc::clone(&check_dml_committed);
            let h1 = thread::spawn(move || {
                let mut tx_del = e1.begin();
                let fk_visible = !tx_del
                    .table_def(child)
                    .unwrap()
                    .constraints
                    .foreign_keys
                    .is_empty();
                if !fk_visible && tx_del.delete(parent, p1).is_ok() {
                    if tx_del.commit().is_ok() {
                        d1.store(true, std::sync::atomic::Ordering::Release);
                    }
                } else {
                    tx_del.abort();
                }
                let mut tx_bad = e1.begin();
                let check_visible = !tx_bad
                    .table_def(child)
                    .unwrap()
                    .constraints
                    .checks
                    .is_empty();
                if !check_visible && tx_bad.insert(child, kv_row(200, -5)).is_ok() {
                    if tx_bad.commit().is_ok() {
                        c1.store(true, std::sync::atomic::Ordering::Release);
                    }
                } else {
                    tx_bad.abort();
                }
            });

            // Thread 2: stages and commits validated ADD FOREIGN KEY on child -> parent.
            let e2 = Arc::clone(&engine);
            let f2 = Arc::clone(&fk_committed);
            let h2 = thread::spawn(move || {
                let mut tx = e2.begin();
                // Simulate SQL validation: verify every child row's parent exists in snapshot.
                let children = tx.scan(child).unwrap();
                let parents = tx.scan(parent).unwrap();
                let parent_keys: std::collections::BTreeSet<i64> = parents
                    .iter()
                    .filter_map(|(_, r)| match r.values()[0] {
                        Value::Int64(k) => Some(k),
                        _ => None,
                    })
                    .collect();
                let valid = children.iter().all(|(_, r)| match r.values()[1] {
                    Value::Int64(pid) => parent_keys.contains(&pid),
                    _ => true,
                });
                if !valid {
                    tx.abort();
                    return;
                }
                tx.add_foreign_key_constraint(
                    child,
                    ForeignKeyConstraint {
                        name: Some("child_fk".to_owned()),
                        columns: vec![ColumnId::new(1)],
                        parent_table: parent,
                        parent_columns: vec![ColumnId::ZERO],
                        on_delete: ForeignKeyAction::Restrict,
                        on_update: ForeignKeyAction::Restrict,
                        validated: true,
                    },
                )
                .unwrap();
                if tx.commit().is_ok() {
                    f2.store(true, std::sync::atomic::Ordering::Release);
                }
            });

            // Thread 3: validates and commits ADD CHECK (v > 0) on child.
            let e3 = Arc::clone(&engine);
            let cd3 = Arc::clone(&check_ddl_committed);
            let h3 = thread::spawn(move || {
                let mut tx = e3.begin();
                let valid = tx
                    .scan(child)
                    .unwrap()
                    .iter()
                    .all(|(_, r)| match r.values()[1] {
                        Value::Int64(v) => v > 0,
                        _ => true,
                    });
                if !valid {
                    tx.abort();
                    return;
                }
                tx.add_check_constraint(
                    child,
                    CheckConstraint {
                        name: Some("v_pos".to_owned()),
                        expr: rizzdb_core::CatalogExpr::Cmp {
                            op: rizzdb_core::ast::CmpOp::Gt,
                            lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::new(1))),
                            rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(0))),
                        },
                        validated: true,
                    },
                )
                .unwrap();
                if tx.commit().is_ok() {
                    cd3.store(true, std::sync::atomic::Ordering::Release);
                }
            });

            h1.join().unwrap();
            h2.join().unwrap();
            h3.join().unwrap();

            // Mutual exclusion invariants:
            // 1. Validated FK and parent DELETE of referenced row 1 can NEVER both commit.
            assert!(
                !(fk_committed.load(std::sync::atomic::Ordering::Acquire)
                    && dml_del_committed.load(std::sync::atomic::Ordering::Acquire)),
                "validated ADD FK and concurrent parent DELETE both committed"
            );
            // 2. Validated CHECK (v > 0) and INSERT (v = -5) can NEVER both commit.
            assert!(
                !(check_ddl_committed.load(std::sync::atomic::Ordering::Acquire)
                    && check_dml_committed.load(std::sync::atomic::Ordering::Acquire)),
                "validated ADD CHECK and concurrent violating INSERT both committed"
            );
        },
    );
}

/// Concurrent staged `CREATE TABLE` + `lock_row` racing committed `CREATE TABLE` + `lock_row`
/// must never alias `TableId`, panic in `Txn::guarded`, or leak row locks (`ADR-0060`).
#[test]
fn shuttle_staged_table_and_row_locks_never_alias_concurrent_create_table() {
    use rizzdb_core::{LockMode, LockOutcome, LockWait};

    check_pct(
        "shuttle_staged_table_and_row_locks_never_alias_concurrent_create_table",
        3,
        24,
        || {
            let vfs = SimVfs::new(0xF202_0001);
            let cfg = lsm_config(LsmConfig::tiny());
            let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
            let (_base, _) = engine.create_table(kv_table("base")).unwrap();

            // Thread 1: stages private table, inserts, locks row 0 with SkipLocked & NoWait, commits.
            let e1 = Arc::clone(&engine);
            let h1 = thread::spawn(move || {
                let mut tx = e1.begin();
                let st = tx
                    .create_table_with_unique_indexes(
                        kv_table("staged_t1"),
                        None,
                        rizzdb_core::TableConstraints::default(),
                        vec![],
                        false,
                    )
                    .unwrap()
                    .unwrap();
                assert!(st.is_staged());
                let rid = tx.insert(st, kv_row(1, 100)).unwrap();
                assert_eq!(
                    tx.lock_row(st, rid, LockMode::Update, LockWait::SkipLocked)
                        .unwrap(),
                    LockOutcome::Acquired
                );
                assert_eq!(
                    tx.lock_row(st, rid, LockMode::Update, LockWait::NoWait)
                        .unwrap(),
                    LockOutcome::Acquired
                );
                let _ = tx.update(st, rid, kv_row(1, 101));
                let _ = tx.commit();
            });

            // Thread 2: concurrently creates & commits a table at the same base slot, inserts & locks.
            let e2 = Arc::clone(&engine);
            let h2 = thread::spawn(move || {
                if let Ok((tid, _)) = e2.create_table(kv_table("committed_t2")) {
                    let mut tx = e2.begin();
                    let rid = tx.insert(tid, kv_row(1, 200)).unwrap();
                    assert_eq!(
                        tx.lock_row(tid, rid, LockMode::Update, LockWait::NoWait)
                            .unwrap(),
                        LockOutcome::Acquired
                    );
                    tx.commit().unwrap();
                }
            });

            // Thread 3: also stages a second concurrent private table + savepoint rollback.
            let e3 = Arc::clone(&engine);
            let h3 = thread::spawn(move || {
                let mut tx = e3.begin();
                let sp = tx.savepoint();
                let st = tx
                    .create_table_with_unique_indexes(
                        kv_table("staged_t3"),
                        None,
                        rizzdb_core::TableConstraints::default(),
                        vec![],
                        false,
                    )
                    .unwrap()
                    .unwrap();
                assert!(st.is_staged());
                let rid = tx.insert(st, kv_row(1, 300)).unwrap();
                assert_eq!(
                    tx.lock_row(st, rid, LockMode::Update, LockWait::SkipLocked)
                        .unwrap(),
                    LockOutcome::Acquired
                );
                tx.rollback_to(sp);
                tx.abort();
            });

            h1.join().unwrap();
            h2.join().unwrap();
            h3.join().unwrap();

            assert!(!engine.poisoned());
            assert!(
                engine.inner_row_locks_is_empty(),
                "RowLockTable must have zero leaked locks after concurrent staged DDL"
            );
        },
    );
}

#[test]
fn shuttle_four_mode_row_locks_and_skip_locked_upgrade_rollback() {
    use std::time::Duration;

    use rizzdb_core::{LockMode, LockWait};
    use shuttle::thread;

    shuttle::check_random(
        || {
            let clock = crate::SimClock::new();
            let vfs = SimVfs::new(0x4D0D_E001);
            let cfg = EngineConfig {
                clock: clock.clone(),
                max_row_locks_per_transaction: 2,
                ..EngineConfig::default()
            };
            let engine = Arc::new(Engine::create(shared(&vfs), cfg).unwrap());
            let (tid, _) = engine.create_table(kv_table("m4")).unwrap();

            let mut rids = Vec::new();
            {
                let mut tx = engine.begin();
                for k in 0..4i64 {
                    let rid = tx.insert(tid, kv_row(k, k * 10)).unwrap();
                    rids.push(rid);
                }
                tx.commit().unwrap();
            }
            let rids = Arc::new(rids);
            let is_expected_err = |e: &Error| {
                matches!(
                    e,
                    Error::LockNotAvailable { .. }
                        | Error::DeadlockDetected
                        | Error::WriteConflict { .. }
                )
            };

            // T0: holds KeyShare across 3 rows (escalates to TableLockMode::KeyShare), then tries
            //     a SKIP LOCKED upgrade to Update on row 0 and commits/aborts.
            let e0 = Arc::clone(&engine);
            let r0 = Arc::clone(&rids);
            let h0 = thread::spawn(move || {
                let mut tx = e0.begin();
                tx.set_lock_timeout(Some(Duration::from_millis(30)));
                for &rid in &r0[..3] {
                    if let Err(e) = tx.lock_row(tid, rid, LockMode::KeyShare, LockWait::Wait) {
                        assert!(is_expected_err(&e), "t0 key_share err: {e:?}");
                        tx.abort();
                        return;
                    }
                }
                if let Err(e) = tx.lock_row(tid, r0[0], LockMode::Update, LockWait::SkipLocked) {
                    assert!(is_expected_err(&e), "t0 skip upgrade err: {e:?}");
                }
                let _ = tx.commit();
            });

            // T1: concurrently updates non-key column on row 0 (NoKeyUpdate, compatible with
            //     KeyShare) and tries a key-level Update on row 1.
            let e1 = Arc::clone(&engine);
            let r1 = Arc::clone(&rids);
            let h1 = thread::spawn(move || {
                let mut tx = e1.begin();
                tx.set_lock_timeout(Some(Duration::from_millis(30)));
                if let Err(e) =
                    tx.update_columns(tid, r1[0], &[(ColumnId::new(1), Value::Int64(999))])
                {
                    assert!(is_expected_err(&e), "t1 update_columns err: {e:?}");
                    tx.abort();
                    return;
                }
                if let Err(e) = tx.lock_row(tid, r1[1], LockMode::Update, LockWait::NoWait) {
                    assert!(is_expected_err(&e), "t1 update lock err: {e:?}");
                }
                if let Err(e) = tx.commit() {
                    assert!(is_expected_err(&e), "t1 commit err: {e:?}");
                }
            });

            // T2: takes KeyShare -> Share immediate upgrade on row 0, then requests NoKeyUpdate
            //     on row 2 and advances the clock so any timed waits terminate cleanly.
            let e2 = Arc::clone(&engine);
            let r2 = Arc::clone(&rids);
            let c2 = clock.clone();
            let h2 = thread::spawn(move || {
                let mut tx = e2.begin();
                tx.set_lock_timeout(Some(Duration::from_millis(30)));
                if let Err(e) = tx.lock_row(tid, r2[0], LockMode::KeyShare, LockWait::NoWait) {
                    assert!(is_expected_err(&e), "t2 ks err: {e:?}");
                }
                if let Err(e) = tx.lock_row(tid, r2[0], LockMode::Share, LockWait::NoWait) {
                    assert!(is_expected_err(&e), "t2 share upgrade err: {e:?}");
                }
                if let Err(e) = tx.lock_row(tid, r2[2], LockMode::NoKeyUpdate, LockWait::SkipLocked)
                {
                    assert!(is_expected_err(&e), "t2 nku err: {e:?}");
                }
                c2.advance(Duration::from_millis(50));
                tx.abort();
            });

            h0.join().unwrap();
            h1.join().unwrap();
            h2.join().unwrap();

            assert!(!engine.poisoned());
            assert!(
                engine.inner_row_locks_is_empty(),
                "RowLockTable must drain completely after 4-mode Shuttle schedule"
            );
        },
        40,
    );
}

/// Exercises `commit_with_ddl_chunked` + `publish_chunked_ddl_unlocked` racing concurrent
/// ordinary DML commits on an unrelated table AND concurrent read-only snapshot readers.
/// Verifies zero deadlocks, atomic catalog+data visibility (readers never observe the new
/// table without its full row set), and exact crash-recovery parity.
#[test]
fn shuttle_chunked_ddl_publish_interleaved_with_ordinary_commits_and_readers() {
    use rizzdb_core::{IndexKind, ObjectName, TableConstraints};

    check_pct(
        "shuttle_chunked_ddl_publish_interleaved_with_ordinary_commits_and_readers",
        2,
        24,
        || {
            let vfs = SimVfs::new(0x47C4_D110);
            let mut cfg = lsm_config(LsmConfig {
                memory_budget: 2 << 20,
                ..LsmConfig::standard()
            });
            // Small spill threshold so the staged-DDL transaction spills and commits via
            // `KIND_TXN_CHUNK` + `KIND_CATALOG_AND_COMMIT` v2 (`publish_chunked_ddl_unlocked`).
            cfg.write_set_spill_bytes = 256;
            let engine = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
            let (t_other, _) = engine.create_table(kv_table("other_kv")).unwrap();

            // Thread 1: stages CREATE TABLE + secondary index + 40 spilled inserts AND stages a
            // new BITMAP index on existing table `t_other` (which Thread 2 is concurrently
            // inserting into during `publish_chunked_ddl_unlocked`).
            let e_ddl = Arc::clone(&engine);
            let h_ddl = thread::spawn(move || {
                let mut tx = e_ddl.begin();
                let st = tx
                    .create_table_with_unique_indexes(
                        kv_table("chunked_ddl_tbl"),
                        None,
                        TableConstraints::default(),
                        vec![],
                        false,
                    )
                    .unwrap()
                    .unwrap();
                tx.create_index_def(
                    "chunked_ddl_tbl_v_idx",
                    st,
                    IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], false),
                    false,
                )
                .unwrap();
                tx.create_index_def(
                    "other_kv_v_bmp",
                    t_other,
                    IndexKind::Bitmap {
                        columns: vec![rizzdb_core::BitmapColumn {
                            column: ColumnId::new(1),
                            bands: None,
                        }],
                    },
                    false,
                )
                .unwrap();
                for k in 0..40_i64 {
                    tx.insert(st, kv_row(k, k * 10)).unwrap();
                }
                tx.commit().unwrap();
            });

            // Thread 2: concurrent ordinary DML commits on `t_other` (racing `other_kv_v_bmp`).
            let e_ord = Arc::clone(&engine);
            let h_ord = thread::spawn(move || {
                for k in 100..104_i64 {
                    let mut tx = e_ord.begin();
                    tx.insert(t_other, kv_row(k, 777)).unwrap();
                    tx.commit().unwrap();
                }
            });

            // Thread 3: concurrent snapshot readers checking atomic visibility of catalog + data.
            let e_read = Arc::clone(&engine);
            let h_read = thread::spawn(move || {
                let mut prev_other = 0usize;
                for _ in 0..8 {
                    let ro = e_read.begin_read_only();
                    let other_rows = scan_tx(&ro, t_other);
                    assert!(
                        other_rows.len() >= prev_other,
                        "other_kv snapshot regressed"
                    );
                    prev_other = other_rows.len();
                    if let Ok(tid) = ro.table(&ObjectName::in_public("chunked_ddl_tbl")) {
                        let rows = scan_tx(&ro, tid);
                        assert_eq!(
                            rows.len(),
                            40,
                            "torn visibility: reader saw chunked_ddl_tbl with {} rows instead of 40",
                            rows.len()
                        );
                        for k in 0..40_i64 {
                            assert_eq!(rows.get(&k), Some(&(k * 10)));
                        }
                    }
                    drop(ro);
                    shuttle::thread::yield_now();
                }
            });

            h_ddl.join().unwrap();
            h_ord.join().unwrap();
            h_read.join().unwrap();

            assert!(!engine.poisoned());
            let ro = engine.begin_read_only();
            let ddl_tid = ro.table(&ObjectName::in_public("chunked_ddl_tbl")).unwrap();
            let bmp_id = ro.index("public", "other_kv_v_bmp").unwrap();
            let bmp_hits = ro.index_lookup(bmp_id, &Value::Int64(777)).unwrap();
            drop(ro);
            let live_ddl = scan_kv(&engine.inner, ddl_tid);
            let live_other = scan_kv(&engine.inner, t_other);
            assert_eq!(live_ddl.len(), 40);
            assert_eq!(live_other.len(), 4);
            assert_eq!(
                bmp_hits.len(),
                4,
                "other_kv_v_bmp missed concurrent ordinary inserts during chunked DDL publish"
            );

            // Crash and reopen: WAL v2 replay must match live state identically.
            let crashed = vfs.crash(0xD110);
            let recovered = Engine::open(shared(&crashed), cfg).unwrap();
            let rec_tid = recovered
                .begin_read_only()
                .table(&ObjectName::in_public("chunked_ddl_tbl"))
                .unwrap();
            assert_eq!(scan_kv(&recovered, rec_tid), live_ddl);
            assert_eq!(scan_kv(&recovered, t_other), live_other);
        },
    );
}
