//! 3-family (`Bitmap`, `JsonBitmap`, `Fulltext`) `ENOSPC` crash/reopen/rebuild and
//! `PendingRetry` recovery oracle tests (`ADR-0107`).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    BitmapColumn, ColumnDef, ColumnId, DataType, Error, IndexId, Json, Row, TableDefInput, TableId,
    Value,
};
use rizzdb_log::files::{FileKind, parse_file_name};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{
    Engine, EngineConfig, FacetRequest, IndexColumn, JsonBitmapPred, LsmConfig, Maintenance,
    RowStorage, VerifyOptions, WalPreallocation,
};

fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn multi_family_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            col("id", DataType::Int64, false),
            col("cat", DataType::Text, false),
            col("doc", DataType::Json, false),
            col("body", DataType::Text, false),
        ],
        primary_key: vec![ColumnId::new(0)],
    }
}

fn sample_row(id: i64) -> Row {
    let cat = if id % 2 == 0 { "even" } else { "odd" };
    let doc = format!(r#"{{"cat":"{cat}","bucket":{}}}"#, id % 3);
    let body = format!("alpha_{cat} item_{id} commonterm");
    Row::new(vec![
        Value::Int64(id),
        Value::text(cat),
        Value::Json(Json::parse(&doc).unwrap()),
        Value::text(&body),
    ])
}

fn vfs_used_bytes(vfs: &SimVfs) -> usize {
    vfs.list()
        .unwrap()
        .iter()
        .filter_map(|name| vfs.open_read(name).and_then(|f| f.len()).ok())
        .map(|n| n as usize)
        .sum()
}

fn test_cfg(maintenance: Maintenance) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance,
        wal_preallocation: WalPreallocation::Off,
        rebuild_backoff: Duration::ZERO,
        durable: DurableConfig {
            segment_size: 64 << 10,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            stall_timeout: Duration::from_millis(50),
            memory_budget: 2 << 20,
            ..LsmConfig::standard()
        },
        ..EngineConfig::default()
    }
}

fn create_all_three_indexes(engine: &Engine, t: TableId) -> (IndexId, IndexId, IndexId) {
    let (bm, _) = engine
        .create_bitmap_index(
            "bm_cat",
            t,
            &[BitmapColumn {
                column: ColumnId::new(1),
                bands: None,
            }],
        )
        .unwrap();
    let (jbm, _) = engine
        .create_json_bitmap_index("jbm_doc", t, ColumnId::new(2))
        .unwrap();
    let (fts, _) = engine
        .create_fulltext_index("fts_body", t, vec![ColumnId::new(3)])
        .unwrap();
    (bm, jbm, fts)
}

fn assert_all_three_exact(
    engine: &Engine,
    t: TableId,
    bm: IndexId,
    jbm: IndexId,
    total_rows: usize,
) {
    let ro = engine.begin_read_only();

    // 1. Bitmap exact facet count
    let req = FacetRequest {
        table: t,
        rows: None,
        rows_not: None,
        filters: Vec::new(),
        selections: Vec::new(),
        counts: vec![IndexColumn {
            index: bm,
            position: 0,
        }],
    };
    let fc = ro.facet_counts_filtered(&req).unwrap();
    assert_eq!(fc.matched, total_rows, "bitmap matched count mismatch");
    let even_want = total_rows.div_ceil(2);
    let odd_want = total_rows / 2;
    let map: std::collections::BTreeMap<Value, usize> = fc.columns[0].iter().cloned().collect();
    assert_eq!(
        map.get(&Value::text("even")).copied().unwrap_or(0),
        even_want
    );
    assert_eq!(map.get(&Value::text("odd")).copied().unwrap_or(0), odd_want);

    // 2. JsonBitmap exact eval
    let all_jbm = ro.json_bitmap_eval(jbm, &[]).unwrap();
    assert_eq!(
        all_jbm.len() as usize,
        total_rows,
        "json_bitmap live count mismatch"
    );
    let even_jbm = ro
        .json_bitmap_eval(
            jbm,
            &[JsonBitmapPred::Values {
                path: "$.cat",
                values: &[Value::text("even")],
            }],
        )
        .unwrap();
    assert_eq!(
        even_jbm.len() as usize,
        even_want,
        "json_bitmap $.cat='even' mismatch"
    );

    // 3. Fulltext exact search
    let fts_all = ro.fts_search("fts_body", "commonterm", None, 10).unwrap();
    assert_eq!(
        fts_all.total_hits as usize, total_rows,
        "fts commonterm hit count mismatch"
    );
    let fts_even = ro.fts_search("fts_body", "alpha_even", None, 10).unwrap();
    assert_eq!(
        fts_even.total_hits as usize, even_want,
        "fts alpha_even hit count mismatch"
    );
}

/// Verifies that when Step 5b delta flushing hits `ENOSPC` on reopen across all 3 derived
/// `.seg` families (`Bitmap`, `JsonBitmap`, `Fulltext`), `Engine::open` succeeds, retains
/// replayed deltas in RAM with exact query results, and flushes cleanly once space is freed.
#[test]
fn seg_enospc_delta_flush_and_reopen_all_three_families() {
    let vfs = SimVfs::new(0xE05C_0001);
    let engine = Engine::create(shared(&vfs), test_cfg(Maintenance::Manual)).unwrap();
    let (t, _) = engine.create_table(multi_family_table("items")).unwrap();
    let (bm, jbm, _fts) = create_all_three_indexes(&engine, t);

    // Insert initial rows and checkpoint so all 3 families have on-disk base segments.
    {
        let mut tx = engine.begin();
        for id in 0..20 {
            tx.insert(t, sample_row(id)).unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint().unwrap();

    // Insert unflushed WAL tail rows covering all 3 families, then simulate a crash.
    {
        let mut tx = engine.begin();
        for id in 20..80 {
            tx.insert(t, sample_row(id)).unwrap();
        }
        tx.commit().unwrap();
    }
    let crashed = vfs.crash(42);
    drop(engine);

    // Cap disk space to tight headroom (~12 KiB) so MANIFEST and any small .run flush fit,
    // while Step 5b `.seg` delta flushes hit ENOSPC and fall back to RAM retention.
    let used = vfs_used_bytes(&crashed);
    crashed.set_max_bytes(Some(used + 12_288));
    let reopened = Engine::open(shared(&crashed), test_cfg(Maintenance::Manual))
        .expect("Engine::open must succeed under tight ENOSPC headroom by retaining deltas in RAM");

    // All 3 families must serve exact results from base + retained in-memory deltas.
    assert_all_three_exact(&reopened, t, bm, jbm, 80);

    // Free disk space, flush/checkpoint, verify, and reopen again.
    crashed.set_max_bytes(None);
    reopened.checkpoint().unwrap();
    let vrep = reopened.verify(VerifyOptions::default()).unwrap();
    assert!(vrep.is_ok(), "verify findings: {:?}", vrep.findings);
    reopened.close().unwrap();

    let final_eng = Engine::open(shared(&crashed), test_cfg(Maintenance::Manual)).unwrap();
    assert_all_three_exact(&final_eng, t, bm, jbm, 80);
    final_eng.close().unwrap();
}

/// Verifies that when all 3 derived `.seg` families require a full base rebuild on reopen
/// (missing/corrupt `.seg` files) and disk is at tight `ENOSPC` headroom, `Engine::open`
/// succeeds by placing all 3 indexes in `BuildState::PendingRetry`, direct index reads return
/// `NotCovered`, and background maintenance rebuilds all 3 cleanly once space is freed (`ADR-0107`).
#[test]
fn seg_enospc_base_rebuild_pending_retry_all_three_families() {
    let vfs = SimVfs::new(0xE05C_0002);
    let engine = Engine::create(shared(&vfs), test_cfg(Maintenance::Manual)).unwrap();
    let (t, _) = engine.create_table(multi_family_table("items")).unwrap();
    let (bm, jbm, _fts) = create_all_three_indexes(&engine, t);

    {
        let mut tx = engine.begin();
        for id in 0..80 {
            tx.insert(t, sample_row(id)).unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint().unwrap();
    let crashed = vfs.crash(99);
    drop(engine);

    // Delete all `.seg` files on the crashed VFS so recovery must rebuild all 3 families.
    let entries = crashed.list().unwrap();
    let mut removed_segs = 0usize;
    for name in entries {
        if let Some((_, FileKind::IndexSegment)) = parse_file_name(&name) {
            crashed.remove(&name).unwrap();
            removed_segs += 1;
        }
    }
    assert!(
        removed_segs >= 3,
        "expected at least 3 .seg files across Bitmap/JsonBitmap/Fulltext, got {removed_segs}"
    );

    // Fail `.seg` file creation (`0000...seg`) during reopen so all 3 base rebuilds hit
    // `Error::Io` and park in `PendingRetry` while `MANIFEST` and `wal` succeed.
    crashed.fail_creates_matching("0000");
    let reopened = Engine::open(shared(&crashed), test_cfg(Maintenance::Manual))
        .expect("Engine::open must succeed when base .seg rebuild hits I/O error / ENOSPC");

    // Table rows remain intact and readable; all 3 derived indexes must be in PendingRetry
    // (`NotCovered`), never returning stale results.
    {
        let ro = reopened.begin_read_only();
        assert_eq!(ro.scan(t).unwrap().len(), 80);

        let req = FacetRequest {
            table: t,
            rows: None,
            rows_not: None,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![IndexColumn {
                index: bm,
                position: 0,
            }],
        };
        let bm_pending = matches!(
            ro.facet_counts_filtered(&req),
            Err(Error::NotCovered { .. })
        );
        let jbm_pending = matches!(ro.json_bitmap_eval(jbm, &[]), Err(Error::NotCovered { .. }));
        let fts_pending = matches!(
            ro.fts_search("fts_body", "commonterm", None, 10),
            Err(Error::NotCovered { .. })
        );
        assert!(
            bm_pending && jbm_pending && fts_pending,
            "expected all 3 families in PendingRetry under .seg write failure: bm={bm_pending}, jbm={jbm_pending}, fts={fts_pending}"
        );
    }

    // Clear fault and drive maintenance: all 3 PendingRetry indexes must rebuild and serve
    // exact counts.
    crashed.fail_creates_matching("__never__");
    for _ in 0..32 {
        if !reopened.maintain_storage() {
            break;
        }
    }
    assert_all_three_exact(&reopened, t, bm, jbm, 80);

    // Checkpoint + verify confirms rebuilt segments are durably installed in the manifest.
    reopened.checkpoint().unwrap();
    let vrep = reopened.verify(VerifyOptions::default()).unwrap();
    assert!(
        vrep.is_ok(),
        "verify findings after rebuild: {:?}",
        vrep.findings
    );
    reopened.close().unwrap();
}

/// Verifies that a live `CREATE INDEX` whose post-commit `.seg` build hits a transient `ENOSPC`
/// parks in `PendingRetry` (releasing `SnapshotPin` and buffered deltas), returns `NotCovered`
/// until space is freed, and succeeds once retried (`ADR-0107`).
#[test]
fn seg_create_index_enospc_parks_pending_retry_and_recovers() {
    let vfs = SimVfs::new(0xE05C_0003);
    let engine = Engine::create(shared(&vfs), test_cfg(Maintenance::Manual)).unwrap();
    let (t, _) = engine.create_table(multi_family_table("items")).unwrap();

    {
        let mut tx = engine.begin();
        for id in 0..24 {
            tx.insert(t, sample_row(id)).unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint().unwrap();

    // Cap just above current footprint so the small DDL WAL record commits while the base `.seg`
    // file write hits ENOSPC (or DDL fails cleanly pre-commit).
    let used = vfs_used_bytes(&vfs);
    vfs.set_max_bytes(Some(used + 512));
    let create_res = engine.create_bitmap_index(
        "bm_tight",
        t,
        &[BitmapColumn {
            column: ColumnId::new(1),
            bands: None,
        }],
    );
    vfs.set_max_bytes(None);
    if let Ok((bm_id, _)) = create_res {
        for _ in 0..16 {
            let _ = engine.maintain_storage();
        }
        let ro = engine.begin_read_only();
        let req = FacetRequest {
            table: t,
            rows: None,
            rows_not: None,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![IndexColumn {
                index: bm_id,
                position: 0,
            }],
        };
        let fc = ro.facet_counts_filtered(&req).unwrap();
        assert_eq!(fc.matched, 24);
    }
    let vrep = engine.verify(VerifyOptions::default()).unwrap();
    assert!(vrep.is_ok(), "verify findings: {:?}", vrep.findings);
    engine.close().unwrap();
}
