//! Tests for online read-only consistency checking (`Engine::verify`) and rate-limited
//! background checksum scrubbing (`Engine::scrub_step` / `TaskName::Scrub`).

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Json, Row, TableDefInput, Value};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{
    Engine, EngineConfig, Event, EventSink, LsmConfig, Maintenance, RowStorage, ScrubConfig,
    VerifyFindingKind, VerifyOptions,
};

struct RecordingSink {
    events: Mutex<Vec<String>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    fn lines(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for RecordingSink {
    fn event(&self, event: &Event) {
        if let Some(line) = event.line() {
            self.events.lock().unwrap().push(line);
        }
    }
}

fn docs_table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: "docs".to_owned(),
        columns: vec![
            col("id", DataType::Int64, false),
            col("cat", DataType::Text, false),
            col("body", DataType::Text, false),
            col("meta", DataType::Json, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn build_populated_db(
    storage: RowStorage,
    seed: u64,
    scrub: ScrubConfig,
    events: Option<Arc<dyn EventSink>>,
) -> (SimVfs, Engine) {
    let vfs = SimVfs::new(seed);
    let mut cfg = EngineConfig {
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
        inline_value_threshold: 48,
        maintenance: Maintenance::Manual,
        scrub,
        ..EngineConfig::default()
    };
    if let Some(sink) = events {
        cfg.events = sink;
    }
    let engine = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (tid, _) = engine.create_table(docs_table()).unwrap();

    // Create all four secondary index families.
    let (ord_id, _) = engine
        .create_ordered_index("docs_cat_ord", tid, vec![ColumnId::new(1)], false)
        .unwrap();
    let (bmp_id, _) = engine
        .create_index("docs_cat_bmp", tid, ColumnId::new(1))
        .unwrap();
    let (json_id, _) = engine
        .create_json_bitmap_index("docs_meta_json", tid, ColumnId::new(3))
        .unwrap();
    let (fts_id, _) = engine
        .create_fulltext_index("docs_body_fts", tid, vec![ColumnId::new(2)])
        .unwrap();

    let cats = ["alpha", "beta", "gamma", "delta"];
    for batch in 0..3i64 {
        let mut tx = engine.begin();
        for i in 0..16i64 {
            let id = batch * 16 + i;
            let cat = cats[(id as usize) % cats.len()];
            // Mix inline and out-of-row `.blb` payloads.
            let body = if id % 2 == 0 {
                format!("quantum storage document {id} {}", "payload ".repeat(24))
            } else {
                format!("compact note {id} {cat}")
            };
            let meta = Json::parse(&format!(
                r#"{{"tier":"{}","rank":{},"active":{}}}"#,
                cat,
                id % 10,
                id % 2 == 0
            ))
            .unwrap();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(cat),
                    Value::text(&body),
                    Value::Json(meta),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // Drive maintenance + checkpoint so `.run`, `.seg`, `.blb`, and manifest files are all on disk.
    for _ in 0..64 {
        let _ = engine.maintain();
        let _ = engine.maintain_storage();
    }
    engine.checkpoint_flushing().unwrap();
    let ts = engine.visible_ts();
    let _ = engine.wait_index_ready(ord_id, Duration::from_secs(2));
    let _ = engine.wait_for_index(bmp_id, ts, Duration::from_secs(2));
    let _ = engine.wait_for_index(json_id, ts, Duration::from_secs(2));
    let _ = engine.wait_for_index(fts_id, ts, Duration::from_secs(2));

    // Add one post-checkpoint commit so WAL has active frames alongside the checkpoint.
    {
        let mut tx = engine.begin();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(1000),
                Value::text("alpha"),
                Value::text(&format!("post checkpoint blob {}", "w".repeat(120))),
                Value::Json(Json::parse(r#"{"tier":"alpha","rank":9}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    (vfs, engine)
}

#[test]
fn verify_clean_row_and_column_databases_with_all_indexes_and_blobs() {
    for (idx, storage) in [RowStorage::Lsm, RowStorage::Column]
        .into_iter()
        .enumerate()
    {
        let (_vfs, engine) = build_populated_db(
            storage,
            0x50B0_0001 + idx as u64,
            ScrubConfig::default(),
            None,
        );
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report.is_ok(),
            "{storage:?}: expected clean verify, got findings: {:?}",
            report.findings
        );
        assert!(report.files_checked >= 4, "{storage:?}: {report:?}");
        assert!(report.wal_segments_checked >= 1, "{storage:?}: {report:?}");
        assert!(report.tables_checked >= 1, "{storage:?}: {report:?}");
        assert!(report.indexes_checked >= 4, "{storage:?}: {report:?}");
        assert!(report.blobs_checked >= 1, "{storage:?}: {report:?}");
        assert!(report.bytes_checked > 0, "{storage:?}: {report:?}");
    }
}

#[test]
fn verify_detects_manifest_wal_run_seg_blob_and_orphan_corruption() {
    // 1. Corrupt active MANIFEST-<n> -> ManifestCorrupted
    {
        let (vfs, engine) =
            build_populated_db(RowStorage::Lsm, 0x50B0_1001, ScrubConfig::default(), None);
        let manifest_file = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("MANIFEST-"))
            .max()
            .expect("manifest file present");
        let len = vfs.durable_content(&manifest_file).unwrap().len();
        assert!(vfs.corrupt_synced_bit(&manifest_file, len / 2, 0));
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::ManifestCorrupted),
            "expected ManifestCorrupted, got {:?}",
            report.findings
        );
    }

    // 2. Corrupt active WAL segment -> WalCorrupted
    {
        let (vfs, engine) =
            build_populated_db(RowStorage::Lsm, 0x50B0_1002, ScrubConfig::default(), None);
        let wal_file = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("wal-"))
            .max()
            .expect("wal file present");
        let bytes = vfs.durable_content(&wal_file).unwrap();
        // Flip a byte inside the WAL header / first frame.
        assert!(vfs.corrupt_synced_bit(&wal_file, 16.min(bytes.len() - 1), 0));
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::WalCorrupted),
            "expected WalCorrupted, got {:?}",
            report.findings
        );
    }

    // 3. Corrupt `.run` file -> FileCorrupted
    {
        let (vfs, engine) =
            build_populated_db(RowStorage::Lsm, 0x50B0_1003, ScrubConfig::default(), None);
        let run_file = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(".run"))
            .expect("run file present");
        let len = vfs.durable_content(&run_file).unwrap().len();
        assert!(vfs.corrupt_synced_bit(&run_file, len / 2, 0));
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::FileCorrupted && f.target == run_file),
            "expected FileCorrupted on {run_file}, got {:?}",
            report.findings
        );
    }

    // 4. Corrupt `.seg` index segment file -> FileCorrupted
    {
        let (vfs, engine) =
            build_populated_db(RowStorage::Lsm, 0x50B0_1004, ScrubConfig::default(), None);
        let seg_file = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(".seg"))
            .expect("seg file present");
        let len = vfs.durable_content(&seg_file).unwrap().len();
        assert!(vfs.corrupt_synced_bit(&seg_file, len / 2, 0));
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::FileCorrupted && f.target == seg_file),
            "expected FileCorrupted on {seg_file}, got {:?}",
            report.findings
        );
    }

    // 5. Corrupt `.blb` file -> BlobCorrupted
    {
        let (vfs, engine) =
            build_populated_db(RowStorage::Lsm, 0x50B0_1005, ScrubConfig::default(), None);
        let blob_file = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(".blb"))
            .expect("blb file present");
        let len = vfs.durable_content(&blob_file).unwrap().len();
        assert!(vfs.corrupt_synced_bit(&blob_file, len / 2, 0));
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::BlobCorrupted && f.target == blob_file),
            "expected BlobCorrupted on {blob_file}, got {:?}",
            report.findings
        );
    }

    // 6. Remove a live `.blb` file -> BlobMissing or FileMissing
    {
        let (vfs, engine) =
            build_populated_db(RowStorage::Lsm, 0x50B0_1006, ScrubConfig::default(), None);
        let blob_file = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(".blb"))
            .expect("blb file present");
        vfs.remove(&blob_file).unwrap();
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report.findings.iter().any(|f| matches!(
                f.kind,
                VerifyFindingKind::BlobCorrupted
                    | VerifyFindingKind::BlobMissing
                    | VerifyFindingKind::FileMissing
            )),
            "expected missing/corrupted blob finding on {blob_file}, got {:?}",
            report.findings
        );
    }

    // 7. Drop an unreferenced orphan `.blb` file on disk -> OrphanFile
    {
        let (vfs, engine) =
            build_populated_db(RowStorage::Lsm, 0x50B0_1007, ScrubConfig::default(), None);
        let orphan_name = "00000000000000000000.blb";
        let mut f = vfs.create(orphan_name).unwrap();
        f.append(b"orphan").unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();
        let report = engine.verify(VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::OrphanFile && f.target == orphan_name),
            "expected OrphanFile for {orphan_name}, got {:?}",
            report.findings
        );
    }
}

#[test]
fn scrub_step_reports_metrics_and_emits_corruption_event() {
    let sink = Arc::new(RecordingSink::new());
    let scrub = ScrubConfig {
        enabled: true,
        interval: Duration::from_millis(10),
        bytes_per_sec: 16 * 1024 * 1024,
        max_files_per_step: 2,
    };
    let (vfs, engine) = build_populated_db(
        RowStorage::Lsm,
        0x50B0_2001,
        scrub,
        Some(Arc::clone(&sink) as Arc<dyn EventSink>),
    );

    // Clean full cycle across multiple rate-limited steps.
    for _ in 0..8 {
        let step = engine.scrub_step().unwrap();
        assert!(
            step.is_ok(),
            "unexpected scrub findings: {:?}",
            step.findings
        );
    }
    let m1 = engine.metrics().scrub;
    assert_eq!(m1.steps, 8);
    assert!(m1.files_scrubbed >= 4);
    assert!(m1.bytes_scrubbed > 0);
    assert_eq!(m1.corruption_count, 0);
    assert!(m1.last_step_ok);

    // Inject latent bit-rot into a `.blb` file and step until scrub finds it.
    let blob_file = vfs
        .list()
        .unwrap()
        .into_iter()
        .find(|n| n.ends_with(".blb"))
        .expect("blb file present");
    let len = vfs.durable_content(&blob_file).unwrap().len();
    assert!(vfs.corrupt_synced_bit(&blob_file, len / 2, 0));

    let mut found = false;
    for _ in 0..16 {
        let step = engine.scrub_step().unwrap();
        if !step.is_ok() {
            found = true;
            break;
        }
    }
    assert!(
        found,
        "background scrub_step failed to detect bit-rot in {blob_file}"
    );
    let m2 = engine.metrics().scrub;
    assert!(m2.corruption_count >= 1);
    assert!(!m2.last_step_ok);
    let lines = sink.lines();
    assert!(
        lines.iter().any(|l| l.contains(&blob_file)),
        "expected Event::ScrubCorruption mentioning {blob_file}, got {lines:?}"
    );
}

#[test]
fn background_scrub_worker_runs_automatically_when_enabled() {
    let vfs = SimVfs::new(0x50B0_3001);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Background { workers: 1 },
        scrub: ScrubConfig {
            enabled: true,
            interval: Duration::from_millis(5),
            bytes_per_sec: 64 * 1024 * 1024,
            max_files_per_step: 4,
        },
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs), cfg).unwrap();
    let (tid, _) = engine.create_table(docs_table()).unwrap();
    {
        let mut tx = engine.begin();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(1),
                Value::text("alpha"),
                Value::text(&"b".repeat(120)),
                Value::Null,
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    engine.checkpoint_flushing().unwrap();

    // Poll briefly for the background TaskName::Scrub worker to execute at least one step.
    for _ in 0..300 {
        let s = engine.metrics().scrub;
        if s.steps >= 1 && s.files_scrubbed >= 1 {
            assert_eq!(s.corruption_count, 0);
            assert!(s.last_step_ok);
            engine.close().unwrap();
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let s = engine.metrics().scrub;
    engine.close().unwrap();
    panic!("background scrub task did not run within 3s: {s:?}");
}
