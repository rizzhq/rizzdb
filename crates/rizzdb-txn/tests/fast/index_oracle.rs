//! Fast push-CI tests for the index-versus-scan oracle across all four index families
//! (ordered, bitmap/facet, JSON path bitmap, full-text) after simulated crashes, on pinned
//! older MVCC snapshots with dirty rows, and inside read-write transactions with uncommitted
//! writes.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    Bands, BitmapColumn, ColumnDef, ColumnId, DataType, Json, Row, TableDefInput, Value,
};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_txn::testing::{check_engine_indexes_vs_scan, check_txn_indexes_vs_scan};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, Maintenance, RowStorage};

fn catalog_table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("docs"),
        columns: vec![
            col("id", DataType::Int64, false),
            col("cat", DataType::Text, false),
            col("score", DataType::Int64, false),
            col("title", DataType::Text, true),
            col("meta", DataType::Json, true),
            col("opt_rank", DataType::Int64, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn make_row(
    id: i64,
    cat: &str,
    score: i64,
    title: &str,
    meta: Option<&str>,
    opt_rank: Option<i64>,
) -> Row {
    Row::new(vec![
        Value::Int64(id),
        Value::text(cat),
        Value::Int64(score),
        Value::text(title),
        meta.map_or(Value::Null, |m| Value::Json(Json::parse(m).unwrap())),
        opt_rank.map_or(Value::Null, Value::Int64),
    ])
}

fn cfg(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 4096,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            run_target_bytes: 8192,
            l0_trigger: 2,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(4096),
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    }
}

#[test]
fn all_four_index_families_match_scan_after_crash_snapshots_and_own_writes() {
    for (s_idx, storage) in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column]
        .into_iter()
        .enumerate()
    {
        let seed = 0x11a0_u64 + s_idx as u64;
        let vfs = SimVfs::new(seed);
        let engine = Engine::create(Arc::new(vfs.clone()), cfg(storage)).unwrap();
        let (t, _) = engine.create_table(catalog_table()).unwrap();

        // Populate initial rows with NULLs, multi-word phrases, and nested JSON scalars.
        {
            let mut tx = engine.begin();
            let cats = ["books", "audio", "gear", "tools"];
            let phrases = [
                "quantum ledger storage",
                "rustic ceramic kettle",
                "alpine summit compass",
                "quantum compass telemetry",
            ];
            let tiers = ["gold", "silver", "bronze"];
            for id in 0..48i64 {
                let c = cats[(id as usize) % cats.len()];
                let sc = (id * 17) % 100;
                let opt_rank = if id % 7 == 0 { None } else { Some(id * 11 + 3) };
                let title = format!("{} item{}", phrases[(id as usize) % phrases.len()], id % 9);
                let meta = if id % 5 == 0 {
                    None
                } else {
                    Some(format!(
                        r#"{{"tier":"{}","rating":{},"active":{},"nested":{{"code":"k{}"}}}}"#,
                        tiers[(id as usize) % tiers.len()],
                        (id * 13) % 50,
                        id % 2 == 0,
                        id % 6
                    ))
                };
                tx.insert(t, make_row(id, c, sc, &title, meta.as_deref(), opt_rank))
                    .unwrap();
            }
            tx.commit().unwrap();
        }

        // Create all four index families (including multi-col banded bitmap and DESC ordered).
        let (bmp_plain, _) = engine
            .create_index("docs_cat", t, ColumnId::new(1))
            .unwrap();
        let bands = Bands::new(
            DataType::Int64,
            vec![Value::Int64(25), Value::Int64(50), Value::Int64(75)],
        )
        .unwrap();
        let (bmp_multi, _) = engine
            .create_bitmap_index(
                "docs_cat_score",
                t,
                &[
                    BitmapColumn::plain(ColumnId::new(1)),
                    BitmapColumn {
                        column: ColumnId::new(2),
                        bands: Some(bands),
                    },
                ],
            )
            .unwrap();
        let (ord_asc, _) = engine
            .create_ordered_index(
                "docs_cat_opt_ord",
                t,
                vec![ColumnId::new(1), ColumnId::new(5)],
                false,
            )
            .unwrap();
        let (ord_desc, _) = engine
            .create_ordered_index_with_desc(
                "docs_opt_rank_desc",
                t,
                vec![ColumnId::new(5)],
                vec![true],
                true,
            )
            .unwrap();
        engine
            .create_fulltext_index("docs_fts", t, vec![ColumnId::new(3), ColumnId::new(4)])
            .unwrap();
        engine
            .create_json_bitmap_index("docs_jbm", t, ColumnId::new(4))
            .unwrap();

        let wait = Duration::from_secs(30);
        assert!(engine.wait_for_index(bmp_plain, engine.visible_ts(), wait));
        assert!(engine.wait_for_index(bmp_multi, engine.visible_ts(), wait));
        engine.wait_index_ready(ord_asc, wait).unwrap();
        engine.wait_index_ready(ord_desc, wait).unwrap();

        // Checkpoint so persisted state exists, then apply post-checkpoint mutations (updates,
        // patches, deletes, inserts) so WAL tail replay is exercised on crash recovery.
        engine.checkpoint().unwrap();

        {
            let mut tx = engine.begin();
            // Patch a row's cat, score, and JSON meta.
            let (rid3, _) = tx.get_by_pk(t, &[Value::Int64(3)]).unwrap().unwrap();
            tx.update_columns(
                t,
                rid3,
                &[
                    (ColumnId::new(1), Value::text("audio")),
                    (ColumnId::new(2), Value::Int64(88)),
                    (
                        ColumnId::new(4),
                        Value::Json(
                            Json::parse(r#"{"tier":"platinum","rating":49,"active":true}"#)
                                .unwrap(),
                        ),
                    ),
                ],
            )
            .unwrap();
            // Transition JSON -> NULL on row 4, NULL -> JSON on row 5, delete row 6.
            let (rid4, _) = tx.get_by_pk(t, &[Value::Int64(4)]).unwrap().unwrap();
            tx.update_columns(t, rid4, &[(ColumnId::new(4), Value::Null)])
                .unwrap();
            let (rid5, _) = tx.get_by_pk(t, &[Value::Int64(5)]).unwrap().unwrap();
            tx.update_columns(
                t,
                rid5,
                &[(
                    ColumnId::new(4),
                    Value::Json(
                        Json::parse(r#"{"tier":"gold","rating":7,"active":false}"#).unwrap(),
                    ),
                )],
            )
            .unwrap();
            let (rid6, _) = tx.get_by_pk(t, &[Value::Int64(6)]).unwrap().unwrap();
            tx.delete(t, rid6).unwrap();
            // Insert a brand-new row with a new phrase and JSON path.
            tx.insert(
                t,
                make_row(
                    100,
                    "gear",
                    60,
                    "velvet nebula sensor",
                    Some(r#"{"tier":"gold","rating":42,"active":true,"extra":"nova"}"#),
                    Some(55),
                ),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        // Simulate unclean crash and recover.
        drop(engine);
        let crashed = vfs.crash(seed ^ 0xbeef);
        let recovered = Engine::open(Arc::new(crashed), cfg(storage)).unwrap();

        // 1. Freshly recovered snapshot: every index matches full table scan.
        let stats = check_engine_indexes_vs_scan(&recovered, seed ^ 1);
        assert_eq!(stats.tables_checked, 1, "{storage:?}: {stats:?}");
        assert_eq!(stats.ordered_checked, 3, "{storage:?}: {stats:?}");
        assert_eq!(stats.bitmap_checked, 2, "{storage:?}: {stats:?}");
        assert_eq!(stats.json_bitmap_checked, 1, "{storage:?}: {stats:?}");
        assert_eq!(stats.fulltext_checked, 1, "{storage:?}: {stats:?}");
        assert!(stats.queries_checked >= 30, "{storage:?}: {stats:?}");

        // 2. Pin an older snapshot, mutate rows in a newer commit so every index holds dirty rows,
        // and verify BOTH the pinned older snapshot and the newer snapshot match full scan.
        let old_snap = recovered.begin_read_only();
        {
            let mut tx = recovered.begin();
            let (rid1, _) = tx.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap();
            tx.update(
                t,
                rid1,
                make_row(
                    1,
                    "books",
                    91,
                    "quantum summit lantern",
                    Some(r#"{"tier":"bronze","rating":33,"active":false}"#),
                    None,
                ),
            )
            .unwrap();
            let (rid2, _) = tx.get_by_pk(t, &[Value::Int64(2)]).unwrap().unwrap();
            tx.delete(t, rid2).unwrap();
            tx.insert(
                t,
                make_row(
                    101,
                    "tools",
                    12,
                    "alpine ceramic compass",
                    Some(r#"{"tier":"silver","rating":19,"active":true}"#),
                    Some(9),
                ),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let old_stats = check_txn_indexes_vs_scan(&old_snap, seed ^ 2);
        assert_eq!(old_stats.bitmap_checked, 2);
        assert_eq!(old_stats.json_bitmap_checked, 1);
        assert_eq!(old_stats.fulltext_checked, 1);
        assert_eq!(old_stats.ordered_checked, 3);
        drop(old_snap);

        let new_stats = check_engine_indexes_vs_scan(&recovered, seed ^ 3);
        assert_eq!(new_stats.fulltext_checked, 1);

        // 3. Uncommitted own writes inside a read-write transaction (insert, update, patch, delete)
        // must also agree with full scan across all four index families.
        let mut rw = recovered.begin();
        let (rid7, _) = rw.get_by_pk(t, &[Value::Int64(7)]).unwrap().unwrap();
        rw.update_columns(
            t,
            rid7,
            &[
                (ColumnId::new(1), Value::text("books")),
                (ColumnId::new(3), Value::text("velvet quantum relay")),
                (
                    ColumnId::new(4),
                    Value::Json(
                        Json::parse(r#"{"tier":"gold","rating":45,"active":true}"#).unwrap(),
                    ),
                ),
            ],
        )
        .unwrap();
        let (rid8, _) = rw.get_by_pk(t, &[Value::Int64(8)]).unwrap().unwrap();
        rw.delete(t, rid8).unwrap();
        rw.insert(
            t,
            make_row(
                102,
                "audio",
                44,
                "rustic nebula compass",
                Some(r#"{"tier":"platinum","rating":28,"active":true}"#),
                None,
            ),
        )
        .unwrap();
        let rw_stats = check_txn_indexes_vs_scan(&rw, seed ^ 4);
        assert_eq!(rw_stats.ordered_checked, 3);
        assert_eq!(rw_stats.bitmap_checked, 2);
        assert_eq!(rw_stats.json_bitmap_checked, 1);
        assert_eq!(rw_stats.fulltext_checked, 1);
    }
}
