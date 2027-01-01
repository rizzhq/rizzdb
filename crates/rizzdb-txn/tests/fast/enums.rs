//! Integration tests for user-defined `ENUM` catalog, transactional DDL, `Lsm`+`Column` storage,
//! PK & ordered secondary indexes, `SimVfs` crash recovery + checkpoint + ID non-reuse, and
//! online/offline `VERIFY` (`docs/internals/sql-and-types.md`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::ops::Bound;
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ArrayElemType, ArrayVal, ColumnDef, ColumnId, DataType, EnumPlacement, Error, KeyRange, Row,
    TableConstraints, TableDefInput, Value, ValueRange, ViewDef, ViewDep,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, VerifyOptions};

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
fn transactional_enum_ddl_savepoint_and_rollback() {
    let vfs = Arc::new(SimVfs::new(101));
    let engine = Engine::create(vfs, config(RowStorage::Lsm)).unwrap();

    // Full rollback (dropping uncommitted txn) discards CREATE TYPE.
    {
        let mut tx = engine.begin();
        let eid = tx
            .create_enum(
                &rizzdb_core::ObjectName::in_public("priority"),
                &["high", "medium", "low"],
            )
            .unwrap();
        assert_eq!(
            tx.enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
                .unwrap()
                .id,
            eid
        );
        drop(tx);
    }
    assert!(
        engine
            .begin()
            .enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
            .is_none()
    );

    // Commit CREATE TYPE, then verify savepoint rollback of ADD VALUE / RENAME VALUE / RENAME.
    let (prio_id, _) = engine
        .create_enum(
            &rizzdb_core::ObjectName::in_public("priority"),
            &["high", "medium", "low"],
        )
        .unwrap();
    let prio_def = engine.begin().enum_def(prio_id).unwrap();
    {
        let mut tx = engine.begin();
        let sp1 = tx.savepoint();
        let added = tx
            .alter_enum_add_value(
                &rizzdb_core::ObjectName::in_public("priority"),
                "urgent",
                EnumPlacement::Before("high".into()),
                false,
            )
            .unwrap();
        assert!(added);
        assert_eq!(
            tx.enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
                .unwrap()
                .labels
                .len(),
            4
        );

        let sp2 = tx.savepoint();
        tx.alter_enum_rename_value(
            &rizzdb_core::ObjectName::in_public("priority"),
            "low",
            "trivial",
        )
        .unwrap();
        tx.alter_enum_rename(&rizzdb_core::ObjectName::in_public("priority"), "prio")
            .unwrap();
        assert!(
            tx.enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
                .is_none()
        );
        assert_eq!(
            tx.enum_by_name(&rizzdb_core::ObjectName::in_public("prio"))
                .unwrap()
                .sort_order_of("trivial"),
            prio_def.sort_order_of("low")
        );

        // Roll back to sp2: restores name "priority" and label "low", keeps "urgent".
        tx.rollback_to(sp2);
        let after_sp2 = tx
            .enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
            .unwrap();
        assert_eq!(after_sp2.labels.len(), 4);
        assert_eq!(after_sp2.labels[0].name, "urgent");
        assert!(after_sp2.sort_order_of("low").is_some());
        assert!(
            tx.enum_by_name(&rizzdb_core::ObjectName::in_public("prio"))
                .is_none()
        );

        // Roll back to sp1: discards "urgent" too.
        tx.rollback_to(sp1);
        let after_sp1 = tx
            .enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
            .unwrap();
        assert_eq!(after_sp1.labels.len(), 3);
        assert_eq!(after_sp1.labels[0].name, "high");

        // IF NOT EXISTS on existing label is a clean no-op.
        assert!(
            !tx.alter_enum_add_value(
                &rizzdb_core::ObjectName::in_public("priority"),
                "high",
                EnumPlacement::End,
                true
            )
            .unwrap()
        );
        // Apply a committed ADD VALUE + RENAME VALUE.
        assert!(
            tx.alter_enum_add_value(
                &rizzdb_core::ObjectName::in_public("priority"),
                "backlog",
                EnumPlacement::End,
                false
            )
            .unwrap()
        );
        tx.alter_enum_rename_value(
            &rizzdb_core::ObjectName::in_public("priority"),
            "medium",
            "normal",
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let snap = engine.begin();
    let final_def = snap
        .enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
        .unwrap();
    assert_eq!(final_def.id, prio_id);
    assert_eq!(
        final_def
            .labels
            .iter()
            .map(|l| l.name.as_str())
            .collect::<Vec<_>>(),
        vec!["high", "normal", "low", "backlog"]
    );
}

#[test]
fn drop_enum_and_drop_schema_restrict_cascade() {
    let vfs = Arc::new(SimVfs::new(102));
    let engine = Engine::create(vfs, config(RowStorage::Lsm)).unwrap();

    // Schema with an enum + dependent table column + array column + dependent view.
    {
        let mut tx = engine.begin();
        tx.create_schema("app", false).unwrap();
        let e_status = tx
            .create_enum(
                &rizzdb_core::ObjectName::new("app", "status"),
                &["open", "closed"],
            )
            .unwrap();
        let e_tag = tx
            .create_enum(&rizzdb_core::ObjectName::new("app", "tag"), &["a", "b"])
            .unwrap();

        let _tid = tx
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: rizzdb_core::ObjectName::new("app", "items"),
                    columns: vec![
                        col("id", DataType::Int64, false),
                        col("st", DataType::Enum(e_status), true),
                        col("tags", DataType::Array(ArrayElemType::Enum(e_tag)), true),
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
        tx.create_view(
            ViewDef {
                name: rizzdb_core::ObjectName::new("app", "v_status"),
                sql: "SELECT 'open'::app.status".to_owned(),
                columns: vec![("s".to_owned(), DataType::Enum(e_status))],
                deps: vec![ViewDep::Enum { id: e_status }],
            },
            false,
        )
        .unwrap();
        tx.commit().unwrap();
    }

    // DROP TYPE RESTRICT fails when referenced by a column or view.
    let err_status = engine
        .drop_enum(&rizzdb_core::ObjectName::new("app", "status"), false, false)
        .unwrap_err();
    assert!(matches!(
        err_status,
        Error::DependentObjectsStillExist { .. }
    ));
    let err_tag = engine
        .drop_enum(&rizzdb_core::ObjectName::new("app", "tag"), false, false)
        .unwrap_err();
    assert!(matches!(err_tag, Error::DependentObjectsStillExist { .. }));

    // DROP TYPE IF EXISTS on missing enum returns Ok(None).
    assert!(
        engine
            .drop_enum(
                &rizzdb_core::ObjectName::new("app", "no_such_enum"),
                true,
                false
            )
            .unwrap()
            .is_none()
    );

    // DROP TYPE CASCADE drops dependent views and non-PK columns cleanly.
    assert!(
        engine
            .drop_enum(&rizzdb_core::ObjectName::new("app", "status"), false, true)
            .unwrap()
            .is_some()
    );
    {
        let tx = engine.begin();
        assert!(
            tx.enum_by_name(&rizzdb_core::ObjectName::new("app", "status"))
                .is_none()
        );
        assert!(
            tx.view(&rizzdb_core::ObjectName::new("app", "v_status"))
                .is_none()
        );
        let tid = tx
            .table(&rizzdb_core::ObjectName::new("app", "items"))
            .unwrap();
        let tdef = tx.table_def(tid).unwrap();
        assert!(tdef.is_dropped(ColumnId::new(1)));
        assert!(!tdef.is_dropped(ColumnId::new(2)));
    }

    // DROP TYPE CASCADE fails cleanly without mutating state if referenced by a PK column.
    let (pk_enum, _) = engine
        .create_enum(&rizzdb_core::ObjectName::in_public("pk_enum"), &["x", "y"])
        .unwrap();
    engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("pk_tab"),
            columns: vec![col("k", DataType::Enum(pk_enum), false)],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    assert!(
        engine
            .drop_enum(&rizzdb_core::ObjectName::in_public("pk_enum"), false, true)
            .is_err()
    );
    assert!(
        engine
            .begin()
            .enum_by_name(&rizzdb_core::ObjectName::in_public("pk_enum"))
            .is_some()
    );

    // DROP SCHEMA RESTRICT fails when schema still contains tables/enums; CASCADE drops all.
    let err_schema = {
        let mut tx = engine.begin();
        tx.drop_schema("app", false, false).unwrap_err()
    };
    assert!(matches!(
        err_schema,
        Error::DependentObjectsStillExist { .. }
    ));

    {
        let mut tx = engine.begin();
        assert!(tx.drop_schema("app", false, true).unwrap());
        tx.commit().unwrap();
    }
    let tx = engine.begin();
    assert!(!tx.schema_exists("app"));
    assert!(
        tx.enum_by_name(&rizzdb_core::ObjectName::new("app", "tag"))
            .is_none()
    );
    assert!(
        tx.table(&rizzdb_core::ObjectName::new("app", "items"))
            .is_err()
    );
}

#[test]
fn enum_lsm_and_column_storage_pk_ordered_index_and_evolution_without_rewrite() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(200));
        let engine = Engine::create(vfs, config(storage)).unwrap();

        // Definition order: high < medium < low (intentionally NOT lexicographic!).
        let (eid, _) = engine
            .create_enum(
                &rizzdb_core::ObjectName::in_public("priority"),
                &["high", "medium", "low"],
            )
            .unwrap();
        let prio = engine.begin().enum_def(eid).unwrap();
        let v_high = prio.parse_value("high").unwrap();
        let v_med = prio.parse_value("medium").unwrap();
        let v_low = prio.parse_value("low").unwrap();

        // Table 1: Enum as PK component + Enum array column.
        let (t_pk, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("by_prio"),
                columns: vec![
                    col("prio", DataType::Enum(eid), false),
                    col("id", DataType::Int64, false),
                    col("tags", DataType::Array(ArrayElemType::Enum(eid)), true),
                ],
                primary_key: vec![ColumnId::ZERO, ColumnId::new(1)],
            })
            .unwrap();

        // Table 2: Int64 PK + Enum secondary ordered index.
        let (t_idx, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("tasks"),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("prio", DataType::Enum(eid), true),
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let (idx_prio, _) = engine
            .create_ordered_index_ready(
                "idx_tasks_prio",
                t_idx,
                vec![ColumnId::new(1)],
                false,
                Duration::from_secs(5),
            )
            .unwrap();

        let arr_hm = Value::Array(
            ArrayVal::from_values(
                ArrayElemType::Enum(eid),
                &[2],
                &[1],
                &[v_high.clone(), v_med.clone()],
            )
            .unwrap(),
        );

        {
            let mut tx = engine.begin();
            tx.insert(
                t_pk,
                Row::new(vec![v_low.clone(), Value::Int64(1), Value::Null]),
            )
            .unwrap();
            tx.insert(
                t_pk,
                Row::new(vec![v_high.clone(), Value::Int64(2), arr_hm.clone()]),
            )
            .unwrap();
            tx.insert(
                t_pk,
                Row::new(vec![v_med.clone(), Value::Int64(3), Value::Null]),
            )
            .unwrap();

            tx.insert(t_idx, Row::new(vec![Value::Int64(10), v_low.clone()]))
                .unwrap();
            tx.insert(t_idx, Row::new(vec![Value::Int64(20), v_high.clone()]))
                .unwrap();
            tx.insert(t_idx, Row::new(vec![Value::Int64(30), v_med.clone()]))
                .unwrap();
            tx.commit().unwrap();
        }

        // Flush to disk so Column storage exercises on-disk column runs & zone maps!
        engine.checkpoint().unwrap();

        // Verify PK range scan returns definition order: high (id=2), medium (id=3), low (id=1).
        {
            let tx = engine.begin();
            let pk_rows = tx.scan_range(t_pk, &KeyRange::all()).unwrap();
            let ids: Vec<i64> = pk_rows
                .iter()
                .map(|(_, r)| r.values()[1].as_i64().unwrap())
                .collect();
            assert_eq!(
                ids,
                vec![2, 3, 1],
                "storage={storage:?} PK definition order"
            );
            assert_eq!(pk_rows[0].1.values()[2], arr_hm);

            // Secondary ordered index range [high..=medium] returns ids [20, 30] (not 'low'!).
            let idx_col = [rizzdb_core::IndexColumn {
                data_type: DataType::Enum(eid),
                nullable: true,
                desc: false,
            }];
            let idx_range = KeyRange {
                lower: Bound::Included(
                    rizzdb_core::Key::encode_index_prefix(&idx_col, std::slice::from_ref(&v_high))
                        .unwrap(),
                ),
                upper: Bound::Excluded(
                    rizzdb_core::Key::encode_index_prefix(&idx_col, std::slice::from_ref(&v_med))
                        .unwrap()
                        .succ()
                        .unwrap(),
                ),
            };
            let idx_rows = tx.index_range(idx_prio, &idx_range, None).unwrap();
            let idx_ids: Vec<i64> = idx_rows
                .iter()
                .map(|(_, r)| r.values()[0].as_i64().unwrap())
                .collect();
            assert_eq!(
                idx_ids,
                vec![20, 30],
                "storage={storage:?} ordered index definition-order range"
            );

            // Filtered column scan exercises zone-map pruning on Enum column.
            let col_filter = [ValueRange {
                column: ColumnId::new(1),
                lower: Bound::Included(v_med.clone()),
                upper: Bound::Included(v_low.clone()),
            }];
            let cols = [ColumnId::ZERO, ColumnId::new(1)];
            let mut filtered_ids = Vec::new();
            let mut stream = tx
                .table_columns_filtered(t_idx, &cols, &col_filter, &[])
                .unwrap();
            while let Some(batch) = stream.next().transpose().unwrap() {
                for row_i in 0..batch.len() {
                    let p = batch.columns[1].get(row_i);
                    if p >= v_med && p <= v_low {
                        filtered_ids.push(batch.columns[0].get(row_i).as_i64().unwrap());
                    }
                }
            }
            filtered_ids.sort();
            assert_eq!(
                filtered_ids,
                vec![10, 30],
                "storage={storage:?} filtered scan"
            );
        }

        // Evolve enum WITHOUT rewriting existing rows:
        // ADD VALUE 'urgent' BEFORE 'high' (0 / negative sort_order)
        // ADD VALUE 'critical' AFTER 'high' (midpoint between high and medium)
        // RENAME VALUE 'low' TO 'trivial' (same sort_order)
        engine
            .alter_enum_add_value(
                &rizzdb_core::ObjectName::in_public("priority"),
                "urgent",
                EnumPlacement::Before("high".into()),
                false,
            )
            .unwrap();
        engine
            .alter_enum_add_value(
                &rizzdb_core::ObjectName::in_public("priority"),
                "critical",
                EnumPlacement::After("high".into()),
                false,
            )
            .unwrap();
        engine
            .alter_enum_rename_value(
                &rizzdb_core::ObjectName::in_public("priority"),
                "low",
                "trivial",
            )
            .unwrap();

        let evolved = engine
            .begin()
            .enum_by_name(&rizzdb_core::ObjectName::in_public("priority"))
            .unwrap();
        let v_urgent = evolved.parse_value("urgent").unwrap();
        let v_crit = evolved.parse_value("critical").unwrap();
        let v_trivial = evolved.parse_value("trivial").unwrap();
        assert_eq!(
            v_trivial, v_low,
            "RENAME VALUE preserves existing sort_order"
        );

        {
            let mut tx = engine.begin();
            tx.insert(
                t_pk,
                Row::new(vec![v_urgent.clone(), Value::Int64(4), Value::Null]),
            )
            .unwrap();
            tx.insert(
                t_pk,
                Row::new(vec![v_crit.clone(), Value::Int64(5), Value::Null]),
            )
            .unwrap();
            tx.insert(t_idx, Row::new(vec![Value::Int64(40), v_urgent.clone()]))
                .unwrap();
            tx.insert(t_idx, Row::new(vec![Value::Int64(50), v_crit.clone()]))
                .unwrap();
            tx.commit().unwrap();
        }

        // Verify full definition order after evolution: urgent(4), high(2), critical(5), medium(3), trivial(1).
        let tx = engine.begin();
        let pk_ids: Vec<i64> = tx
            .scan_range(t_pk, &KeyRange::all())
            .unwrap()
            .into_iter()
            .map(|(_, r)| r.values()[1].as_i64().unwrap())
            .collect();
        assert_eq!(
            pk_ids,
            vec![4, 2, 5, 3, 1],
            "storage={storage:?} PK order after ADD VALUE BEFORE/AFTER + RENAME VALUE"
        );

        let idx_ids: Vec<i64> = tx
            .index_range(idx_prio, &KeyRange::all(), None)
            .unwrap()
            .into_iter()
            .map(|(_, r)| r.values()[0].as_i64().unwrap())
            .collect();
        assert_eq!(
            idx_ids,
            vec![40, 20, 50, 30, 10],
            "storage={storage:?} secondary index order after evolution"
        );
    }
}

#[test]
fn enum_simvfs_crash_recovery_checkpoint_id_non_reuse_and_verify() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(303));
        let (first_id, second_id, tid, v_keep) = {
            let engine = Engine::create(vfs.clone(), config(storage)).unwrap();
            let (e1_id, _) = engine
                .create_enum(
                    &rizzdb_core::ObjectName::in_public("temp_enum"),
                    &["a", "b"],
                )
                .unwrap();
            let (e2_id, _) = engine
                .create_enum(
                    &rizzdb_core::ObjectName::in_public("keep_enum"),
                    &["first", "second"],
                )
                .unwrap();
            let e2 = engine.begin().enum_def(e2_id).unwrap();
            engine
                .drop_enum(
                    &rizzdb_core::ObjectName::in_public("temp_enum"),
                    false,
                    false,
                )
                .unwrap();

            let (tid, _) = engine
                .create_table(TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("ev"),
                    columns: vec![
                        col("id", DataType::Int64, false),
                        col("k", DataType::Enum(e2_id), false),
                    ],
                    primary_key: vec![ColumnId::ZERO],
                })
                .unwrap();
            engine
                .create_ordered_index_ready(
                    "idx_ev_k",
                    tid,
                    vec![ColumnId::new(1)],
                    false,
                    Duration::from_secs(5),
                )
                .unwrap();
            let v_keep = e2.parse_value("first").unwrap();
            let mut tx = engine.begin();
            tx.insert(tid, Row::new(vec![Value::Int64(1), v_keep.clone()]))
                .unwrap();
            tx.commit().unwrap();

            engine.checkpoint().unwrap();

            // Online VERIFY before crash/reopen.
            let online = engine.verify(VerifyOptions::default()).unwrap();
            assert!(
                online.findings.is_empty(),
                "storage={storage:?} online verify before reopen: {:?}",
                online.findings
            );

            // Mutate enum in WAL after checkpoint without another checkpoint to test WAL replay too.
            engine
                .alter_enum_add_value(
                    &rizzdb_core::ObjectName::in_public("keep_enum"),
                    "zero",
                    EnumPlacement::Before("first".into()),
                    false,
                )
                .unwrap();
            (e1_id, e2_id, tid, v_keep)
        };

        // Reopen from SimVfs: verifies checkpoint + WAL replay + ID non-reuse.
        let engine = Engine::open(vfs.clone(), config(storage)).unwrap();
        {
            let tx = engine.begin();
            assert!(
                tx.enum_by_name(&rizzdb_core::ObjectName::in_public("temp_enum"))
                    .is_none()
            );
            let keep = tx
                .enum_by_name(&rizzdb_core::ObjectName::in_public("keep_enum"))
                .unwrap();
            assert_eq!(keep.id, second_id);
            assert_eq!(
                keep.labels
                    .iter()
                    .map(|l| l.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["zero", "first", "second"]
            );
            let rows = tx.scan(tid).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.values()[1], v_keep);
        }

        // Newly created enum MUST NOT reuse dropped `first_id` or existing `second_id`.
        let (e3_id, _) = engine
            .create_enum(&rizzdb_core::ObjectName::in_public("after_reopen"), &["ok"])
            .unwrap();
        assert!(e3_id.get() > second_id.get());
        assert_ne!(e3_id, first_id);

        // Online VERIFY after reopen.
        let online_after = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            online_after.findings.is_empty(),
            "storage={storage:?} online verify after reopen: {:?}",
            online_after.findings
        );
        drop(engine);

        // Offline VERIFY on the persisted VFS.
        let offline =
            Engine::verify_offline(vfs, config(storage), VerifyOptions::default()).unwrap();
        assert!(
            offline.findings.is_empty(),
            "storage={storage:?} offline verify: {:?}",
            offline.findings
        );
    }
}
