//! Bounded open run files (docs/internals/memory-and-io.md): an engine keeps at most `LsmConfig::max_open_runs` run files
//! open; reads of the runs it closed reopen them, and every row stays readable, also after a
//! reopen of the database.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig};

const BOUND: usize = 3;

fn config() -> EngineConfig {
    EngineConfig {
        lsm: LsmConfig {
            max_open_runs: BOUND,
            ..LsmConfig::tiny()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn table(name: &str) -> TableDefInput {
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
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn rows(e: &Engine, t: TableId) -> Vec<Row> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| r)
        .collect()
}

fn point_reads(e: &Engine, tables: &[TableId]) {
    let tx = e.begin_read_only();
    for &t in tables {
        for k in (0..400).step_by(37) {
            let (_, row) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
            assert_eq!(row.values()[0], Value::Int64(k));
        }
    }
}

#[test]
fn reads_stay_correct_within_the_open_run_bound() {
    let vfs = SimVfs::new(7);
    let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let e = Engine::create(shared.clone(), config()).unwrap();
    let tables: Vec<TableId> = (0..4)
        .map(|i| e.create_table(table(&format!("t{i}"))).unwrap().0)
        .collect();
    for round in 0..3 {
        for &t in &tables {
            let mut tx = e.begin();
            for k in 0..400 {
                let row = Row::new(vec![Value::Int64(k), Value::text(&format!("r{round}-{k}"))]);
                match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                    Some((id, _)) => tx.update(t, id, row).unwrap(),
                    None => drop(tx.insert(t, row).unwrap()),
                }
            }
            tx.commit().unwrap();
        }
        e.maintain_storage();
    }
    e.checkpoint().unwrap();
    let runs = vfs
        .list()
        .unwrap()
        .iter()
        .filter(|n| n.ends_with(".run"))
        .count();
    assert!(runs > 2 * BOUND, "{runs} run files for a bound of {BOUND}");
    let expected: Vec<Vec<Row>> = tables.iter().map(|&t| rows(&e, t)).collect();
    point_reads(&e, &tables);
    let s = e.lsm_stats();
    assert!(s.open_run_files <= BOUND, "{s:?}");
    assert!(s.run_file_reopens > 0 && s.run_file_evictions > 0, "{s:?}");
    drop(e);

    let e = Engine::open(shared, config()).unwrap();
    for (&t, want) in tables.iter().zip(&expected) {
        assert_eq!(&rows(&e, t), want);
        assert_eq!(want.len(), 400);
    }
    point_reads(&e, &tables);
    assert!(e.lsm_stats().open_run_files <= BOUND);
}

#[test]
fn run_and_seg_files_share_unified_fd_cap_across_all_index_families() {
    let vfs = SimVfs::new(0xFA8E);
    let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let e = Engine::create(shared.clone(), config()).unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("items"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: false,
                },
                ColumnDef {
                    name: "title".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    // Seed initial rows, then create Bitmap, JsonBitmap, and Fulltext indexes.
    {
        let mut tx = e.begin();
        for id in 0..300i64 {
            let j = rizzdb_core::Json::parse(&format!(
                r#"{{"tier":"t{}","score":{}}}"#,
                id % 4,
                id % 10
            ))
            .unwrap();
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(&format!("cat{}", id % 5)),
                    Value::Json(j),
                    Value::text(&format!("alpha{id}")),
                    Value::text(&format!("common needle{}", id % 6)),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    e.maintain_storage();
    let (bm_idx, _) = e.create_index("items_cat_bm", t, ColumnId::new(1)).unwrap();
    let (jbm_idx, _) = e
        .create_json_bitmap_index("items_meta_jbm", t, ColumnId::new(2))
        .unwrap();
    let (_fts_idx, _) = e
        .create_fulltext_index("items_fts", t, vec![ColumnId::new(3), ColumnId::new(4)])
        .unwrap();

    // Write 3 small rounds (1 row each, < 2% of base so deltas stay unmerged) and checkpoint so
    // each of the 3 index families has 1 base + 3 delta `.seg` files (= 12 `.seg` files > 2*BOUND)
    // alongside multiple `.run` files.
    for round in 1..=3i64 {
        let mut tx = e.begin();
        let id = 1000 + round;
        let j =
            rizzdb_core::Json::parse(&format!(r#"{{"tier":"t{}","score":{}}}"#, id % 4, id % 10))
                .unwrap();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::text(&format!("cat{}", id % 5)),
                Value::Json(j),
                Value::text(&format!("round{round} item")),
                Value::text(&format!("common needle{}", id % 6)),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
        e.maintain_storage();
        e.checkpoint().unwrap();
    }

    let names = vfs.list().unwrap();
    let runs = names.iter().filter(|n| n.ends_with(".run")).count();
    let segs = names.iter().filter(|n| n.ends_with(".seg")).count();
    assert!(runs >= 1, "expected >= 1 .run file, got {runs}");
    assert!(
        segs >= 2 * BOUND,
        "expected >= {} .seg files across 3 families, got {segs}",
        2 * BOUND
    );

    let check_reads = |eng: &Engine| {
        let ro = eng.begin_read_only();
        let bm_facets = ro.facet_counts(bm_idx).unwrap();
        assert!(!bm_facets.is_empty(), "bitmap index must return facets");
        let tier_val = [Value::text("t0")];
        let jbm_hits = ro
            .json_bitmap_eval(
                jbm_idx,
                &[rizzdb_txn::JsonBitmapPred::Values {
                    path: "tier",
                    values: &tier_val,
                }],
            )
            .unwrap();
        assert!(
            !jbm_hits.is_empty(),
            "json bitmap index must return matches"
        );
        let fts_hits = ro.fts_search("items_fts", "needle0", None, 100).unwrap();
        assert!(fts_hits.total_hits > 0, "fts index must return matches");
        for k in [0i64, 50, 299, 1001, 1003] {
            let (_, row) = ro.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
            assert_eq!(row.values()[0], Value::Int64(k));
        }
        let s = eng.lsm_stats();
        assert!(
            s.open_run_files <= BOUND,
            "shared FilePool must keep open .run + .seg FDs <= {BOUND}: {s:?}"
        );
    };

    check_reads(&e);
    let stats_before = e.lsm_stats();
    assert!(
        stats_before.run_file_evictions > 0,
        "expected FilePool evictions across .run and .seg: {stats_before:?}"
    );
    drop(e);

    // Reopen and verify every .run and .seg family stays readable within the same FD cap.
    let reopened = Engine::open(shared, config()).unwrap();
    check_reads(&reopened);
    let stats_after = reopened.lsm_stats();
    assert!(stats_after.open_run_files <= BOUND, "{stats_after:?}");
}

#[test]
fn concurrent_spilled_txns_and_blobs_share_file_pool_fd_cap() {
    const BOUND: usize = 4;
    let vfs = SimVfs::new(4050);
    let shared: Arc<dyn Vfs> = Arc::new(vfs);
    let mut cfg = EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Lsm,
        lsm: LsmConfig {
            max_open_runs: BOUND,
            block_bytes: 512,
            run_target_bytes: 16 << 10,
            level_base_bytes: 32 << 10,
            ..LsmConfig::tiny()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        write_set_spill_bytes: 4 * 1024,
        inline_value_threshold: 64,
        ..EngineConfig::default()
    };
    cfg.durable.segment_size = 256 << 10;
    let e = Engine::create(shared, cfg).unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("blobs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "payload".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    // Commit 6 separate transactions each writing an out-of-row blob so multiple `.blb` files exist.
    for batch in 0..6i64 {
        let mut tx = e.begin();
        for j in 0..4i64 {
            let id = batch * 10 + j;
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(&format!("blob-{id}-{}", "b".repeat(256))),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        e.lsm_freeze(t).unwrap();
        e.lsm_flush(t).unwrap();
    }

    // Open 6 concurrent transactions that all spill write sets to disk simultaneously and read
    // both their own spilled writes and committed out-of-row blobs.
    let mut txns = Vec::new();
    for k in 0..6i64 {
        let mut tx = e.begin();
        for j in 0..30i64 {
            let id = 1_000 + k * 100 + j;
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(&format!("spill-{k}-{j}-{}", "s".repeat(200))),
                ]),
            )
            .unwrap();
        }
        txns.push(tx);
    }

    for (k, tx) in txns.iter().enumerate() {
        let own_id = 1_000 + (k as i64) * 100 + 15;
        let (_, own_row) = tx.get_by_pk(t, &[Value::Int64(own_id)]).unwrap().unwrap();
        assert_eq!(own_row.values()[0], Value::Int64(own_id));

        let committed_id = (k as i64) * 10;
        let (_, blob_row) = tx
            .get_by_pk(t, &[Value::Int64(committed_id)])
            .unwrap()
            .unwrap();
        assert_eq!(blob_row.values()[0], Value::Int64(committed_id));

        let s = e.lsm_stats();
        assert!(
            s.open_run_files <= BOUND,
            "shared FilePool must keep open .run + .blb + spill FDs <= {BOUND}: {s:?}"
        );
    }
    let stats = e.lsm_stats();
    assert!(
        stats.run_file_evictions > 0,
        "expected FilePool evictions across .run, .blb, and txn-spill files: {stats:?}"
    );
    drop(txns);
    e.close().unwrap();
}
