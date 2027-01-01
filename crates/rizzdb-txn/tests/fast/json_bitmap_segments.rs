//! End-to-end integration tests for manifest-registered segmented JSON path bitmap indexes
//! (`ADR-0083`, `docs/internals/indexes-and-segments.md`): >256 distinct paths with bounded resident delta memory, delta/base
//! merge policy, native 64-bit `RowId`s, WAL-tail-only crash recovery across all three row
//! storages, MVCC historical dirty rechecks across flushes and merges, online backup/restore,
//! `DROP INDEX` segment retirement, and `IndexVsScanOracle` parity.

#![allow(clippy::unwrap_used)]

use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Json, Row, TableDefInput, Value, ValueRange};
use rizzdb_log::files::{FileKind, file_name};
use rizzdb_log::manifest::RepKey;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::testing::{check_engine_indexes_vs_scan, check_txn_indexes_vs_scan};
use rizzdb_txn::{
    BackupOptions, Engine, EngineConfig, JsonBitmapPred, LsmConfig, Maintenance, RowStorage, Step,
};

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn docs_table() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("docs"),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "specs".to_owned(),
                data_type: DataType::Json,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn tiny_cfg(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        maintenance: Maintenance::Manual,
        lsm: LsmConfig {
            memory_budget: 512 << 10,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(32 << 10),
        ..EngineConfig::default()
    }
}

/// Removes the legacy 256-path and 32 MiB resident caps: >320 distinct JSON paths flush into
/// `.seg` files, merge within the 4-delta bound, base-merge past 2%, stay memory-bounded, and
/// match table scans on every path (including paths past 256).
#[test]
fn json_segments_exceed_old_256_path_cap_and_stay_memory_bounded() {
    let vfs = SimVfs::new(0x4B8A_0001);
    let e = Engine::create(shared(&vfs), tiny_cfg(RowStorage::Lsm)).unwrap();
    let (t, _) = e.create_table(docs_table()).unwrap();

    // Seed 320 rows covering 320 distinct JSON paths (`p000`..`p319`), well above the old 256 cap.
    {
        let mut tx = e.begin();
        for id in 0..320i64 {
            let j = Json::parse(&format!(
                r#"{{"p{id:03}":"v{id}","band":{},"score":{}}}"#,
                id % 8,
                (id % 10) * 10
            ))
            .unwrap();
            tx.insert(t, Row::new(vec![Value::Int64(id), Value::Json(j)]))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let (idx, _) = e
        .create_json_bitmap_index("docs_specs", t, ColumnId::new(1))
        .unwrap();
    let initial = e.current_manifest().index_segments[&idx].clone();
    assert!(
        initial.base.is_some(),
        "CREATE JSON BITMAP INDEX builds initial base .seg"
    );
    assert!(initial.deltas.is_empty());
    assert!(
        !vfs.list().unwrap().iter().any(|n| n.ends_with(".jbm")),
        "segmented JSON bitmap index must not write legacy .jbm files"
    );

    // 5 small commits + checkpoints -> stays within `<= 4` deltas (delta-to-delta merge).
    for step in 0..5i64 {
        let id = 320 + step;
        let mut tx = e.begin();
        let j = Json::parse(&format!(
            r#"{{"p{id:03}":"v{id}","band":{},"score":{}}}"#,
            id % 8,
            (id % 10) * 10
        ))
        .unwrap();
        tx.insert(t, Row::new(vec![Value::Int64(id), Value::Json(j)]))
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
        "below 2% churn keeps original base segment"
    );

    // Push >2% updates + deletes (30 rows updated/deleted -> >> 2% of 325) to trigger base merge.
    {
        let mut tx = e.begin();
        for id in 0..25i64 {
            let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
            let j = Json::parse(&format!(
                r#"{{"p{id:03}":"updated{id}","band":9,"score":99.0}}"#
            ))
            .unwrap();
            tx.update(t, rid, Row::new(vec![Value::Int64(id), Value::Json(j)]))
                .unwrap();
        }
        for id in 25..30i64 {
            let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
            tx.delete(t, rid).unwrap();
        }
        tx.commit().unwrap();
    }
    e.checkpoint().unwrap();
    while e.maintain() == Step::Progress {}

    let after_base_merge = e.current_manifest().index_segments[&idx].clone();
    assert_ne!(
        after_base_merge.base, initial.base,
        "churn >2% must merge deltas into a new base segment"
    );
    assert!(
        after_base_merge.deltas.is_empty(),
        "base merge absorbs deltas, got {}",
        after_base_merge.deltas.len()
    );
    assert!(
        e.representation_bytes().json_bitmap <= 64 << 10,
        "resident JSON bitmap delta memory must stay strictly bounded, got {}",
        e.representation_bytes().json_bitmap
    );

    // Query paths beyond the old 256-path cap (`p300`, `p324`) and verify float/int coercion.
    let ro = e.begin_read_only();
    for path_id in [0i64, 150, 260, 300, 319, 324] {
        let expected_val = if path_id < 25 {
            format!("updated{path_id}")
        } else {
            format!("v{path_id}")
        };
        let path = format!("p{path_id:03}");
        let matched = ro
            .json_bitmap_eval(
                idx,
                &[JsonBitmapPred::Values {
                    path: &path,
                    values: &[Value::text(&expected_val)],
                }],
            )
            .unwrap();
        assert_eq!(matched.len(), 1, "path {path} must match 1 row");
    }
    // Float64 range [90.0, 99.0] matches both Int64(90) and Float64(99.0) across the base segment
    // via cross-type numeric coercion (`json_extract_typed(..., DataType::Float64)`).
    let coerced = ro
        .json_bitmap_eval(
            idx,
            &[JsonBitmapPred::Range {
                path: "score",
                target_type: DataType::Float64,
                range: &ValueRange {
                    column: ColumnId::new(1),
                    lower: Bound::Included(Value::float(90.0)),
                    upper: Bound::Included(Value::float(99.0)),
                },
            }],
        )
        .unwrap();
    // 25 updated rows have `score: 99.0`; rows 30..325 with id % 10 == 9 have `score: 90` (29 rows).
    assert_eq!(coerced.len(), 54);
    // DataType::Int64 (`JSON_INT`) strictly excludes float `99.0`.
    let int_only = ro
        .json_bitmap_eval(
            idx,
            &[JsonBitmapPred::Range {
                path: "score",
                target_type: DataType::Int64,
                range: &ValueRange {
                    column: ColumnId::new(1),
                    lower: Bound::Included(Value::Int64(99)),
                    upper: Bound::Included(Value::Int64(99)),
                },
            }],
        )
        .unwrap();
    assert_eq!(int_only.len(), 0);

    // Facet counts on `band` match exact post-update/delete counts with zero recheck fetches.
    let facet = ro
        .json_bitmap_facet_counts(idx, None, None, &[], &[], &["band".to_owned()])
        .unwrap();
    assert_eq!(facet.rows_fetched, 0);
    assert_eq!(facet.matched, 320);
    assert_eq!(
        facet.columns[0]
            .iter()
            .find(|(v, _)| *v == Value::Int64(9))
            .map(|(_, c)| *c),
        Some(25)
    );
    drop(ro);

    check_engine_indexes_vs_scan(&e, 1);
}

/// Native 64-bit `RowId`s (`> u32::MAX`) work directly inside JSON bitmap segments, delta merges,
/// MVCC historical snapshot dirty rechecks, and clean reopens with zero `u32` truncation.
#[test]
fn json_segments_native_64bit_row_ids_across_flush_merge_and_reopen() {
    let vfs = SimVfs::new(0x4B8A_0002);
    let e = Engine::create(shared(&vfs), tiny_cfg(RowStorage::Column)).unwrap();
    let (t, _) = e.create_table(docs_table()).unwrap();
    let (idx, _) = e
        .create_json_bitmap_index("docs_specs", t, ColumnId::new(1))
        .unwrap();

    // Insert 2 low 32-bit rows.
    {
        let mut tx = e.begin();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(1),
                Value::Json(Json::parse(r#"{"tier":"gold","k":10}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(2),
                Value::Json(Json::parse(r#"{"tier":"silver","k":20}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    // Advance sequence past `u32::MAX`.
    let high_base = u64::from(u32::MAX) + 500;
    e.test_advance_table_sequence(t, high_base).unwrap();

    let mut high_rids = Vec::new();
    {
        let mut tx = e.begin();
        for i in 0..4i64 {
            let tier = if i % 2 == 0 { "gold" } else { "silver" };
            let rid = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(10 + i),
                        Value::Json(
                            Json::parse(&format!(r#"{{"tier":"{tier}","k":{}}}"#, 30 + i * 10))
                                .unwrap(),
                        ),
                    ]),
                )
                .unwrap();
            assert!(rid.sequence >= high_base);
            high_rids.push(rid);
        }
        tx.commit().unwrap();
    }

    // Hold historical MVCC snapshot before mutating a 64-bit row and checkpointing.
    let hist = e.begin_read_only();

    {
        let mut tx = e.begin();
        tx.update(
            t,
            high_rids[0],
            Row::new(vec![
                Value::Int64(10),
                Value::Json(Json::parse(r#"{"tier":"platinum","k":99}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.delete(t, high_rids[1]).unwrap();
        tx.commit().unwrap();
    }
    e.checkpoint().unwrap();

    // Historical snapshot still sees the exact pre-mutation 64-bit rows via dirty recheck.
    check_txn_indexes_vs_scan(&hist, 2);
    let hist_gold = hist
        .json_bitmap_eval(
            idx,
            &[JsonBitmapPred::Values {
                path: "tier",
                values: &[Value::text("gold")],
            }],
        )
        .unwrap();
    assert!(
        hist_gold.contains(high_rids[0].sequence),
        "updated 64-bit row must still match gold in historical snapshot"
    );
    assert_eq!(hist_gold.len(), 3);
    drop(hist);

    // Current snapshot matches exact 64-bit RowIds with zero recheck fetches.
    check_engine_indexes_vs_scan(&e, 3);
    {
        let ro = e.begin_read_only();
        let plat = ro
            .json_bitmap_eval(
                idx,
                &[JsonBitmapPred::Values {
                    path: "tier",
                    values: &[Value::text("platinum")],
                }],
            )
            .unwrap();
        assert_eq!(plat.len(), 1);
        assert!(plat.contains(high_rids[0].sequence));

        let facet = ro
            .json_bitmap_facet_counts(idx, None, None, &[], &[], &["tier".to_owned()])
            .unwrap();
        assert_eq!(facet.rows_fetched, 0);
        assert_eq!(facet.matched, 5);
        assert_eq!(
            facet.columns[0],
            vec![
                (Value::text("gold"), 2),
                (Value::text("platinum"), 1),
                (Value::text("silver"), 2),
            ]
        );
    }

    e.close().unwrap();

    // Clean reopen loads the manifest-registered JSON `.seg` with zero rebuild and exact 64-bit IDs.
    let reopened = Engine::open(shared(&vfs), tiny_cfg(RowStorage::Column)).unwrap();
    let report = reopened.recovery_report().clone();
    assert!(
        report.derived_loaded.contains(&RepKey::Index(idx)),
        "reopen must load JSON bitmap index from manifest: {:?}",
        report.derived_loaded
    );
    assert!(
        report.derived_rebuilt.is_empty(),
        "reopen must not rebuild JSON bitmap index: {:?}",
        report.derived_rebuilt
    );
    check_engine_indexes_vs_scan(&reopened, 4);
}

/// Unclean crash replays only the WAL tail above `replay_from` with zero full rebuild, online
/// backup preserves JSON bitmap segments, and `DROP INDEX` retires `.seg` files at checkpoint,
/// verified across Reference, Lsm, and Column row storages.
#[test]
fn json_segments_crash_wal_tail_recovery_backup_and_drop_across_storages() {
    for (storage_i, storage) in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column]
        .into_iter()
        .enumerate()
    {
        let vfs = SimVfs::new(0x4B8A_0100 + storage_i as u64);
        let e = Engine::create(shared(&vfs), tiny_cfg(storage)).unwrap();
        let (t, _) = e.create_table(docs_table()).unwrap();
        let (idx, _) = e
            .create_json_bitmap_index("docs_specs", t, ColumnId::new(1))
            .unwrap();

        // Seed 60 rows and checkpoint to establish manifest-registered base/delta `.seg`.
        {
            let mut tx = e.begin();
            for id in 0..60i64 {
                let j = Json::parse(&format!(
                    r#"{{"cat":"c{}","price":{},"flag":{}}}"#,
                    id % 5,
                    (id % 12) * 50,
                    id % 2 == 0
                ))
                .unwrap();
                tx.insert(t, Row::new(vec![Value::Int64(id), Value::Json(j)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        e.checkpoint().unwrap();

        // Commit post-checkpoint WAL tail (inserts + updates + deletes), then simulate power loss.
        {
            let mut tx = e.begin();
            for id in 0..10i64 {
                let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
                let j = Json::parse(&format!(
                    r#"{{"cat":"tail","price":{},"flag":true}}"#,
                    id * 10
                ))
                .unwrap();
                tx.update(t, rid, Row::new(vec![Value::Int64(id), Value::Json(j)]))
                    .unwrap();
            }
            for id in 10..15i64 {
                let (rid, _) = tx.get_by_pk(t, &[Value::Int64(id)]).unwrap().unwrap();
                tx.delete(t, rid).unwrap();
            }
            for id in 60..70i64 {
                let j = Json::parse(&format!(
                    r#"{{"cat":"new","price":{},"flag":false}}"#,
                    id * 5
                ))
                .unwrap();
                tx.insert(t, Row::new(vec![Value::Int64(id), Value::Json(j)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        // Crash without closing or checkpointing.
        let crashed = vfs.crash(0x77 + storage_i as u64);
        drop(e);

        // Reopen must load the manifest-registered JSON `.seg` and replay ONLY the WAL tail.
        let recovered = Engine::open(shared(&crashed), tiny_cfg(storage)).unwrap();
        let report = recovered.recovery_report().clone();
        assert!(
            report.derived_loaded.contains(&RepKey::Index(idx)),
            "{storage:?}: crash recovery must load JSON bitmap from manifest: {:?}",
            report.derived_loaded
        );
        assert!(
            report.derived_rebuilt.is_empty(),
            "{storage:?}: crash recovery must not rebuild JSON bitmap: {:?}",
            report.derived_rebuilt
        );
        check_engine_indexes_vs_scan(&recovered, 10 + storage_i as u64);

        // Online backup + restore preserves manifest-registered JSON `.seg` files cleanly.
        let backup_vfs = SimVfs::new(0x4B8A_0200 + storage_i as u64);
        recovered
            .backup(shared(&backup_vfs), BackupOptions::default())
            .unwrap();
        let restored = Engine::open(shared(&backup_vfs), tiny_cfg(storage)).unwrap();
        assert!(
            restored
                .recovery_report()
                .derived_loaded
                .contains(&RepKey::Index(idx))
        );
        assert!(restored.recovery_report().derived_rebuilt.is_empty());
        check_engine_indexes_vs_scan(&restored, 20 + storage_i as u64);
        restored.close().unwrap();

        // `DROP INDEX` keeps `.seg` crash-safe until next checkpoint, then retires it.
        let seg_files: Vec<String> = recovered
            .current_manifest()
            .index_segments
            .get(&idx)
            .expect("json bitmap manifest entry")
            .segments()
            .map(|s| file_name(s.file.id, FileKind::IndexSegment))
            .collect();
        assert!(!seg_files.is_empty());
        recovered.drop_index(idx).unwrap();
        for name in &seg_files {
            assert!(
                crashed.exists(name).unwrap(),
                "{storage:?}: .seg {name} must stay crash-safe before next checkpoint"
            );
        }
        recovered.checkpoint().unwrap();
        for name in &seg_files {
            assert!(
                !crashed.exists(name).unwrap(),
                "{storage:?}: .seg {name} must be retired by checkpoint after DROP INDEX"
            );
        }
        assert!(
            !recovered
                .current_manifest()
                .index_segments
                .contains_key(&idx),
            "{storage:?}: manifest must remove dropped JSON bitmap entry"
        );
        recovered.close().unwrap();
    }
}

/// Commits to an unrelated table must never cause `NotCovered` on an unchanged JSON bitmap index,
/// and `overflow_any` transitions (e.g., key containing `.` updated to `{}`) remain exact for
/// historical MVCC snapshots.
#[test]
fn json_segments_cover_cross_table_commits_and_overflow_any_mvcc() {
    let vfs = SimVfs::new(0x4B8A_0300);
    let e = Engine::create(shared(&vfs), tiny_cfg(RowStorage::Lsm)).unwrap();
    let (t1, _) = e.create_table(docs_table()).unwrap();
    let (t2, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("other"),
            columns: vec![ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (idx, _) = e
        .create_json_bitmap_index("docs_specs", t1, ColumnId::new(1))
        .unwrap();

    // Insert one normal row and one overflow-only row (dotted key name).
    let overflow_rid = {
        let mut tx = e.begin();
        tx.insert(
            t1,
            Row::new(vec![
                Value::Int64(1),
                Value::Json(Json::parse(r#"{"k":"v1"}"#).unwrap()),
            ]),
        )
        .unwrap();
        let rid = tx
            .insert(
                t1,
                Row::new(vec![
                    Value::Int64(2),
                    Value::Json(Json::parse(r#"{"a.b":"dot"}"#).unwrap()),
                ]),
            )
            .unwrap();
        tx.commit().unwrap();
        rid
    };

    // Commit to an unrelated table `t2`: `visible_ts` advances past `idx.upper`.
    {
        let mut tx = e.begin();
        tx.insert(t2, Row::new(vec![Value::Int64(100)])).unwrap();
        tx.commit().unwrap();
    }

    // Fresh snapshot MUST still be covered by `idx` (never `NotCovered`).
    let snap = e.begin_read_only();
    let m = snap
        .json_bitmap_eval(
            idx,
            &[JsonBitmapPred::Values {
                path: "k",
                values: &[Value::text("v1")],
            }],
        )
        .unwrap();
    assert_eq!(m.len(), 1);
    let f = snap
        .json_bitmap_facet_counts(idx, None, None, &[], &[], &["k".to_owned()])
        .unwrap();
    assert_eq!(f.matched, 2);

    // Update overflow-only row to `{}` while `snap` is pinned; historical snapshot must still match.
    {
        let mut tx = e.begin();
        tx.update(
            t1,
            overflow_rid,
            Row::new(vec![
                Value::Int64(2),
                Value::Json(Json::parse("{}").unwrap()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    check_txn_indexes_vs_scan(&snap, 31);
    drop(snap);
    check_engine_indexes_vs_scan(&e, 32);
}
