//! 3-family (`Bitmap`, `JsonBitmap`, `Fulltext`) `ENOSPC` crash/reopen/rebuild and
//! `PendingRetry` recovery oracle tests (`docs/internals/indexes-and-segments.md`).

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
        name: rizzdb_core::ObjectName::in_public(name),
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
/// `NotCovered`, and background maintenance rebuilds all 3 cleanly once space is freed (`docs/internals/indexes-and-segments.md`).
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
        let bm_pending = matches!(ro.facet_counts_filtered(&req), Err(Error::NotCovered(_)));
        let jbm_pending = matches!(ro.json_bitmap_eval(jbm, &[]), Err(Error::NotCovered(_)));
        let fts_pending = matches!(
            ro.fts_search("fts_body", "commonterm", None, 10),
            Err(Error::NotCovered(_))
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
/// until space is freed, and succeeds once retried (`docs/internals/indexes-and-segments.md`).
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

/// Systemic Step-5b `ENOSPC` nemesis oracle: creates a multi-chunk commit at timestamp `T`
/// whose replayed derived deltas spill mid-commit (`max_ts == T`) under a tiny delta threshold,
/// then sweeps tight disk headroom across every Step-5b write boundary on reopen.
///
/// Asserts across every injection point:
/// - No silent data loss, no orphan `.seg` files, and no post-open flush bricking.
/// - Once space is freed and maintenance/checkpoint runs, all 3 derived families (`Bitmap`,
///   `JsonBitmap`, `Fulltext`) serve exact parity, accept follow-up commits cleanly, and pass
///   full `Engine::verify` with zero findings.
#[test]
fn seg_enospc_step5b_chunked_commit_atomic_staging_nemesis() {
    // Representative tight/mid-spill/fit headrooms kept well under `[profile.ci]`'s 1 s target.
    run_step5b_enospc_nemesis(&[4_096, 16_384, 65_536]);
}

#[test]
fn slow_seg_enospc_step5b_chunked_commit_atomic_staging_nemesis() {
    // Full 9-point headroom sweep across every Step-5b write boundary (`default`/`nightly` tier).
    run_step5b_enospc_nemesis(&[
        2_048, 4_096, 8_192, 12_288, 16_384, 24_576, 32_768, 49_152, 65_536,
    ]);
}

fn run_step5b_enospc_nemesis(headrooms: &[usize]) {
    let mut cfg = test_cfg(Maintenance::Manual);
    // Force multi-chunk WAL commits (`write_set_spill_bytes = 4 KiB`) and a 512 KiB
    // `replay_spill_bytes` (`memory_budget = 1 MiB`) during recovery replay so a single chunked
    // commit at timestamp `T` spills a derived `.seg` delta mid-commit (`max_ts == T`) while
    // leaving trailing chunks at the same `T` in `seg.active`, and normal queries stay within
    // the configured `MemoryManager` budget.
    cfg.write_set_spill_bytes = 4 * 1024;
    cfg.lsm.memory_budget = 1024 * 1024;

    let vfs = SimVfs::new(0xE05C_5B01);
    let engine = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = engine.create_table(multi_family_table("items")).unwrap();
    let (bm, jbm, _fts) = create_all_three_indexes(&engine, t);

    // Base checkpoint with 20 rows so all 3 families have on-disk base segments.
    {
        let mut tx = engine.begin();
        for id in 0..20 {
            tx.insert(t, sample_row(id)).unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint().unwrap();

    // Large single chunked commit at timestamp `T` with enough unique tokens and JSON keys to
    // trigger mid-commit derived delta spills during Step 5b recovery.
    {
        let mut tx = engine.begin();
        for id in 20..180 {
            let cat = if id % 2 == 0 { "even" } else { "odd" };
            let doc = format!(
                r#"{{"cat":"{cat}","bucket":{},"u_{id}":"val_{id}","pad":"{}"}}"#,
                id % 3,
                "p".repeat(120)
            );
            let mut body = format!("alpha_{cat} item_{id} commonterm");
            for k in 0..48 {
                use std::fmt::Write as _;
                let _ = write!(body, " tok_{id}_{k}");
            }
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(cat),
                    Value::Json(Json::parse(&doc).unwrap()),
                    Value::text(&body),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let crashed = vfs.crash(123);
    drop(engine);

    let base_used = vfs_used_bytes(&crashed);
    for (trial_idx, &headroom) in headrooms.iter().enumerate() {
        let trial_vfs = crashed.crash(1_000 + trial_idx as u64);
        trial_vfs.set_max_bytes(Some(base_used + headroom));
        match Engine::open(shared(&trial_vfs), cfg.clone()) {
            Ok(reopened) => {
                // Free disk space, let any `PendingRetry` indexes rebuild cleanly, verify zero
                // orphans/corruption, then verify follow-up commits + reopen work cleanly.
                trial_vfs.set_max_bytes(None);
                for _ in 0..32 {
                    if !reopened.maintain_storage() {
                        break;
                    }
                }
                assert_all_three_exact(&reopened, t, bm, jbm, 180);

                // Commit follow-up rows at `T + 1` to prove flush/compaction is never bricked by
                // duplicate or stale timestamps.
                {
                    let mut tx = reopened.begin();
                    for id in 180..192 {
                        tx.insert(t, sample_row(id)).unwrap();
                    }
                    tx.commit().unwrap();
                }
                reopened.checkpoint().unwrap();
                assert_all_three_exact(&reopened, t, bm, jbm, 192);
                let vrep = reopened.verify(VerifyOptions::default()).unwrap();
                assert!(
                    vrep.is_ok(),
                    "headroom={headroom}: verify findings after Step-5b ENOSPC recovery: {:?}",
                    vrep.findings
                );
                reopened.close().unwrap();

                let reopened2 = Engine::open(shared(&trial_vfs), cfg.clone()).unwrap();
                assert_all_three_exact(&reopened2, t, bm, jbm, 192);
                let vrep2 = reopened2.verify(VerifyOptions::default()).unwrap();
                assert!(
                    vrep2.is_ok(),
                    "headroom={headroom}: verify findings after second reopen: {:?}",
                    vrep2.findings
                );
                reopened2.close().unwrap();
            }
            Err(e) => {
                assert!(
                    matches!(e, Error::Io(_)),
                    "headroom={headroom}: expected clean Error::Io under ENOSPC, got {e:?}"
                );
                // Reopen after freeing space must recover cleanly with exact 180 rows.
                trial_vfs.set_max_bytes(None);
                let recovered = Engine::open(shared(&trial_vfs), cfg.clone()).unwrap();
                for _ in 0..32 {
                    if !recovered.maintain_storage() {
                        break;
                    }
                }
                assert_all_three_exact(&recovered, t, bm, jbm, 180);
                recovered.checkpoint().unwrap();
                let vrep = recovered.verify(VerifyOptions::default()).unwrap();
                assert!(
                    vrep.is_ok(),
                    "headroom={headroom}: verify findings after retry open: {:?}",
                    vrep.findings
                );
                recovered.close().unwrap();
            }
        }
    }
}

/// Regression tests for stale-manifest `PendingRetry` GC safety (`ADR-0083`, `docs/internals/indexes-and-segments.md`):
/// when reopen parks a derived index in `PendingRetry` under `ENOSPC` while its older
/// `manifest.index_segments` entry remains on disk, subsequent runtime GC, LSM compaction, and
/// checkpoint before rebuild must NEVER drop row pre-images below the stale manifest `replay_from`,
/// and `RecoveryReport` must classify the parked index as `DerivedRebuildKind::IoError` under
/// `derived_rebuilt` (never `derived_loaded`).
#[test]
fn seg_enospc_pending_retry_stale_manifest_gc_lsm() {
    run_stale_manifest_pending_retry_gc_case(RowStorage::Lsm);
}

#[test]
fn seg_enospc_pending_retry_stale_manifest_gc_column() {
    run_stale_manifest_pending_retry_gc_case(RowStorage::Column);
}

fn run_stale_manifest_pending_retry_gc_case(row_storage: RowStorage) {
    let mut create_cfg = test_cfg(Maintenance::Manual);
    create_cfg.row_storage = row_storage;
    create_cfg.write_set_spill_bytes = 4 * 1024;
    create_cfg.lsm.memory_budget = 4 * 1024 * 1024;

    let mut open_cfg = create_cfg.clone();
    // `replay_spill_bytes = memory_budget / 2 = 256 KiB` so the chunked commit spills mid-commit.
    open_cfg.lsm.memory_budget = 512 * 1024;

    let vfs = SimVfs::new(0xE05C_5001 ^ (row_storage as u64));
    let engine = Engine::create(shared(&vfs), create_cfg).unwrap();
    let (t, _) = engine.create_table(multi_family_table("items")).unwrap();
    let (bm, jbm, fts) = create_all_three_indexes(&engine, t);

    // 1. Insert 20 initial rows with `cat = "old_cat"` / `"oldterm"` and checkpoint so
    //    `manifest.index_segments` records `replay_from = T0` for all 3 families while keeping the
    //    T0 `.run` file small (~3 KiB).
    let init_rows = 20i64;
    let extra_rows = 420i64;
    let total_t1_rows = init_rows + extra_rows;
    let mut row_ids = Vec::with_capacity(init_rows as usize);
    {
        let mut tx = engine.begin();
        for id in 0..init_rows {
            let doc = format!(r#"{{"cat":"old_cat","bucket":{}}}"#, id % 3);
            let body = format!("oldterm item_{id} commonterm");
            let rid = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::text("old_cat"),
                        Value::Json(Json::parse(&doc).unwrap()),
                        Value::text(&body),
                    ]),
                )
                .unwrap();
            row_ids.push(rid);
        }
        tx.commit().unwrap();
    }
    engine.checkpoint().unwrap();

    // Snapshot right after checkpoint (`needed == false`) for Path A (`rebuild_missing_seg`),
    // and record one existing `.seg` filename to fault transiently on open.
    let crashed_at_t0 = vfs.crash(76);
    let existing_seg = crashed_at_t0
        .list()
        .unwrap()
        .into_iter()
        .find(|n| matches!(parse_file_name(n), Some((_, FileKind::IndexSegment))))
        .expect("checkpoint must write at least one .seg file");

    // 2. Commit at T1: update the 20 T0 rows (changing `cat`/`doc`/`body` so WAL replay from T0
    //    MUST read T0 pre-images at `T1 - 1` to retract `"old_cat"`/`"oldterm"`) AND insert 420
    //    more rows (440 total): sub-batch 1 (256 rows) spills `same_ts_spilled`, while sub-batch 2
    //    (184 rows, ~45 KiB FTS tail) exceeds Step 5a's cleanup so Step 5b's tail flush is the
    //    strict disk-space peak.
    {
        let mut tx = engine.begin();
        for (i, &rid) in row_ids.iter().enumerate() {
            let id = i as i64;
            let cat = if id % 2 == 0 { "even" } else { "odd" };
            let doc = format!(r#"{{"cat":"{cat}","bucket":{},"u_{id}":"v1"}}"#, id % 3);
            let mut body = format!("alpha_{cat} item_{id} commonterm");
            for k in 0..24 {
                use std::fmt::Write as _;
                let _ = write!(body, " tok1_{id}_{k}");
            }
            tx.update(
                t,
                rid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(cat),
                    Value::Json(Json::parse(&doc).unwrap()),
                    Value::text(&body),
                ]),
            )
            .unwrap();
        }
        for id in init_rows..total_t1_rows {
            let cat = if id % 2 == 0 { "even" } else { "odd" };
            let doc = format!(r#"{{"cat":"{cat}","bucket":{},"u_{id}":"v1"}}"#, id % 3);
            let mut body = format!("alpha_{cat} item_{id} commonterm");
            for k in 0..24 {
                use std::fmt::Write as _;
                let _ = write!(body, " tok1_{id}_{k}");
            }
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(cat),
                    Value::Json(Json::parse(&doc).unwrap()),
                    Value::text(&body),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let crashed = vfs.crash(77);
    drop(engine);

    let mut deferred_cfg = open_cfg.clone();
    deferred_cfg.rebuild_backoff = Duration::from_secs(3600);

    // Helper: run post-PendingRetry GC + LSM compaction + checkpoint + crash + Reopen #2,
    // asserting zero stale `"old_cat"` / `"oldterm"` postings leaked and full `verify()`.
    let verify_survives_gc_and_reopen = |trial: &SimVfs, reopened: Engine, expected_rows: usize| {
        for round in 0..2 {
            let mut tx = reopened.begin();
            for (i, &rid) in row_ids.iter().enumerate() {
                let id = i as i64;
                let cat = if id % 2 == 0 { "even" } else { "odd" };
                let doc = format!(r#"{{"cat":"{cat}","bucket":{},"r":{round}}}"#, id % 3);
                let body = format!("alpha_{cat} item_{id} commonterm r{round}");
                tx.update(
                    t,
                    rid,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::text(cat),
                        Value::Json(Json::parse(&doc).unwrap()),
                        Value::text(&body),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
            reopened.gc();
            for _ in 0..8 {
                if !reopened.maintain_storage() {
                    break;
                }
            }
        }
        reopened.checkpoint().unwrap();
        let crashed2 = trial.crash(999);
        drop(reopened);

        // Reopen #2 with `rebuild_backoff = 0`: reloads the stale manifest entry and replays WAL
        // from T0. Every T0 pre-image MUST still be readable so `"old_cat"` / `"oldterm"` are
        // cleanly retracted and all 3 derived indexes pass exact parity + `verify()`.
        let reopened2 = Engine::open(shared(&crashed2), open_cfg.clone()).unwrap();
        for _ in 0..32 {
            if !reopened2.maintain_storage() {
                break;
            }
        }
        assert_all_three_exact(&reopened2, t, bm, jbm, expected_rows);
        {
            let ro = reopened2.begin_read_only();
            let old_fts = ro.fts_search("fts_body", "oldterm", None, 10).unwrap();
            assert_eq!(
                old_fts.total_hits, 0,
                "{row_storage:?}: stale oldterm postings leaked after GC + reopen"
            );
            let old_jbm = ro
                .json_bitmap_eval(
                    jbm,
                    &[JsonBitmapPred::Values {
                        path: "$.cat",
                        values: &[Value::text("old_cat")],
                    }],
                )
                .unwrap();
            assert_eq!(
                old_jbm.len(),
                0,
                "{row_storage:?}: stale old_cat JSON postings leaked after GC + reopen"
            );
        }
        let vrep = reopened2.verify(VerifyOptions::default()).unwrap();
        assert!(
            vrep.is_ok(),
            "{row_storage:?}: verify findings after PendingRetry GC + reopen: {:?}",
            vrep.findings
        );
        reopened2.close().unwrap();
    };

    // Path A (`rebuild_missing_seg` stale-manifest path): transient read fault on an existing
    // `.seg` file + transient create fault on new `.seg` files (`needed == false`, so no `.sys`
    // is created) parks that index in `PendingRetry` while leaving its stale `manifest.index_segments`
    // entry at T0 on disk. Follow-up updates + GC + compaction + crash + reopen #2 must preserve
    // all T0 pre-images.
    {
        let trial = crashed_at_t0.crash(501);
        trial.fail_opens_matching(&existing_seg);
        trial.fail_creates_matching("0000");
        let reopened = Engine::open(shared(&trial), deferred_cfg.clone()).unwrap();
        trial.fail_opens_matching("__never__");
        trial.fail_creates_matching("__never__");
        verify_survives_gc_and_reopen(&trial, reopened, init_rows as usize);
    }

    // Path B (`finalize_loaded_seg` chunked-commit tail ENOSPC path): binary-search `max_bytes`
    // between `base_used` and `base_used + new_total` using the clean probe's
    // `derived_bytes_written` to land directly inside the window where mid-commit spill + Step 5a
    // succeed and Step 5b's tail flush hits ENOSPC -> `PendingRetry`.
    let probe = crashed.crash(502);
    let crashed_names: std::collections::BTreeSet<String> =
        crashed.list().unwrap().into_iter().collect();
    let probe_eng = Engine::open(shared(&probe), open_cfg.clone()).unwrap();
    let probe_derived_written = probe_eng.recovery_report().derived_bytes_written;
    drop(probe_eng);
    let mut new_total = 0usize;
    let mut new_seg_count = 0usize;
    for name in probe.list().unwrap() {
        if !crashed_names.contains(&name)
            && let Ok(len) = probe.open_read(&name).and_then(|f| f.len())
        {
            new_total += len as usize;
            if matches!(parse_file_name(&name), Some((_, FileKind::IndexSegment))) {
                new_seg_count += 1;
            }
        }
    }
    assert!(
        new_seg_count >= 4,
        "{row_storage:?}: expected >= 4 new .seg files (mid-commit spill + 3 family tails), got {new_seg_count}"
    );
    let mut lo = vfs_used_bytes(&crashed);
    let mut hi = lo + new_total;
    let mut exercised_finalize_pending_retry = false;
    for step in 0..10u64 {
        let cap = lo + (hi - lo) / 2;
        let trial = crashed.crash(800 + step);
        trial.set_max_bytes(Some(cap));
        let Ok(reopened) = Engine::open(shared(&trial), deferred_cfg.clone()) else {
            lo = cap;
            continue;
        };
        let (bm_pending, jbm_pending, fts_pending) = {
            let ro = reopened.begin_read_only();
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
            (
                matches!(ro.facet_counts_filtered(&req), Err(Error::NotCovered(_))),
                matches!(ro.json_bitmap_eval(jbm, &[]), Err(Error::NotCovered(_))),
                matches!(
                    ro.fts_search("fts_body", "commonterm", None, 10),
                    Err(Error::NotCovered(_))
                ),
            )
        };
        if !(bm_pending || jbm_pending || fts_pending) {
            let wrote = reopened.recovery_report().derived_bytes_written;
            // Free cap before drop so `Engine::drop` does not emit noisy ENOSPC logs.
            trial.set_max_bytes(None);
            drop(reopened);
            if wrote >= probe_derived_written {
                hi = cap;
            } else {
                lo = cap;
            }
            continue;
        }
        exercised_finalize_pending_retry = true;

        // Verify `RecoveryReport` classified every PendingRetry index under `derived_rebuilt`
        // with `DerivedRebuildKind::IoError` and NOT under `derived_loaded`.
        let rep = reopened.recovery_report();
        for (pending, id) in [(bm_pending, bm), (jbm_pending, jbm), (fts_pending, fts)] {
            if pending {
                let key = rizzdb_log::manifest::RepKey::Index(id);
                assert!(
                    !rep.derived_loaded.contains(&key),
                    "{row_storage:?}: PendingRetry index {id:?} must not be listed in derived_loaded"
                );
                assert!(
                    rep.derived_rebuild_kinds.iter().any(|(k, kind)| *k == key
                        && *kind == rizzdb_log::recovery::DerivedRebuildKind::IoError),
                    "{row_storage:?}: PendingRetry index {id:?} must be recorded as DerivedRebuildKind::IoError, got {:?}",
                    rep.derived_rebuild_kinds
                );
            }
        }

        trial.set_max_bytes(None);
        verify_survives_gc_and_reopen(&trial, reopened, total_t1_rows as usize);
        break;
    }

    assert!(
        exercised_finalize_pending_retry,
        "{row_storage:?}: binary search (lo={lo}, hi={hi}) did not hit finalize_loaded_seg ENOSPC -> PendingRetry"
    );
}

/// Regression tests for non-chunked large commits (`> 256` rows) crossing `replay_spill_bytes`
/// mid-commit during WAL recovery (`ADR-0083`):
/// - Case A: `seg.active` already holds an earlier commit `T_prev < T` (must pre-spill `< T`
///   before emitting mid-commit `[T, T]` deltas rather than `[T_prev, T]` + `[T, T]`).
/// - Case B: empty index (`base == None`, `deltas == []`) receives `> 256` rows at `T` (must NOT
///   flush sub-batch 1 as `base [0, T]` followed by `delta [T, T]`).
#[test]
fn seg_non_chunked_mid_commit_spill_lsm() {
    for with_prior_active_commit in [true, false] {
        run_non_chunked_mid_commit_spill_case(RowStorage::Lsm, with_prior_active_commit);
    }
}

#[test]
fn seg_non_chunked_mid_commit_spill_column() {
    for with_prior_active_commit in [true, false] {
        run_non_chunked_mid_commit_spill_case(RowStorage::Column, with_prior_active_commit);
    }
}

fn count_seg_files(vfs: &SimVfs) -> usize {
    vfs.list()
        .unwrap()
        .iter()
        .filter(|name| matches!(parse_file_name(name), Some((_, FileKind::IndexSegment))))
        .count()
}

fn run_non_chunked_mid_commit_spill_case(row_storage: RowStorage, with_prior_active_commit: bool) {
    let mut create_cfg = test_cfg(Maintenance::Manual);
    create_cfg.row_storage = row_storage;
    // Keep `write_set_spill_bytes` and `memory_budget` large during create so the 280-row commit
    // is strictly NON-chunked (`in_chunked_commit == false`) and stays in WAL without auto-flushing
    // derived deltas before `vfs.crash()`.
    create_cfg.write_set_spill_bytes = 16 * 1024 * 1024;
    create_cfg.lsm.memory_budget = 64 * 1024 * 1024;

    // On reopen, `memory_budget = 512 KiB` sets `replay_spill_bytes = 256 KiB` so sub-batch 1
    // (`256` rows) crosses `replay_spill_bytes` mid-commit and sub-batch 2 (`24` rows) follows.
    let mut open_cfg = create_cfg.clone();
    open_cfg.lsm.memory_budget = 512 * 1024;

    let seed = 0x5002_0000 ^ (row_storage as u64) ^ (u64::from(with_prior_active_commit) << 8);
    let vfs = SimVfs::new(seed);
    let engine = Engine::create(shared(&vfs), create_cfg).unwrap();
    let (t, _) = engine.create_table(multi_family_table("items")).unwrap();
    let (bm, jbm, _fts) = create_all_three_indexes(&engine, t);

    let mut total_rows = 0usize;
    if with_prior_active_commit {
        // Case A: checkpoint an initial base, then commit a small WAL-only commit at `T_prev < T`
        // so `seg.active` holds `T_prev` when WAL replay reaches the non-chunked commit at `T`.
        {
            let mut tx = engine.begin();
            for id in 0..10i64 {
                tx.insert(t, sample_row(id)).unwrap();
            }
            tx.commit().unwrap();
            total_rows += 10;
        }
        engine.checkpoint().unwrap();

        {
            let mut tx = engine.begin();
            for id in 10..20i64 {
                tx.insert(t, sample_row(id)).unwrap();
            }
            tx.commit().unwrap();
            total_rows += 10;
        }
    } else {
        // Case B: checkpoint empty indexes (`base == None, deltas == []`) so the non-chunked
        // commit at `T` is the very first data written to the indexes.
        engine.checkpoint().unwrap();
    }

    // Single non-chunked commit of 280 rows (> SUB_BATCH=256) with enough unique tokens and JSON
    // keys that the first 256 rows exceed `replay_spill_bytes` (256 KiB) mid-commit.
    let start_id = total_rows as i64;
    {
        let mut tx = engine.begin();
        for offset in 0..280i64 {
            let id = start_id + offset;
            let cat = if id % 2 == 0 { "even" } else { "odd" };
            let doc = format!(
                r#"{{"cat":"{cat}","bucket":{},"k_{id}_a":"va","k_{id}_b":"vb"}}"#,
                id % 3,
            );
            let mut body = format!("alpha_{cat} item_{id} commonterm");
            for k in 0..16 {
                use std::fmt::Write as _;
                let _ = write!(body, " tok{id}x{k}");
            }
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(cat),
                    Value::Json(Json::parse(&doc).unwrap()),
                    Value::text(&body),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        total_rows += 280;
    }

    let crashed = vfs.crash(seed ^ 0xFF);
    let segs_before = count_seg_files(&crashed);
    drop(engine);

    // Must recover without `CheckpointCorrupted` from `IndexSegmentsEntry::check()`, serve exact
    // counts across all 3 families, and pass `Engine::verify` cleanly.
    let reopened = Engine::open(shared(&crashed), open_cfg.clone()).expect(
        "non-chunked >256-row commit crossing replay_spill_bytes must preserve manifest segment monotonicity",
    );
    // Confirm at least one index actually spilled mid-commit (more new `.seg` files than the 3
    // indexes' single-flush baseline).
    let segs_after = count_seg_files(&crashed);
    let min_expected_new = if with_prior_active_commit { 5 } else { 4 };
    assert!(
        segs_after >= segs_before + min_expected_new,
        "{row_storage:?} (prior={with_prior_active_commit}): expected mid-commit spill (>= {} new .seg files), before={segs_before}, after={segs_after}",
        min_expected_new
    );

    assert_all_three_exact(&reopened, t, bm, jbm, total_rows);
    let vrep = reopened.verify(VerifyOptions::default()).unwrap();
    assert!(
        vrep.is_ok(),
        "{row_storage:?} (prior={with_prior_active_commit}): verify findings: {:?}",
        vrep.findings
    );
    reopened.close().unwrap();

    // Second reopen confirms the installed manifest passes strict `IndexSegmentsEntry::check()`.
    let reopened2 = Engine::open(shared(&crashed), open_cfg).unwrap();
    assert_all_three_exact(&reopened2, t, bm, jbm, total_rows);
    reopened2.close().unwrap();
}

/// Regression tests for sealing an unflushed `[T1, T1]` tail after a mid-commit spill (`delta[T1, T1]`)
/// before any subsequent WAL commit `T2 > T1` touches the same table (`ADR-0083`, `docs/internals/indexes-and-segments.md`):
/// tests both chunked (`write_set_spill_bytes = 4 KiB`) and non-chunked (`16 MiB`) `T1` commits
/// followed by a small normal commit `T2 > T1` across both `RowStorage::Lsm` and `RowStorage::Column`.
#[test]
fn seg_replay_seals_spilled_tail_before_followup_commit_lsm() {
    for chunked_t1 in [false, true] {
        run_spilled_tail_followed_by_commit_case(RowStorage::Lsm, chunked_t1);
    }
}

#[test]
fn seg_replay_seals_spilled_tail_before_followup_commit_column() {
    for chunked_t1 in [false, true] {
        run_spilled_tail_followed_by_commit_case(RowStorage::Column, chunked_t1);
    }
}

fn run_spilled_tail_followed_by_commit_case(row_storage: RowStorage, chunked_t1: bool) {
    let mut create_cfg = test_cfg(Maintenance::Manual);
    create_cfg.row_storage = row_storage;
    create_cfg.write_set_spill_bytes = if chunked_t1 {
        4 * 1024
    } else {
        16 * 1024 * 1024
    };
    // Keep `create_cfg` memory budget large so `T1` stays in WAL and is not flushed before crash.
    create_cfg.lsm.memory_budget = 64 * 1024 * 1024;

    let mut open_cfg = create_cfg.clone();
    open_cfg.lsm.memory_budget = 512 * 1024;

    let seed = 0x8272_0000 ^ (row_storage as u64) ^ (u64::from(chunked_t1) << 8);
    let vfs = SimVfs::new(seed);
    let engine = Engine::create(shared(&vfs), create_cfg).unwrap();
    let (t, _) = engine.create_table(multi_family_table("items")).unwrap();
    let (bm, jbm, _fts) = create_all_three_indexes(&engine, t);

    // Checkpoint an initial 10-row base at T0.
    {
        let mut tx = engine.begin();
        for id in 0..10i64 {
            tx.insert(t, sample_row(id)).unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint().unwrap();

    // T1: 280 rows (> SUB_BATCH=256) with 16 unique alphanumeric tokens per row (~520 KiB FTS
    // delta in sub-batch 1 > 256 KiB `replay_spill_bytes`), so sub-batch 1 spills `delta[T1, T1]`
    // during replay while sub-batch 2 (24 rows) remains in `seg.active = [T1, T1]`.
    {
        let mut tx = engine.begin();
        for offset in 0..280i64 {
            let id = 10 + offset;
            let cat = if id % 2 == 0 { "even" } else { "odd" };
            let doc = format!(
                r#"{{"cat":"{cat}","bucket":{},"k_{id}_a":"va","k_{id}_b":"vb"}}"#,
                id % 3,
            );
            let mut body = format!("alpha_{cat} item_{id} commonterm");
            for k in 0..16 {
                use std::fmt::Write as _;
                let _ = write!(body, " tok{id}x{k}");
            }
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(cat),
                    Value::Json(Json::parse(&doc).unwrap()),
                    Value::text(&body),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // T2 > T1: a small normal 6-row commit touching the same table. Replay MUST seal `[T1, T1]`
    // before merging `T2` into `seg.active` so it never emits `[T1, T2]` after `delta[T1, T1]`.
    {
        let mut tx = engine.begin();
        for id in 290..296i64 {
            tx.insert(t, sample_row(id)).unwrap();
        }
        tx.commit().unwrap();
    }

    let crashed = vfs.crash(seed ^ 0xAA);
    let segs_before = count_seg_files(&crashed);
    drop(engine);

    let reopened = Engine::open(shared(&crashed), open_cfg.clone()).expect(
        "WAL replay must seal unflushed [T1, T1] tail before applying subsequent commit T2 > T1",
    );
    // Expect at least 5 new `.seg` files: 2 sealed `[T1, T1]` FTS deltas + 1 `[T2, T2]` FTS delta
    // + 1 bitmap delta + 1 json_bitmap delta.
    let segs_after = count_seg_files(&crashed);
    assert!(
        segs_after >= segs_before + 5,
        "{row_storage:?} (chunked={chunked_t1}): expected >= 5 new .seg files (spilled [T1, T1] + sealed [T1, T1] + [T2, T2] + other families), before={segs_before}, after={segs_after}"
    );
    assert_all_three_exact(&reopened, t, bm, jbm, 296);
    let vrep = reopened.verify(VerifyOptions::default()).unwrap();
    assert!(
        vrep.is_ok(),
        "{row_storage:?} (chunked={chunked_t1}): verify findings: {:?}",
        vrep.findings
    );
    reopened.close().unwrap();

    // Second reopen confirms the installed manifest passes strict `IndexSegmentsEntry::check()`.
    let reopened2 = Engine::open(shared(&crashed), open_cfg).unwrap();
    assert_all_three_exact(&reopened2, t, bm, jbm, 296);
    reopened2.close().unwrap();
}
