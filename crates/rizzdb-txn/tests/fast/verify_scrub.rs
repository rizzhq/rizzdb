//! Tests for online read-only consistency checking (`Engine::verify`) and rate-limited
//! background checksum scrubbing (`Engine::scrub_step` / `TaskName::Scrub`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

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
        name: rizzdb_core::ObjectName::in_public("docs"),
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

#[test]
fn verify_fts_json_columns_and_hyphenated_tokens_no_false_positive() {
    let vfs = SimVfs::new(0x50B0_4001);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let table_def = TableDefInput {
        name: rizzdb_core::ObjectName::in_public("vf"),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "name".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
            ColumnDef {
                name: "specs".to_owned(),
                data_type: DataType::Json,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    };
    let (tid, _) = engine.create_table(table_def).unwrap();
    // FTS over both TEXT and JSON columns (README / STO_verify_false_positive shape)
    // plus a JSON-only FTS index.
    let _ = engine
        .create_fulltext_index("vf_ft", tid, vec![ColumnId::new(1), ColumnId::new(2)])
        .unwrap();
    let _ = engine
        .create_fulltext_index("vf_json_only_ft", tid, vec![ColumnId::new(2)])
        .unwrap();

    {
        let mut tx = engine.begin();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(1),
                Value::text("oled Wi-Fi 7 laptop"),
                Value::Json(Json::parse(r#"{"panel":"oled","port":"USB-C"}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(2),
                Value::text("plain 2-in-1 laptop"),
                Value::Json(Json::parse(r#"{"panel":"ips","radio":"Wi-Fi"}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(3),
                Value::text("tablet"),
                Value::Json(Json::parse(r#"{"note":"oled","cable":"USB-C"}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let online = engine.verify(VerifyOptions::default()).unwrap();
    assert!(
        online.is_ok(),
        "online verify reported false positives on FTS JSON/hyphenated columns: {:?}",
        online.findings
    );
    assert!(online.indexes_checked >= 2);

    engine.close().unwrap();

    let offline = Engine::verify_offline(Arc::new(vfs), cfg, VerifyOptions::default()).unwrap();
    assert!(
        offline.is_ok(),
        "offline verify reported false positives on FTS JSON/hyphenated columns: {:?}",
        offline.findings
    );
    assert!(offline.indexes_checked >= 2);
}

#[test]
fn verify_json_bitmap_mixed_numeric_and_text_types_no_false_positive() {
    let vfs = SimVfs::new(0x50B0_4002);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let table_def = TableDefInput {
        name: rizzdb_core::ObjectName::in_public("vj"),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "j".to_owned(),
                data_type: DataType::Json,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    };
    let (tid, _) = engine.create_table(table_def).unwrap();
    let _ = engine
        .create_json_bitmap_index("vj_jb", tid, ColumnId::new(1))
        .unwrap();

    {
        let mut tx = engine.begin();
        for (id, payload) in [
            (1, r#"{"n":2,"f":1,"e":100}"#),
            (2, r#"{"n":"2","f":1.0,"e":1e2}"#),
            (3, r#"{"n":3,"f":"1.0","e":"100"}"#),
        ] {
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::Json(Json::parse(payload).unwrap()),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let online = engine.verify(VerifyOptions::default()).unwrap();
    assert!(
        online.is_ok(),
        "online verify reported false positives on mixed JSON numeric/text types: {:?}",
        online.findings
    );

    engine.close().unwrap();

    let offline = Engine::verify_offline(Arc::new(vfs), cfg, VerifyOptions::default()).unwrap();
    assert!(
        offline.is_ok(),
        "offline verify reported false positives on mixed JSON numeric/text types: {:?}",
        offline.findings
    );
}

#[cfg(unix)]
#[test]
#[allow(clippy::disallowed_methods)] // exercises real OS chmod a-w permissions via StdVfs
fn verify_offline_is_strictly_read_only_on_chmod_a_w_dir() {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "rizzdb-verify-ro-{}-{}",
        std::process::id(),
        0x50B0_4003u32
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        inline_value_threshold: 48,
        ..EngineConfig::default()
    };
    {
        let vfs: Arc<dyn Vfs> = Arc::new(rizzdb_log::StdVfs::new(&dir).unwrap());
        let engine = Engine::create(vfs, cfg.clone()).unwrap();
        let (tid, _) = engine.create_table(docs_table()).unwrap();
        let _ = engine
            .create_ordered_index_ready(
                "docs_cat_ord",
                tid,
                vec![ColumnId::new(1)],
                false,
                Duration::from_secs(30),
            )
            .unwrap();
        let _ = engine
            .create_index("docs_cat_bmp", tid, ColumnId::new(1))
            .unwrap();
        let _ = engine
            .create_json_bitmap_index("docs_meta_json", tid, ColumnId::new(3))
            .unwrap();
        let _ = engine
            .create_fulltext_index("docs_ft", tid, vec![ColumnId::new(2), ColumnId::new(3)])
            .unwrap();
        {
            let mut tx = engine.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(1),
                    Value::text("alpha"),
                    Value::text(&format!("Wi-Fi 7 {}", "payload ".repeat(20))),
                    Value::Json(Json::parse(r#"{"n":2,"panel":"oled"}"#).unwrap()),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        engine.checkpoint_flushing().unwrap();
        // Add an uncheckpointed commit (including an out-of-row `.blb`!) to confirm overlay replay
        // handles uncheckpointed WAL + blobs without mutating disk.
        {
            let mut tx = engine.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(2),
                    Value::text("beta"),
                    Value::text(&format!("USB-C {}", "uncheckpointed ".repeat(16))),
                    Value::Json(Json::parse(r#"{"n":"2","note":"oled"}"#).unwrap()),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        engine.close().unwrap();
    }

    let snapshot_dir =
        |root: &std::path::Path| -> BTreeMap<String, (Vec<u8>, std::time::SystemTime)> {
            let mut out = BTreeMap::new();
            for entry in std::fs::read_dir(root).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_file() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let bytes = std::fs::read(&path).unwrap();
                    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
                    out.insert(name, (bytes, mtime));
                }
            }
            out
        };

    let before = snapshot_dir(&dir);

    // Strip all write permissions recursively (`chmod -R a-w`).
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let ro_vfs: Arc<dyn Vfs> = Arc::new(rizzdb_log::StdVfs::open_read_only(&dir).unwrap());
    let report = Engine::verify_offline(ro_vfs, cfg, VerifyOptions::default()).unwrap();
    assert!(
        report.is_ok(),
        "read-only offline verify failed on healthy chmod a-w dir: {:?}",
        report.findings
    );
    let rec = report.recovery.as_ref().expect("recovery preview present");
    assert!(
        rec.replayed >= 1,
        "expected uncheckpointed WAL replay preview"
    );
    assert!(!rec.torn_tail);
    assert_eq!(rec.discarded_tail_bytes, 0);

    let after = snapshot_dir(&dir);
    assert_eq!(
        before, after,
        "offline verify must leave directory files, bytes, and mtimes byte-identical"
    );

    // Restore permissions and clean up.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn verify_offline_catches_damaged_wal_tails_and_corrupt_seg_without_mutating_disk() {
    let make_db = |seed: u64| -> (SimVfs, EngineConfig) {
        let (vfs, engine) = build_populated_db(RowStorage::Lsm, seed, ScrubConfig::default(), None);
        // Write one uncheckpointed commit after checkpoint so the final WAL segment holds frames.
        let tid = engine
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("docs"))
            .unwrap();
        {
            let mut tx = engine.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(999),
                    Value::text("alpha"),
                    Value::text("uncheckpointed tail frame for offline verify"),
                    Value::Json(Json::parse(r#"{"tier":"alpha","rank":9}"#).unwrap()),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        // Drop engine WITHOUT `close()` so the WAL segment holding commit 999 stays active/final
        // (simulating crash before clean seal).
        drop(engine);
        let cfg = EngineConfig {
            row_storage: RowStorage::Lsm,
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        (vfs, cfg)
    };

    let snapshot_vfs = |vfs: &SimVfs| -> Vec<(String, Vec<u8>)> {
        vfs.list()
            .unwrap()
            .into_iter()
            .map(|n| {
                let bytes = vfs.open_read(&n).unwrap().read_all().unwrap();
                (n, bytes)
            })
            .collect()
    };

    // 1. wal_flip_last: flip a bit in the last WAL segment -> WalCorrupted + torn_tail preview.
    {
        let (vfs, cfg) = make_db(0x50B0_4010);
        let wal = rizzdb_log::wal::list_segments(&vfs)
            .unwrap()
            .pop()
            .expect("wal segment")
            .1;
        let len = vfs.durable_content(&wal).unwrap().len();
        assert!(vfs.corrupt_synced_bit(&wal, len - 5, 0));
        let before = snapshot_vfs(&vfs);
        let report =
            Engine::verify_offline(Arc::new(vfs.clone()), cfg, VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::WalCorrupted),
            "wal_flip_last must be caught by verify_offline: {:?}",
            report.findings
        );
        let rec = report.recovery.as_ref().expect("recovery preview");
        assert!(rec.torn_tail);
        assert!(rec.discarded_tail_bytes > 0);
        assert_eq!(snapshot_vfs(&vfs), before, "verify_offline mutated VFS");
    }

    // 2. wal_truncate_mid: truncate last WAL segment mid-frame -> WalCorrupted + torn_tail preview.
    {
        let (vfs, cfg) = make_db(0x50B0_4011);
        let wal = rizzdb_log::wal::list_segments(&vfs)
            .unwrap()
            .pop()
            .expect("wal segment")
            .1;
        let orig = vfs.durable_content(&wal).unwrap();
        let trunc = &orig[..orig.len() - 12];
        vfs.remove(&wal).unwrap();
        let mut f = vfs.create(&wal).unwrap();
        f.append(trunc).unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();

        let before = snapshot_vfs(&vfs);
        let report =
            Engine::verify_offline(Arc::new(vfs.clone()), cfg, VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::WalCorrupted),
            "wal_truncate_mid must be caught by verify_offline: {:?}",
            report.findings
        );
        let rec = report.recovery.as_ref().expect("recovery preview");
        assert!(rec.torn_tail);
        assert!(rec.discarded_tail_bytes > 0);
        assert_eq!(snapshot_vfs(&vfs), before, "verify_offline mutated VFS");
    }

    // 3. wal_zero_from_mid: zero tail of last WAL segment mid-frame -> WalCorrupted.
    {
        let (vfs, cfg) = make_db(0x50B0_4012);
        let wal = rizzdb_log::wal::list_segments(&vfs)
            .unwrap()
            .pop()
            .expect("wal segment")
            .1;
        let mut data = vfs.durable_content(&wal).unwrap();
        let start = data.len() - 12;
        for b in &mut data[start..] {
            *b = 0;
        }
        vfs.remove(&wal).unwrap();
        let mut f = vfs.create(&wal).unwrap();
        f.append(&data).unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();

        let before = snapshot_vfs(&vfs);
        let report =
            Engine::verify_offline(Arc::new(vfs.clone()), cfg, VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::WalCorrupted),
            "wal_zero_from_mid must be caught by verify_offline: {:?}",
            report.findings
        );
        assert_eq!(snapshot_vfs(&vfs), before, "verify_offline mutated VFS");
    }

    // 4. Corrupt `.seg` file: caught as FileCorrupted (NOT masked by overlay rebuild!).
    {
        let (vfs, cfg) = make_db(0x50B0_4013);
        let seg = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(".seg"))
            .expect("seg file present");
        let len = vfs.durable_content(&seg).unwrap().len();
        assert!(vfs.corrupt_synced_bit(&seg, len / 2, 0));

        let before = snapshot_vfs(&vfs);
        let report =
            Engine::verify_offline(Arc::new(vfs.clone()), cfg, VerifyOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VerifyFindingKind::FileCorrupted && f.target == seg),
            "corrupt .seg {seg} must be caught by verify_offline: {:?}",
            report.findings
        );
        let rec = report.recovery.as_ref().expect("recovery preview");
        assert!(
            !rec.derived_rebuilt.is_empty(),
            "recovery preview should report derived rebuild on corrupt .seg"
        );
        assert_eq!(snapshot_vfs(&vfs), before, "verify_offline mutated VFS");
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // exercises real preallocated WAL files via StdVfs
fn verify_offline_preallocated_wal_discarded_tail_excludes_zero_padding() {
    let dir = std::env::temp_dir().join(format!(
        "rizzdb-verify-prealloc-{}-{}",
        std::process::id(),
        0x50B0_4020u32
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        durable: rizzdb_log::DurableConfig {
            segment_size: 1024 * 1024,
            preallocate: true,
            ..rizzdb_log::DurableConfig::default()
        },
        wal_preallocation: rizzdb_txn::WalPreallocation::On,
        ..EngineConfig::default()
    };
    {
        let vfs: Arc<dyn Vfs> = Arc::new(rizzdb_log::StdVfs::new(&dir).unwrap());
        let engine = Engine::create(vfs, cfg.clone()).unwrap();
        let (tid, _) = engine.create_table(docs_table()).unwrap();
        {
            let mut tx = engine.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(1),
                    Value::text("alpha"),
                    Value::text("preallocated wal frame"),
                    Value::Json(Json::parse(r#"{"k":1}"#).unwrap()),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        // Drop without `close()` so the 1 MiB preallocated segment remains active with trailing
        // preallocated zeros after the last committed frame.
        drop(engine);
    }

    let ro_vfs_check = rizzdb_log::StdVfs::open_read_only(&dir).unwrap();
    let wal_name = rizzdb_log::wal::list_segments(&ro_vfs_check)
        .unwrap()
        .pop()
        .expect("wal segment")
        .1;
    let wal_path = dir.join(&wal_name);
    let mut bytes = std::fs::read(&wal_path).unwrap();
    assert_eq!(bytes.len(), 1024 * 1024, "expected 1 MiB preallocated WAL");
    // Find the end of the non-zero WAL data and corrupt a byte in the final committed frame.
    let last_nonzero = bytes
        .iter()
        .rposition(|&b| b != 0)
        .expect("non-empty WAL frames");
    assert!(last_nonzero < 16 * 1024, "frames should be small");
    bytes[last_nonzero - 4] ^= 0x01;
    std::fs::write(&wal_path, &bytes).unwrap();

    let ro_vfs: Arc<dyn Vfs> = Arc::new(rizzdb_log::StdVfs::open_read_only(&dir).unwrap());
    let report = Engine::verify_offline(ro_vfs, cfg, VerifyOptions::default()).unwrap();
    let wal_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == VerifyFindingKind::WalCorrupted)
        .collect();
    assert_eq!(
        wal_findings.len(),
        1,
        "expected a single deduplicated WalCorrupted finding, got: {:?}",
        report.findings
    );
    let rec = report.recovery.as_ref().expect("recovery preview");
    assert!(rec.torn_tail, "expected torn_tail=true on corrupt frame");
    assert!(
        rec.discarded_tail_bytes > 0 && rec.discarded_tail_bytes < 4096,
        "discarded_tail_bytes must exclude preallocated trailing zeros (got {})",
        rec.discarded_tail_bytes
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn verify_online_accepts_checkpointed_cross_segment_chunked_commit_after_wal_cleanup() {
    let vfs = SimVfs::new(0x50B0_5001);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        durable: DurableConfig {
            segment_size: 1024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            run_target_bytes: 4096,
            l0_trigger: 2,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(2048),
        write_set_spill_bytes: 256,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (tid, _) = engine.create_table(docs_table()).unwrap();

    // Commit chunked transactions until one spans a WAL rollover where `KIND_TXN_CHUNK` sits in
    // an older segment and `KIND_TXN_COMMIT` lands at offset 28 of a newly rolled segment.
    let mut rolled = false;
    for batch in 0..8i64 {
        let segs_before = rizzdb_log::wal::list_segments(&vfs).unwrap();
        let mut tx = engine.begin();
        for i in 0..10i64 {
            let id = batch * 100 + i;
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text("alpha"),
                    Value::text(&format!("chunked row {id} {}", "x".repeat(120))),
                    Value::Json(Json::parse(r#"{"k":1}"#).unwrap()),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let segs_after = rizzdb_log::wal::list_segments(&vfs).unwrap();
        if segs_after.len() > segs_before.len() {
            rolled = true;
            // Checkpoint advances `min_replay_from` past the chunked commit and WAL cleanup
            // deletes the earlier segment holding `KIND_TXN_CHUNK`, leaving the rolled segment
            // whose first record is `KIND_TXN_COMMIT` (now covered by the manifest).
            engine.checkpoint_flushing().unwrap();
            let remaining = rizzdb_log::wal::list_segments(&vfs).unwrap();
            assert!(
                remaining.len() < segs_after.len(),
                "expected WAL cleanup to delete covered chunk segment after checkpoint"
            );
            let report = engine.verify(VerifyOptions::default()).unwrap();
            assert!(
                report.is_ok(),
                "online verify must use manifest min_replay_from (not lowered FileHold pin) for WAL replay checks; got {:?}",
                report.findings
            );
            let scrub = engine.scrub_step().unwrap();
            assert!(
                scrub.is_ok(),
                "scrub_step must remain clean after WAL cleanup; got {:?}",
                scrub.findings
            );
        }
    }
    assert!(
        rolled,
        "expected at least one cross-segment chunked commit rollover"
    );

    // Contrast: an uncheckpointed cross-segment chunked commit still pins its earlier chunk
    // segment, and online verify still catches bit-rot in that pinned segment.
    let segs_pre = rizzdb_log::wal::list_segments(&vfs).unwrap();
    let mut tx = engine.begin();
    for i in 0..16i64 {
        let id = 10_000 + i;
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(id),
                Value::text("beta"),
                Value::text(&format!(
                    "uncheckpointed chunked row {id} {}",
                    "y".repeat(180)
                )),
                Value::Json(Json::parse(r#"{"k":2}"#).unwrap()),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let segs_post = rizzdb_log::wal::list_segments(&vfs).unwrap();
    assert!(
        segs_post.len() > segs_pre.len(),
        "expected uncheckpointed chunked commit to span multiple WAL segments"
    );
    let clean = engine.verify(VerifyOptions::default()).unwrap();
    assert!(
        clean.is_ok(),
        "uncheckpointed cross-segment chunked commit should verify clean: {:?}",
        clean.findings
    );

    // Corrupt the pinned earlier segment holding chunks for the uncheckpointed commit.
    let earlier_seg = &segs_post[segs_post.len() - 2].1;
    let bytes = vfs.durable_content(earlier_seg).unwrap();
    assert!(vfs.corrupt_synced_bit(earlier_seg, 32.min(bytes.len() - 1), 0));
    let corrupt = engine.verify(VerifyOptions::default()).unwrap();
    assert!(
        corrupt
            .findings
            .iter()
            .any(|f| f.kind == VerifyFindingKind::WalCorrupted && f.target == *earlier_seg),
        "expected WalCorrupted on pinned earlier chunk segment {earlier_seg}, got {:?}",
        corrupt.findings
    );
}

#[test]
fn verify_online_and_offline_classify_transient_blob_and_seg_io_errors_without_false_corruption() {
    let vfs = SimVfs::new(0x50B0_6001);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        inline_value_threshold: 48,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let (tid, _) = engine.create_table(docs_table()).unwrap();
    let _ = engine
        .create_index("docs_cat_bmp", tid, ColumnId::new(1))
        .unwrap();
    let _ = engine
        .create_json_bitmap_index("docs_meta_json", tid, ColumnId::new(3))
        .unwrap();
    let _ = engine
        .create_fulltext_index("docs_ft", tid, vec![ColumnId::new(2), ColumnId::new(3)])
        .unwrap();
    {
        let mut tx = engine.begin();
        for id in 1..=12i64 {
            let body = if id % 2 == 0 {
                format!("alpha inline doc {id}")
            } else {
                format!("alpha blob doc {id} {}", "payload ".repeat(24))
            };
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text("alpha"),
                    Value::text(&body),
                    Value::Json(Json::parse(r#"{"tier":"alpha","rank":1}"#).unwrap()),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint_flushing().unwrap();

    let files = vfs.list().unwrap();
    let blob_name = files
        .iter()
        .find(|n| n.ends_with(".blb"))
        .expect("expected out-of-row .blb file")
        .clone();
    let seg_name = files
        .iter()
        .find(|n| n.ends_with(".seg"))
        .expect("expected persisted .seg file")
        .clone();

    // 1. Online verify with transient I/O error on `.blb`: must emit `IoError`, never false
    // `BlobMissing`, `BlobCorrupted`, or `IndexMismatch` on mixed inline/out-of-row tables.
    vfs.fail_reads_matching(&blob_name);
    let online_blob = engine.verify(VerifyOptions::default()).unwrap();
    vfs.clear_faults();
    assert!(
        online_blob
            .findings
            .iter()
            .any(|f| f.kind == VerifyFindingKind::IoError && f.target == blob_name),
        "online verify must classify blob read I/O failure as IoError, got {:?}",
        online_blob.findings
    );
    assert!(
        !online_blob.findings.iter().any(|f| matches!(
            f.kind,
            VerifyFindingKind::BlobMissing
                | VerifyFindingKind::BlobCorrupted
                | VerifyFindingKind::IndexMismatch
        )),
        "online verify must not emit false BlobMissing/BlobCorrupted/IndexMismatch on transient IoError: {:?}",
        online_blob.findings
    );

    engine.close().unwrap();

    // 2. Offline verify with transient I/O error on `.blb`: must emit `IoError`, never false
    // `BlobMissing` or `IndexMismatch`.
    vfs.fail_reads_matching(&blob_name);
    let offline_blob =
        Engine::verify_offline(Arc::new(vfs.clone()), cfg.clone(), VerifyOptions::default())
            .unwrap();
    vfs.clear_faults();
    assert!(
        offline_blob
            .findings
            .iter()
            .any(|f| f.kind == VerifyFindingKind::IoError && f.target == blob_name),
        "offline verify must classify blob read I/O failure as IoError, got {:?}",
        offline_blob.findings
    );
    assert!(
        !offline_blob.findings.iter().any(|f| matches!(
            f.kind,
            VerifyFindingKind::BlobMissing
                | VerifyFindingKind::BlobCorrupted
                | VerifyFindingKind::IndexMismatch
        )),
        "offline verify must not emit false BlobMissing/BlobCorrupted/IndexMismatch on transient IoError: {:?}",
        offline_blob.findings
    );

    // 3. Offline verify with transient I/O error on `.seg`: must emit `IoError` (including typed
    // recovery rebuild classification), never false `FileCorrupted`.
    vfs.fail_reads_matching(&seg_name);
    let offline_seg =
        Engine::verify_offline(Arc::new(vfs.clone()), cfg, VerifyOptions::default()).unwrap();
    vfs.clear_faults();
    assert!(
        offline_seg
            .findings
            .iter()
            .any(|f| f.kind == VerifyFindingKind::IoError),
        "offline verify must classify segment read I/O failure as IoError, got {:?}",
        offline_seg.findings
    );
    assert!(
        !offline_seg
            .findings
            .iter()
            .any(|f| f.kind == VerifyFindingKind::FileCorrupted),
        "offline verify must not misclassify transient segment IoError as FileCorrupted: {:?}",
        offline_seg.findings
    );
}

#[test]
#[allow(clippy::disallowed_methods)] // ADR-0011: concurrent test caller threads driving scrub + close
fn scrub_step_aborts_cooperatively_on_engine_close() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    use rizzdb_core::Error;
    use rizzdb_log::{VfsFile, VfsLock, VfsReadFile};

    struct CloseHookState {
        armed: AtomicBool,
        paused_once: AtomicBool,
        released: AtomicBool,
        opens_after_release: AtomicUsize,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    struct CloseHookVfs {
        inner: SimVfs,
        state: Arc<CloseHookState>,
    }

    impl Vfs for CloseHookVfs {
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }

        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }

        fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
            if self.state.armed.load(Ordering::Acquire) {
                if self.state.released.load(Ordering::Acquire) {
                    self.state
                        .opens_after_release
                        .fetch_add(1, Ordering::SeqCst);
                } else if name.ends_with(".seg")
                    && !self.state.paused_once.swap(true, Ordering::AcqRel)
                {
                    if let Some(tx) = self.state.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.state.release_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                    self.state.released.store(true, Ordering::Release);
                }
            }
            self.inner.open_read(name)
        }

        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.inner.list()
        }

        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.inner.rename(from, to)
        }

        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.inner.remove(name)
        }

        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.inner.sync_dir()
        }

        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }

        fn lock(&self) -> rizzdb_core::Result<Box<dyn VfsLock>> {
            self.inner.lock()
        }

        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.inner.exists(name)
        }

        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    for (label, column_primary) in [("row", false), ("column", true)] {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let state = Arc::new(CloseHookState {
            armed: AtomicBool::new(false),
            paused_once: AtomicBool::new(false),
            released: AtomicBool::new(false),
            opens_after_release: AtomicUsize::new(0),
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let sim = SimVfs::new(9301 + u64::from(column_primary));
        let vfs = Arc::new(CloseHookVfs {
            inner: sim.clone(),
            state: Arc::clone(&state),
        });
        let sink = Arc::new(RecordingSink::new());
        let mut cfg = EngineConfig {
            row_storage: RowStorage::Lsm,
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
            scrub: ScrubConfig {
                enabled: false,
                max_files_per_step: 64,
                ..ScrubConfig::default()
            },
            events: sink.clone(),
            ..EngineConfig::default()
        };
        if column_primary {
            cfg.column_primary_tables = vec!["docs".to_owned()];
        }
        let engine = Arc::new(Engine::create(vfs, cfg).unwrap());
        let (tid, _) = engine.create_table(docs_table()).unwrap();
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
                let body = format!("quantum storage document {id} {}", "payload ".repeat(24));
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

        let seg_count = sim
            .list()
            .unwrap()
            .iter()
            .filter(|n| n.ends_with(".seg"))
            .count();
        assert!(
            seg_count >= 2,
            "[{label}] expected at least 2 .seg files on disk, got {seg_count}"
        );

        // Arm the VFS hook right before starting scrub_step in a background thread.
        state.armed.store(true, Ordering::Release);
        let scrub_engine = Arc::clone(&engine);
        let scrub_handle = std::thread::spawn(move || scrub_engine.scrub_step());

        // Wait deterministically until scrub_step opens its first `.seg` target.
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("scrub_step should enter .seg verification");

        // Trigger concurrent Engine::close_shared() and wait until CloseGate is flipped closed.
        let close_engine = Arc::clone(&engine);
        let close_handle = std::thread::spawn(move || close_engine.close_shared());
        while !matches!(engine.scrub_step(), Err(Error::Closed)) {
            std::thread::yield_now();
        }

        // Release the paused `.seg` read: scrub_step must immediately abort with Error::Closed
        // inside verify_all_blocks_cancellable / before the next batch target without opening
        // remaining files or emitting false corruption events.
        release_tx.send(()).unwrap();
        let scrub_res = scrub_handle.join().unwrap();
        let close_res = close_handle.join().unwrap();
        assert!(
            matches!(scrub_res, Err(Error::Closed)),
            "[{label}] expected scrub_step to abort with Error::Closed, got {scrub_res:?}"
        );
        assert!(
            close_res.is_ok(),
            "[{label}] expected clean close_shared() after scrub abort, got {close_res:?}"
        );
        assert_eq!(
            state.opens_after_release.load(Ordering::SeqCst),
            0,
            "[{label}] scrub_step must not open additional files after Engine::close()"
        );
        assert!(
            !sink
                .lines()
                .iter()
                .any(|line| line.contains("scrub_corruption")),
            "[{label}] cooperative close abort must not emit ScrubCorruption events: {:?}",
            sink.lines()
        );
    }
}

#[allow(clippy::disallowed_methods)] // deterministic multi-thread online verify vs Engine::close()
fn assert_verify_online_cross_structure_aborts_on_close(label: &str, column_primary: bool) {
    use rizzdb_core::Error;
    use rizzdb_log::{VfsFile, VfsLock, VfsReadFile};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    struct PauseBlobVfs {
        inner: SimVfs,
        armed: AtomicBool,
        blob_opens: AtomicUsize,
        paused: AtomicBool,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl Vfs for PauseBlobVfs {
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
            if name.ends_with(".blb") && self.armed.load(Ordering::Acquire) {
                // First `.blb` open during online verify is file-level (`verify_blob_file_on_vfs`);
                // subsequent `.blb` open is cross-structure row resolution (`ro.resolve_row`).
                let n = self.blob_opens.fetch_add(1, Ordering::SeqCst);
                if n >= 1 && !self.paused.swap(true, Ordering::AcqRel) {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release_rx.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(10));
                    }
                }
            }
            self.inner.open_read(name)
        }
        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.inner.remove(name)
        }
        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.inner.rename(from, to)
        }
        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.inner.sync_dir()
        }
        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.inner.list()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> rizzdb_core::Result<Box<dyn VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.inner.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let vfs = Arc::new(PauseBlobVfs {
        inner: SimVfs::new(0x50B0_8001 + u64::from(column_primary)),
        armed: AtomicBool::new(false),
        blob_opens: AtomicUsize::new(0),
        paused: AtomicBool::new(false),
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
    });
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        inline_value_threshold: 64,
        maintenance: Maintenance::Manual,
        lsm: LsmConfig {
            run_target_bytes: 4096,
            l0_trigger: 2,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(2048),
        ..EngineConfig::default()
    };
    if column_primary {
        cfg.column_primary_tables = vec!["docs".to_owned()];
    }
    let engine = Arc::new(Engine::create(vfs.clone(), cfg).unwrap());
    let (tid, _) = engine.create_table(docs_table()).unwrap();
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

    for batch in 0..4i64 {
        let mut tx = engine.begin();
        for offset in 0..4i64 {
            let i = batch * 4 + offset;
            let body = format!(
                "cross-structure close test doc {i} {}",
                "blobdata ".repeat(20)
            );
            let meta = Json::parse(&format!(r#"{{"tier":"t{}","n":{i}}}"#, i % 4)).unwrap();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("c{}", i % 4)),
                    Value::text(&body),
                    Value::Json(meta),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    for _ in 0..8 {
        let _ = engine.maintain();
        let _ = engine.maintain_storage();
    }
    engine.checkpoint_flushing().unwrap();
    let ts = engine.visible_ts();
    let _ = engine.wait_index_ready(ord_id, Duration::from_secs(2));
    let _ = engine.wait_for_index(bmp_id, ts, Duration::from_secs(2));
    let _ = engine.wait_for_index(json_id, ts, Duration::from_secs(2));
    let _ = engine.wait_for_index(fts_id, ts, Duration::from_secs(2));

    // Arm the hook right before starting online `verify()`.
    vfs.armed.store(true, Ordering::Release);
    let verify_engine = Arc::clone(&engine);
    let verify_handle = std::thread::spawn(move || verify_engine.verify(VerifyOptions::default()));

    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("online verify should enter cross-structure .blb resolution");

    let close_engine = Arc::clone(&engine);
    let close_handle = std::thread::spawn(move || close_engine.close_shared());
    while !matches!(engine.verify(VerifyOptions::default()), Err(Error::Closed)) {
        std::thread::yield_now();
    }

    release_tx.send(()).unwrap();
    let verify_res = verify_handle.join().unwrap();
    let close_res = close_handle.join().unwrap();
    assert!(
        matches!(verify_res, Err(Error::Closed)),
        "[{label}] online verify cross-structure check must abort cooperatively with Error::Closed, got {verify_res:?}"
    );
    assert!(
        close_res.is_ok(),
        "[{label}] expected clean close_shared() after cross-structure abort, got {close_res:?}"
    );
}

#[test]
fn verify_online_cross_structure_aborts_cooperatively_on_engine_close_row() {
    assert_verify_online_cross_structure_aborts_on_close("row", false);
}

#[test]
fn verify_online_cross_structure_aborts_cooperatively_on_engine_close_column() {
    assert_verify_online_cross_structure_aborts_on_close("column", true);
}

#[test]
fn seg_orch_pre_io_blob_budget_rejects_before_vfs_read() {
    use rizzdb_core::ctx::{Resources, SharedResources};
    use rizzdb_core::{Error, KeyRange};
    use rizzdb_log::{VfsFile, VfsLock, VfsReadFile};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingBlobVfs {
        inner: SimVfs,
        blob_opens: AtomicUsize,
    }

    impl Vfs for CountingBlobVfs {
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
            if name.ends_with(".blb") {
                self.blob_opens.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.open_read(name)
        }
        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.inner.remove(name)
        }
        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.inner.rename(from, to)
        }
        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.inner.sync_dir()
        }
        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.inner.list()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> rizzdb_core::Result<Box<dyn VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.inner.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    struct TightResources {
        limit: usize,
        used: AtomicUsize,
    }

    impl Resources for TightResources {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::SeqCst);
            if prev + bytes > self.limit {
                self.used.fetch_sub(bytes, Ordering::SeqCst);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev + bytes,
                    budget: self.limit,
                });
            }
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::SeqCst);
        }
        fn remaining_bytes(&self) -> Option<usize> {
            Some(self.limit.saturating_sub(self.used.load(Ordering::SeqCst)))
        }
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

    for (label, column_primary) in [("row", false), ("column", true)] {
        let vfs = Arc::new(CountingBlobVfs {
            inner: SimVfs::new(0x50B0_8101 + u64::from(column_primary)),
            blob_opens: AtomicUsize::new(0),
        });
        let mut cfg = EngineConfig {
            row_storage: RowStorage::Lsm,
            inline_value_threshold: 64,
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        if column_primary {
            cfg.column_primary_tables = vec!["docs".to_owned()];
        }
        let engine = Engine::create(vfs.clone(), cfg).unwrap();
        let (tid, _) = engine.create_table(docs_table()).unwrap();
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

        // Commit a small baseline row and make all indexes ready.
        {
            let mut tx = engine.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(1),
                    Value::text("base"),
                    Value::text("seed"),
                    Value::Json(Json::parse(r#"{"k":"v"}"#).unwrap()),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        for _ in 0..32 {
            let _ = engine.maintain();
            let _ = engine.maintain_storage();
        }
        let ts = engine.visible_ts();
        let _ = engine.wait_index_ready(ord_id, Duration::from_secs(2));
        let _ = engine.wait_for_index(bmp_id, ts, Duration::from_secs(2));
        let _ = engine.wait_for_index(json_id, ts, Duration::from_secs(2));
        let _ = engine.wait_for_index(fts_id, ts, Duration::from_secs(2));

        // Open a fresh txn that inserts an uncommitted row with >1 KiB out-of-row `.blb` values
        // in `cat`, `body`, and `meta`.
        let mut tx = engine.begin();
        let big_cat = "c".repeat(2048);
        let big_body = format!("needle {}", "w".repeat(4096));
        let big_json = Json::parse(&format!(r#"{{"k":"{}"}}"#, "j".repeat(4096))).unwrap();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(2),
                Value::text(&big_cat),
                Value::text(&big_body),
                Value::Json(big_json),
            ]),
        )
        .unwrap();

        // Reset VFS `.blb` open counter and enter a tight 1 KiB budget (< 2 KiB BlobRef.len).
        vfs.blob_opens.store(0, Ordering::SeqCst);
        let tight = Arc::new(TightResources {
            limit: 1024,
            used: AtomicUsize::new(0),
        });
        let _stmt = tx.enter_statement(SharedResources::new(tight.clone()));

        assert!(
            matches!(
                tx.index_range(ord_id, &KeyRange::all(), None),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] index_range must reject oversized uncommitted BlobRef before VFS read"
        );
        assert!(
            matches!(
                tx.index_scan(bmp_id, &Value::text("base"), &[ColumnId::new(2)]),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] index_scan must reject oversized uncommitted BlobRef before VFS read"
        );
        assert!(
            matches!(
                tx.index_lookup(bmp_id, &Value::text("base")),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] index_lookup must reject oversized uncommitted BlobRef before VFS read"
        );
        assert!(
            matches!(
                tx.json_bitmap_eval(json_id, &[]),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] json_bitmap_eval must reject oversized uncommitted BlobRef before VFS read"
        );
        assert!(
            matches!(
                tx.fts_search("docs_body_fts", "needle", None, 10),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] fts_search must reject oversized uncommitted BlobRef before VFS read"
        );
        assert_eq!(
            vfs.blob_opens.load(Ordering::SeqCst),
            0,
            "[{label}] pre-I/O ReadBudget check must perform 0 .blb VFS opens when bref.len > budget"
        );
        assert_eq!(
            tight.used.load(Ordering::SeqCst),
            0,
            "[{label}] tight budget must have zero leaked reservations"
        );

        drop(_stmt);
        drop(tx);
        engine.close().unwrap();
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // spawns concurrent online verify thread alongside DROP INDEX + GC
fn verify_online_concurrent_ordered_drop_index_and_maintenance_pin() {
    use rizzdb_log::{VfsFile, VfsLock, VfsReadFile};
    use rizzdb_txn::{PinPolicy, RetentionBudget, SimClock};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    struct PauseCrossBlobVfs {
        inner: SimVfs,
        armed: AtomicBool,
        blob_opens: AtomicUsize,
        paused: AtomicBool,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl Vfs for PauseCrossBlobVfs {
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
            if self.armed.load(Ordering::Acquire) && name.ends_with(".blb") {
                let n = self.blob_opens.fetch_add(1, Ordering::AcqRel);
                // First `.blb` open is file-level scrub; second `.blb` open is inside
                // cross-structure row resolution after `ordered_ixs` have been collected.
                if n >= 1 && !self.paused.swap(true, Ordering::AcqRel) {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release_rx.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(10));
                    }
                }
            }
            self.inner.open_read(name)
        }
        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.inner.remove(name)
        }
        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.inner.rename(from, to)
        }
        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.inner.list()
        }
        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.inner.sync_dir()
        }
        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.inner.exists(name)
        }
        fn lock(&self) -> rizzdb_core::Result<Box<dyn VfsLock>> {
            self.inner.lock()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    for (label, column_primary) in [("row", false), ("column", true)] {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let vfs = Arc::new(PauseCrossBlobVfs {
            inner: SimVfs::new(0x50B0_8201 + u64::from(column_primary)),
            armed: AtomicBool::new(false),
            blob_opens: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let clock = SimClock::new();
        let clock_dyn: Arc<dyn rizzdb_txn::Clock> = clock.clone();
        let mut cfg = EngineConfig {
            row_storage: RowStorage::Lsm,
            inline_value_threshold: 64,
            maintenance: Maintenance::Manual,
            clock: clock_dyn,
            pin_policy: PinPolicy {
                read_write_limit: Duration::from_secs(60),
                read_only_guarantee: Duration::ZERO,
                retention_budget: RetentionBudget::Fixed(1),
            },
            ..EngineConfig::default()
        };
        if column_primary {
            cfg.column_primary_tables = vec!["docs".to_owned()];
        }
        let engine = Arc::new(Engine::create(vfs.clone(), cfg).unwrap());
        let tbl_def = TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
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
                    name: "tag".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        };
        let (tid, _) = engine.create_table(tbl_def).unwrap();
        let (ord_id, _) = engine
            .create_ordered_index("docs_cat_ord", tid, vec![ColumnId::new(1)], false)
            .unwrap();
        let (uord_id, _) = engine
            .create_ordered_index("docs_tag_uord", tid, vec![ColumnId::new(2)], true)
            .unwrap();

        for i in 0..32i64 {
            let mut tx = engine.begin();
            let body = format!("ordered drop test doc {i} {}", "blobval ".repeat(20));
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("c{}", i % 4)),
                    Value::text(&format!("t{i}")),
                    Value::text(&body),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        for _ in 0..32 {
            let _ = engine.maintain();
            let _ = engine.maintain_storage();
        }
        engine.checkpoint_flushing().unwrap();
        let _ = engine.wait_index_ready(ord_id, Duration::from_secs(2));
        let _ = engine.wait_index_ready(uord_id, Duration::from_secs(2));

        // Arm the pause hook and launch online `verify()` on a background thread.
        vfs.armed.store(true, Ordering::Release);
        let verify_engine = Arc::clone(&engine);
        let verify_handle =
            std::thread::spawn(move || verify_engine.verify(VerifyOptions::default()));

        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("online verify should enter cross-structure .blb resolution");

        // 1. Online `verify()` must hold a non-revocable `MaintenancePurpose::Verify` pin.
        let ages = engine.pin_ages();
        assert_eq!(
            ages.verify.count, 1,
            "[{label}] expected active MaintenancePurpose::Verify pin while verify() is running"
        );
        assert_eq!(
            ages.read_only.count, 0,
            "[{label}] online verify() must not use a revocable ReadOnly pin"
        );

        // 2. Drop both non-unique and unique ordered indexes concurrently while verify() is mid-scan.
        engine.drop_index(ord_id).unwrap();
        engine.drop_index(uord_id).unwrap();

        // 3. Apply concurrent overwrites, advance SimClock past `read_only_guarantee = 0`, and run
        //    GC retention with `RetentionBudget::Fixed(1)` — verify()'s Maintenance pin must stay
        //    protected and unrevoked.
        for round in 0..8i64 {
            let mut tx = engine.begin();
            let body = format!("updated round {round} {}", "gcdata ".repeat(24));
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(100 + round),
                    Value::text("newcat"),
                    Value::text(&format!("newtag{round}")),
                    Value::text(&body),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        clock.advance(Duration::from_secs(10));
        for _ in 0..16 {
            let _ = engine.maintain();
            let _ = engine.maintain_storage();
        }
        assert_eq!(
            engine.pin_ages().verify.count,
            1,
            "[{label}] GC retention must never revoke MaintenancePurpose::Verify pin"
        );

        // Release verify() and confirm clean completion with zero false findings.
        release_tx.send(()).unwrap();
        let report = verify_handle
            .join()
            .unwrap()
            .expect("online verify must succeed across concurrent ordered DROP INDEX and GC");
        assert!(
            report.findings.is_empty(),
            "[{label}] concurrent ordered DROP INDEX + GC must produce 0 false findings, got: {:?}",
            report.findings
        );
        assert_eq!(
            engine.pin_ages().verify.count,
            0,
            "[{label}] verify maintenance pin must be released on completion"
        );
        engine.close_shared().unwrap();
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // spawns concurrent close thread during active verify/scrub
fn verify_and_scrub_cancel_mid_file_for_wal_run_and_blob_row_and_column() {
    use rizzdb_core::Error;
    use rizzdb_log::blob::verify_blob_file_full_cancellable;
    use rizzdb_log::files::{FileKind, file_name};
    use rizzdb_log::manifest::TableComponent;
    use rizzdb_log::wal::{
        list_segments, verify_wal_segment_file_cancellable, verify_wal_segments_cancellable,
    };
    use rizzdb_log::{VfsFile, VfsLock, VfsReadFile};
    use rizzdb_lsm::colblock::BlockFormat;
    use rizzdb_lsm::{RunHandle, Tree};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    struct TargetHook {
        suffix: &'static str,
        reads: AtomicUsize,
        trigger_at: AtomicUsize,
        cancel_flag: Mutex<Option<Arc<AtomicBool>>>,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        paused: AtomicBool,
    }

    impl TargetHook {
        fn new(suffix: &'static str) -> Arc<Self> {
            Arc::new(Self {
                suffix,
                reads: AtomicUsize::new(0),
                trigger_at: AtomicUsize::new(usize::MAX),
                cancel_flag: Mutex::new(None),
                entered_tx: Mutex::new(None),
                release_rx: Mutex::new(None),
                paused: AtomicBool::new(false),
            })
        }

        fn reset_count(&self) {
            self.reads.store(0, Ordering::Release);
            self.trigger_at.store(usize::MAX, Ordering::Release);
            *self.cancel_flag.lock().unwrap() = None;
            *self.entered_tx.lock().unwrap() = None;
            *self.release_rx.lock().unwrap() = None;
            self.paused.store(false, Ordering::Release);
        }

        fn arm_cancel(&self, at: usize, flag: Arc<AtomicBool>) {
            self.reset_count();
            *self.cancel_flag.lock().unwrap() = Some(flag);
            self.trigger_at.store(at, Ordering::Release);
        }

        fn arm_pause(
            &self,
            at: usize,
            entered_tx: mpsc::Sender<()>,
            release_rx: mpsc::Receiver<()>,
        ) {
            self.reset_count();
            *self.entered_tx.lock().unwrap() = Some(entered_tx);
            *self.release_rx.lock().unwrap() = Some(release_rx);
            self.trigger_at.store(at, Ordering::Release);
        }

        fn on_read(&self) {
            let n = self.reads.fetch_add(1, Ordering::AcqRel) + 1;
            if n >= self.trigger_at.load(Ordering::Acquire) {
                if let Some(flag) = self.cancel_flag.lock().unwrap().as_ref() {
                    flag.store(true, Ordering::Release);
                }
                if !self.paused.swap(true, Ordering::AcqRel) {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release_rx.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(10));
                    }
                }
            }
        }
    }

    struct HookedReadFile {
        inner: Box<dyn VfsReadFile>,
        hook: Option<Arc<TargetHook>>,
    }

    impl VfsReadFile for HookedReadFile {
        fn len(&self) -> rizzdb_core::Result<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, len: usize) -> rizzdb_core::Result<Vec<u8>> {
            if let Some(h) = &self.hook {
                h.on_read();
            }
            self.inner.read_at(offset, len)
        }
    }

    struct HookedVfs {
        inner: SimVfs,
        hooks: Vec<Arc<TargetHook>>,
    }

    impl Vfs for HookedVfs {
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
            let inner = self.inner.open_read(name)?;
            let hook = self
                .hooks
                .iter()
                .find(|h| name.ends_with(h.suffix))
                .cloned();
            Ok(Box::new(HookedReadFile { inner, hook }))
        }
        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.inner.remove(name)
        }
        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.inner.rename(from, to)
        }
        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.inner.list()
        }
        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.inner.sync_dir()
        }
        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.inner.exists(name)
        }
        fn lock(&self) -> rizzdb_core::Result<Box<dyn VfsLock>> {
            self.inner.lock()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    for (label, storage) in [("row", RowStorage::Lsm), ("column", RowStorage::Column)] {
        let run_hook = TargetHook::new(".run");
        let blob_hook = TargetHook::new(".blb");
        let wal_hook = TargetHook::new(".log");
        let sim = SimVfs::new(0x50B0_9100 + u64::from(matches!(storage, RowStorage::Column)));
        let vfs = Arc::new(HookedVfs {
            inner: sim.clone(),
            hooks: vec![run_hook.clone(), blob_hook.clone(), wal_hook.clone()],
        });
        let cfg = EngineConfig {
            row_storage: storage,
            inline_value_threshold: 64,
            maintenance: Maintenance::Manual,
            durable: DurableConfig {
                segment_size: 4 * 1024,
                preallocate: false,
                ..DurableConfig::default()
            },
            lsm: LsmConfig {
                block_bytes: 4 * 1024,
                ..LsmConfig::tiny()
            },
            scrub: ScrubConfig {
                enabled: false,
                max_files_per_step: 64,
                interval: Duration::ZERO,
                bytes_per_sec: 0,
            },
            ..EngineConfig::default()
        };
        let engine = Arc::new(Engine::create(vfs.clone(), cfg.clone()).unwrap());
        let (tid, _) = engine.create_table(docs_table()).unwrap();

        // Populate enough rows to produce multi-block `.run`, multi-chunk `.blb`, and multi-frame
        // / multi-segment `.wal` files.
        for batch in 0..4i64 {
            let mut tx = engine.begin();
            for j in 0..16i64 {
                let id = batch * 16 + j;
                let big = if id % 4 == 0 {
                    format!("blob-{id}-{}", "B".repeat(72 * 1024))
                } else {
                    format!("row-{id}-{}", "R".repeat(512))
                };
                tx.insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(id),
                        Value::text(&format!("cat{}", id % 8)),
                        Value::text(&big),
                        Value::Json(Json::parse(&format!(r#"{{"id":{id}}}"#)).unwrap()),
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        for _ in 0..32 {
            let _ = engine.maintain_storage();
            let _ = engine.maintain();
        }
        engine.checkpoint_flushing().unwrap();

        // Add post-checkpoint inline commits across multiple WAL segments (keeping values <=
        // `inline_value_threshold` so payloads stay in `.log` rather than spilling to `.blb`).
        for k in 0..200i64 {
            let mut tx = engine.begin();
            let pad = "W".repeat(48);
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(1000 + k),
                    Value::text("wal"),
                    Value::text(&pad),
                    Value::Null,
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        // 1. Direct unit-level per-block/chunk/frame cooperative cancellation checks.
        let plan = rizzdb_log::recovery::plan(&(Arc::new(sim.clone()) as Arc<dyn Vfs>)).unwrap();
        let row_run = match plan.manifest.tables.get(&tid) {
            Some(TableComponent::Lsm(lsm)) => lsm
                .rows
                .levels
                .iter()
                .flatten()
                .next()
                .cloned()
                .expect("at least one .run file"),
            other => panic!("[{label}] expected LSM table, got {other:?}"),
        };
        let row_format = if matches!(storage, RowStorage::Column) {
            let tdef = &plan.history.meta_at(plan.history.last_ts()).tables[&tid].def;
            BlockFormat::Columns(Arc::from(
                tdef.columns
                    .iter()
                    .map(|c| rizzdb_lsm::colblock::ColumnSpec {
                        data_type: c.data_type,
                        nullable: c.nullable,
                    })
                    .collect::<Vec<_>>(),
            ))
        } else {
            BlockFormat::Entries
        };
        let handle = RunHandle::open_format(&sim, &row_run, Tree::Rows, tid, &row_format).unwrap();
        let run_calls = AtomicUsize::new(0);
        let run_err = handle
            .verify_all_blocks_cancellable(&|| {
                if run_calls.fetch_add(1, Ordering::AcqRel) >= 2 {
                    Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert!(
            matches!(run_err, Error::QueryCancelled { .. }),
            "[{label}] expected QueryCancelled from run verify, got {run_err:?}"
        );
        assert_eq!(run_calls.load(Ordering::Acquire), 3);

        let blob_ref = plan
            .manifest
            .blobs
            .values()
            .next()
            .expect("at least one .blb file")
            .file;
        let blob_calls = AtomicUsize::new(0);
        let blob_err = verify_blob_file_full_cancellable(&sim, blob_ref, &|| {
            if blob_calls.fetch_add(1, Ordering::AcqRel) >= 2 {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(
            matches!(blob_err, Error::QueryCancelled { .. }),
            "[{label}] expected QueryCancelled from blob verify, got {blob_err:?}"
        );
        assert_eq!(blob_calls.load(Ordering::Acquire), 3);

        let wal_segs = list_segments(&sim).unwrap();
        assert!(!wal_segs.is_empty(), "[{label}] expected WAL segments");
        let wal_calls = AtomicUsize::new(0);
        let wal_err =
            verify_wal_segments_cancellable(&sim, plan.manifest.min_replay_from(), false, &|| {
                if wal_calls.fetch_add(1, Ordering::AcqRel) >= 2 {
                    Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert!(
            matches!(wal_err, Error::QueryCancelled { .. }),
            "[{label}] expected QueryCancelled from verify_wal_segments, got {wal_err:?}"
        );
        assert_eq!(wal_calls.load(Ordering::Acquire), 3);

        let seg_name = &wal_segs.last().unwrap().1;
        let seg_calls = AtomicUsize::new(0);
        let seg_err = verify_wal_segment_file_cancellable(&sim, seg_name, true, &|| {
            if seg_calls.fetch_add(1, Ordering::AcqRel) >= 2 {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(
            matches!(seg_err, Error::QueryCancelled { .. }),
            "[{label}] expected QueryCancelled from verify_wal_segment_file, got {seg_err:?}"
        );
        assert_eq!(seg_calls.load(Ordering::Acquire), 3);

        // 2. Measure full baseline read counts for `.run`, `.blb`, `.wal` during `verify()`.
        for h in [&run_hook, &blob_hook, &wal_hook] {
            h.reset_count();
        }
        let baseline_opts = VerifyOptions {
            check_cross_structures: false,
            check_orphans: false,
        };
        let clean = engine.verify(baseline_opts).unwrap();
        assert!(
            clean.is_ok(),
            "[{label}] baseline verify failed: {:?}",
            clean.findings
        );
        let full_run_reads = run_hook.reads.load(Ordering::Acquire);
        let full_blob_reads = blob_hook.reads.load(Ordering::Acquire);
        let full_wal_reads = wal_hook.reads.load(Ordering::Acquire);
        assert!(
            full_run_reads > 4 && full_blob_reads > 4 && full_wal_reads > 4,
            "[{label}] expected multi-read files (run={full_run_reads}, blb={full_blob_reads}, wal={full_wal_reads})"
        );

        // 3. Interrupt `verify_cancellable` mid-file on `.run`, `.blb`, and `.wal` and assert
        //    strictly fewer VFS reads than the uncancelled baseline.
        for (target_name, hook, full_reads) in [
            (".run", &run_hook, full_run_reads),
            (".blb", &blob_hook, full_blob_reads),
            (".wal", &wal_hook, full_wal_reads),
        ] {
            for h in [&run_hook, &blob_hook, &wal_hook] {
                h.reset_count();
            }
            let cancel = Arc::new(AtomicBool::new(false));
            hook.arm_cancel(2, Arc::clone(&cancel));
            let err = engine
                .verify_cancellable(baseline_opts, Some(Arc::clone(&cancel)))
                .unwrap_err();
            assert!(
                matches!(err, Error::QueryCancelled { .. }),
                "[{label}/{target_name}] expected QueryCancelled, got {err:?}"
            );
            let observed = hook.reads.load(Ordering::Acquire);
            assert!(
                observed < full_reads,
                "[{label}/{target_name}] expected mid-file abort ({observed} < {full_reads})"
            );
        }

        // 4. Interrupt `scrub_step()` via concurrent `Engine::close_shared()` mid-file on `.blb`
        //    and confirm it aborts cooperatively with `Error::Closed` rather than hanging or
        //    reporting corruption.
        for h in [&run_hook, &blob_hook, &wal_hook] {
            h.reset_count();
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        blob_hook.arm_pause(2, entered_tx, release_rx);

        let scrub_engine = Arc::clone(&engine);
        let scrub_handle = std::thread::spawn(move || scrub_engine.scrub_step());
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("scrub_step should enter .blb verification");

        let close_engine = Arc::clone(&engine);
        let close_handle = std::thread::spawn(move || close_engine.close_shared());
        // Wait briefly until `is_closed()` is visible, then release the paused VFS read.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !engine.is_closed() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            engine.is_closed(),
            "[{label}] close_shared must flip close flag"
        );
        release_tx.send(()).unwrap();

        let scrub_res = scrub_handle.join().unwrap();
        assert!(
            matches!(scrub_res, Err(Error::Closed)),
            "[{label}] scrub_step must abort cooperatively with Error::Closed, got {scrub_res:?}"
        );
        close_handle.join().unwrap().unwrap();
        let _ = file_name(blob_ref.id, FileKind::Blob);
    }
}

#[test]
fn verify_seg_envelope_checks_footer_crc_and_rejects_family_mismatch() {
    use rizzdb_core::{BitmapColumn, IndexId};
    use rizzdb_log::checkpoint::manifest_name;
    use rizzdb_log::files::{FileKind, file_name};
    use rizzdb_log::manifest::{IndexSegmentFamily, ManifestV2};

    let (vfs, cfg) = {
        let vfs = SimVfs::new(0x50B0_9201);
        let cfg = EngineConfig {
            row_storage: RowStorage::Column,
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
        let (tid, _) = engine.create_table(docs_table()).unwrap();
        let (bm_id, _) = engine
            .create_bitmap_index(
                "docs_cat_bm",
                tid,
                &[BitmapColumn {
                    column: ColumnId::new(1),
                    bands: None,
                }],
            )
            .unwrap();
        for i in 0..32i64 {
            let mut tx = engine.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("c{}", i % 4)),
                    Value::text("body"),
                    Value::Null,
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        for _ in 0..16 {
            let _ = engine.maintain();
            let _ = engine.maintain_storage();
        }
        engine.checkpoint_flushing().unwrap();
        let _ = engine.wait_index_ready(bm_id, Duration::from_secs(2));
        engine.close().unwrap();
        (vfs, cfg)
    };

    let rewrite_manifest = |target_vfs: &SimVfs, mutate: &mut dyn FnMut(&mut ManifestV2)| {
        let plan =
            rizzdb_log::recovery::plan(&(Arc::new(target_vfs.clone()) as Arc<dyn Vfs>)).unwrap();
        let mut m = plan.manifest.clone();
        mutate(&mut m);
        let name = manifest_name(m.n);
        let bytes = m.encode(0x1234_5678).unwrap();
        target_vfs.remove(&name).unwrap();
        let mut f = target_vfs.create(&name).unwrap();
        f.append(&bytes).unwrap();
        f.sync().unwrap();
        target_vfs.sync_dir().unwrap();
    };

    // 1. Manifest segment family disagrees with catalog IndexKind -> FileCorrupted finding.
    {
        let mismatch_vfs = vfs.crash(0x50B0_9202);
        rewrite_manifest(&mismatch_vfs, &mut |m| {
            let entry = m
                .index_segments
                .values_mut()
                .next()
                .expect("bitmap segment entry in manifest");
            assert_eq!(entry.family, IndexSegmentFamily::Bitmap);
            entry.family = IndexSegmentFamily::Fulltext;
        });
        let report = Engine::verify_offline(
            Arc::new(mismatch_vfs),
            cfg.clone(),
            VerifyOptions {
                check_cross_structures: false,
                check_orphans: false,
            },
        )
        .unwrap();
        assert!(
            report.findings.iter().any(|f| {
                f.kind == VerifyFindingKind::FileCorrupted
                    && f.detail.contains("disagrees with catalog index kind")
            }),
            "expected family mismatch FileCorrupted finding, got: {:?}",
            report.findings
        );
    }

    // 2. Envelope-only fallback (no catalog IndexDef) must still verify `footer_crc` against
    //    manifest and catch tail corruption.
    {
        use rizzdb_log::files::FileId;
        let env_vfs = vfs.crash(0x50B0_9203);
        let copy_fid = FileId(9999);
        let seg_file = file_name(copy_fid, FileKind::IndexSegment);
        let mut orig_seg_name = String::new();
        rewrite_manifest(&env_vfs, &mut |m| {
            let mut extra = m
                .index_segments
                .values()
                .next()
                .cloned()
                .expect("bitmap segment entry in manifest");
            orig_seg_name = file_name(
                extra.segments().next().expect("segment ref").file.id,
                FileKind::IndexSegment,
            );
            extra.index = IndexId::new(9999);
            if let Some(base) = extra.base.as_mut() {
                base.file.id = copy_fid;
            } else if let Some(first) = extra.deltas.first_mut() {
                first.file.id = copy_fid;
            }
            // Add alongside existing catalog index so manifest validation succeeds while
            // IndexId(9999) takes the envelope-only (`idx_def == None`) path.
            m.next_file_id = FileId(10_000);
            m.index_segments.insert(IndexId::new(9999), extra);
        });
        let orig_bytes = env_vfs.durable_content(&orig_seg_name).unwrap();
        let mut f = env_vfs.create(&seg_file).unwrap();
        f.append(&orig_bytes).unwrap();
        f.sync().unwrap();
        env_vfs.sync_dir().unwrap();
        assert!(env_vfs.corrupt_synced_bit(&seg_file, orig_bytes.len() - 1, 0));

        let report = Engine::verify_offline(
            Arc::new(env_vfs),
            cfg,
            VerifyOptions {
                check_cross_structures: false,
                check_orphans: false,
            },
        )
        .unwrap();
        assert!(
            report.findings.iter().any(|f| {
                f.kind == VerifyFindingKind::FileCorrupted
                    && f.target == seg_file
                    && f.detail.contains("footer CRC")
            }),
            "envelope-only .seg verify must catch footer_crc corruption, got: {:?}",
            report.findings
        );
    }
}

#[test]
fn batch_stream_json_projection_accounts_extracted_bytes() {
    use rizzdb_core::JsonPathProj;

    let vfs = SimVfs::new(0x50B0_9301);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs), cfg).unwrap();
    let (tid, _) = engine.create_table(docs_table()).unwrap();

    let mut tx = engine.begin();
    // 16 rows * 512 KiB = 8 MiB > CHUNK_BYTES (4 MiB), while 16 < FIRST_BATCH_ROWS so batches
    // only split if extracted JSON projection bytes are accounted into `current_bytes`.
    let payload = "X".repeat(512 * 1024);
    for i in 0..16i64 {
        let doc = format!(r#"{{"payload":"{payload}"}}"#);
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(i),
                Value::text("c"),
                Value::text("b"),
                Value::Json(Json::parse(&doc).unwrap()),
            ]),
        )
        .unwrap();
    }
    let proj = [JsonPathProj {
        column: ColumnId::new(3),
        path: "payload".to_owned(),
        target_type: DataType::Text,
    }];
    let cols = [ColumnId::new(0)];
    let mut stream = tx
        .table_columns_json(tid, &cols, &[], &[], &[], &proj)
        .unwrap();
    let mut batches = 0usize;
    let mut total_rows = 0usize;
    for res in stream.by_ref() {
        let b = res.unwrap();
        batches += 1;
        total_rows += b.row_ids.len();
    }
    assert_eq!(total_rows, 16);
    assert!(
        batches > 1,
        "16 rows x 512 KiB extracted JSON projections must split across CHUNK_BYTES, got {batches}"
    );
    drop(stream);
    drop(tx);
    engine.close().unwrap();
}

#[test]
fn verify_and_scrub_isolate_seg_handles_from_file_pool_and_wire_cancel_arc() {
    use rizzdb_core::{BitmapColumn, Error};
    use std::sync::atomic::AtomicBool;

    let vfs = SimVfs::new(0x50B0_9401);
    let cfg = EngineConfig {
        row_storage: RowStorage::Column,
        maintenance: Maintenance::Manual,
        lsm: rizzdb_txn::LsmConfig {
            max_open_runs: 3,
            ..rizzdb_txn::LsmConfig::tiny()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs), cfg).expect("create engine");
    let (tid, _) = engine.create_table(docs_table()).expect("create docs");
    let (bm_id, _) = engine
        .create_bitmap_index(
            "docs_cat_bm",
            tid,
            &[BitmapColumn {
                column: ColumnId::new(1),
                bands: None,
            }],
        )
        .expect("create bitmap index");
    let (json_id, _) = engine
        .create_json_bitmap_index("docs_meta_jbm", tid, ColumnId::new(3))
        .expect("create json bitmap index");
    let (fts_id, _) = engine
        .create_fulltext_index("docs_body_fts", tid, vec![ColumnId::new(2)])
        .expect("create fts index");

    for i in 0..96i64 {
        let mut tx = engine.begin();
        let doc = format!(r#"{{"tag":"t{}","n":{i}}}"#, i % 6);
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(i),
                Value::text(&format!("cat{}", i % 5)),
                Value::text(&format!("document body alpha{} beta{}", i % 7, i)),
                Value::Json(Json::parse(&doc).expect("valid json")),
            ]),
        )
        .expect("insert");
        tx.commit().expect("commit");
    }
    for _ in 0..24 {
        let _ = engine.maintain();
        let _ = engine.maintain_storage();
    }
    engine.checkpoint_flushing().expect("checkpoint");
    for _ in 0..8 {
        let _ = engine.maintain();
        let _ = engine.maintain_storage();
    }
    let _ = fts_id;

    // Warm the FilePool with live `.run` and `.seg` handles up to capacity.
    {
        let ro = engine.begin_read_only();
        let mut rows = 0usize;
        ro.scan_chunks(tid, |chunk| {
            rows += chunk.len();
            Ok(true)
        })
        .expect("warm scan");
        assert_eq!(rows, 96);
        let bm_facets = ro.facet_counts(bm_id).expect("warm bitmap");
        assert!(!bm_facets.is_empty());
        let j_hits = ro
            .json_bitmap_eval(
                json_id,
                &[rizzdb_txn::JsonBitmapPred::Values {
                    path: "tag",
                    values: &[Value::text("t0")],
                }],
            )
            .expect("warm json");
        assert!(!j_hits.is_empty());
        let fts_hits = ro
            .fts_search("docs_body_fts", "alpha0", None, 100)
            .expect("warm fts");
        assert!(fts_hits.total_hits > 0);
    }

    let evictions_before = engine.lsm_stats().run_file_evictions;

    // 1. Online file-level verify must not evict live FilePool handles.
    let report = engine
        .verify(VerifyOptions {
            check_cross_structures: false,
            check_orphans: false,
        })
        .expect("verify");
    assert!(report.is_ok(), "unexpected findings: {:?}", report.findings);
    assert_eq!(
        engine.lsm_stats().run_file_evictions,
        evictions_before,
        "verify() must isolate temporary .seg handles and cause zero live FilePool evictions"
    );

    // 2. Full background scrub cycle must not evict live FilePool handles.
    for _ in 0..8 {
        let step = engine.scrub_step().expect("scrub_step");
        assert!(
            step.findings.is_empty(),
            "unexpected scrub findings: {:?}",
            step.findings
        );
    }
    assert_eq!(
        engine.lsm_stats().run_file_evictions,
        evictions_before,
        "scrub_step() must isolate temporary .seg handles and cause zero live FilePool evictions"
    );

    // 3. `verify_cancellable` with cross-structure checks enabled propagates cancellation promptly.
    let cancel = Arc::new(AtomicBool::new(true));
    let err = engine
        .verify_cancellable(VerifyOptions::default(), Some(cancel))
        .expect_err("pre-set cancel must abort verify_cancellable");
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );

    engine.close().expect("close");
}

#[test]
fn verify_with_cancel_propagates_exact_cancel_kinds() {
    use rizzdb_core::{CancelKind, Error};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let vfs = SimVfs::new(0x50B0_7022);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs), cfg).unwrap();
    let (tid, _) = engine.create_table(docs_table()).unwrap();
    let _ = engine
        .create_index("docs_cat_bmp", tid, ColumnId::new(1))
        .unwrap();
    {
        let mut tx = engine.begin();
        for id in 1..=16i64 {
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(if id % 2 == 0 { "even" } else { "odd" }),
                    Value::text(&format!("verify cancel kind doc {id}")),
                    Value::Json(Json::parse(r#"{"k":1}"#).unwrap()),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint_flushing().unwrap();

    // 1. Pre-tripped StatementTimeout / Shutdown / MemoryPressure propagate verbatim without
    //    mutating the caller's atomic `cancel_flag`.
    for kind in [
        CancelKind::StatementTimeout,
        CancelKind::Shutdown,
        CancelKind::MemoryPressure,
    ] {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let err = engine
            .verify_with_cancel(
                VerifyOptions::default(),
                Some(Arc::clone(&cancel_flag)),
                Arc::new(move || Err(Error::cancelled(kind))),
            )
            .expect_err("pre-tripped check_cancel must abort verify_with_cancel");
        assert!(
            matches!(err, Error::QueryCancelled { kind: got, .. } if got == kind),
            "expected {kind:?}, got {err:?}"
        );
        assert!(
            !cancel_flag.load(Ordering::Acquire),
            "check_cancel failure must not mutate caller cancel_flag"
        );
    }

    // 2. Trip mid-verify (first file phase, then later cross-structure phase) and confirm the
    //    exact CancelKind survives VerifyCtx and VerifyResources.
    let baseline_calls = {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let report = engine
            .verify_with_cancel(
                VerifyOptions::default(),
                Some(Arc::new(AtomicBool::new(false))),
                Arc::new(move || {
                    calls_cb.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }),
            )
            .expect("baseline verify_with_cancel must pass");
        assert!(report.is_ok(), "unexpected findings: {:?}", report.findings);
        calls.load(Ordering::Relaxed)
    };
    assert!(
        baseline_calls >= 6,
        "expected multiple cancel checkpoints, saw {baseline_calls}"
    );
    for (trip_at, kind) in [
        (3, CancelKind::StatementTimeout),
        (4, CancelKind::MemoryPressure),
        (5, CancelKind::UserRequest),
        (baseline_calls - 1, CancelKind::Shutdown),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let err = engine
            .verify_with_cancel(
                VerifyOptions::default(),
                Some(Arc::clone(&cancel_flag)),
                Arc::new(move || {
                    let n = calls_cb.fetch_add(1, Ordering::Relaxed) + 1;
                    if n >= trip_at {
                        return Err(Error::cancelled(kind));
                    }
                    Ok(())
                }),
            )
            .expect_err("mid-verify check_cancel must abort");
        assert!(
            matches!(err, Error::QueryCancelled { kind: got, .. } if got == kind),
            "trip_at={trip_at}: expected {kind:?}, got {err:?}"
        );
        assert!(
            !cancel_flag.load(Ordering::Acquire),
            "trip_at={trip_at}: must not mutate caller cancel_flag"
        );
    }

    engine.close().expect("close");
}

#[test]
fn verify_offline_respects_cooperative_cancel_flag() {
    use rizzdb_core::Error;
    use std::sync::atomic::AtomicBool;

    let vfs = SimVfs::new(0x50B0_7011);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
    let (tid, _) = engine.create_table(docs_table()).unwrap();
    let _ = engine
        .create_index("docs_cat_bmp", tid, ColumnId::new(1))
        .unwrap();
    let _ = engine
        .create_json_bitmap_index("docs_meta_json", tid, ColumnId::new(3))
        .unwrap();
    let _ = engine
        .create_fulltext_index("docs_ft", tid, vec![ColumnId::new(2)])
        .unwrap();
    {
        let mut tx = engine.begin();
        for id in 1..=20i64 {
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(if id % 2 == 0 { "even" } else { "odd" }),
                    Value::text(&format!("offline cancel doc {id}")),
                    Value::Json(Json::parse(r#"{"k":1}"#).unwrap()),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    engine.checkpoint_flushing().unwrap();
    engine.close().unwrap();

    // 1. Pre-tripped cancel flag aborts immediately with `Error::QueryCancelled`.
    let pre_cancel = Arc::new(AtomicBool::new(true));
    let err = Engine::verify_offline_cancellable(
        Arc::new(vfs.clone()),
        cfg.clone(),
        VerifyOptions::default(),
        Some(pre_cancel),
    )
    .expect_err("pre-tripped cancel must abort verify_offline_cancellable");
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );

    // 2. Mid-run cancellation (triggered on the 3rd `open_read`) aborts cleanly with
    //    `Error::QueryCancelled` without mutating the underlying VFS.
    #[derive(Debug)]
    struct TripAfterReadsVfs {
        inner: SimVfs,
        reads: std::sync::atomic::AtomicUsize,
        trip_at: usize,
        cancel: Arc<AtomicBool>,
    }
    impl Vfs for TripAfterReadsVfs {
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsReadFile>> {
            let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
            if n >= self.trip_at {
                self.cancel
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            self.inner.open_read(name)
        }
        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.inner.list()
        }
        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.inner.rename(from, to)
        }
        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.inner.remove(name)
        }
        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.inner.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.inner.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    let mid_cancel = Arc::new(AtomicBool::new(false));
    let wrapped = Arc::new(TripAfterReadsVfs {
        inner: vfs.clone(),
        reads: std::sync::atomic::AtomicUsize::new(0),
        trip_at: 3,
        cancel: Arc::clone(&mid_cancel),
    });
    let err = Engine::verify_offline_cancellable(
        wrapped,
        cfg.clone(),
        VerifyOptions::default(),
        Some(mid_cancel),
    )
    .expect_err("mid-run cancel must abort verify_offline_cancellable");
    assert!(
        matches!(err, Error::QueryCancelled { .. }),
        "expected QueryCancelled on mid-run cancel, got {err:?}"
    );

    // 3. Uncancelled run completes cleanly.
    let uncancelled = Arc::new(AtomicBool::new(false));
    let ok = Engine::verify_offline_cancellable(
        Arc::new(vfs),
        cfg,
        VerifyOptions::default(),
        Some(uncancelled),
    )
    .expect("uncancelled verify_offline_cancellable");
    assert!(ok.is_ok(), "unexpected findings: {:?}", ok.findings);
}

#[test]
fn verify_detects_same_cardinality_rowid_swaps_across_bitmap_pos1_bands_json_and_fts() {
    use rizzdb_core::{Bands, BitmapColumn, Json};
    use rizzdb_log::manifest::{IndexSegmentFamily, ManifestV2};

    let build_vfs = |swap: Option<&str>| -> SimVfs {
        let vfs = SimVfs::new(0x5A1E_0001);
        let cfg = EngineConfig {
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::new(vfs.clone()), cfg).expect("create engine");
        let (tbl, _) = engine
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
                        name: "region".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "price".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "payload".to_owned(),
                        data_type: DataType::Json,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "body".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .expect("create table");

        let bands = Bands::new(DataType::Int64, vec![Value::Int64(100), Value::Int64(200)])
            .expect("valid bands");
        engine
            .create_bitmap_index(
                "idx_bm",
                tbl,
                &[
                    BitmapColumn::plain(ColumnId::new(1)),
                    BitmapColumn::plain(ColumnId::new(2)),
                    BitmapColumn {
                        column: ColumnId::new(3),
                        bands: Some(bands),
                    },
                ],
            )
            .expect("create bitmap index");
        engine
            .create_json_bitmap_index("idx_jbm", tbl, ColumnId::new(4))
            .expect("create json bitmap index");
        engine
            .create_fulltext_index("idx_fts", tbl, vec![ColumnId::new(5)])
            .expect("create fts index");

        let r0_region = if swap == Some("bm_pos1") { "us" } else { "eu" };
        let r1_region = if swap == Some("bm_pos1") { "eu" } else { "us" };
        let r0_price = if swap == Some("bm_bands") { 150 } else { 50 };
        let r1_price = if swap == Some("bm_bands") { 50 } else { 150 };
        let r0_json = if swap == Some("json") {
            r#"{"k":"y"}"#
        } else {
            r#"{"k":"x"}"#
        };
        let r1_json = if swap == Some("json") {
            r#"{"k":"x"}"#
        } else {
            r#"{"k":"y"}"#
        };
        let r0_body = if swap == Some("fts") { "beta" } else { "alpha" };
        let r1_body = if swap == Some("fts") { "alpha" } else { "beta" };

        let rows = [
            (1, "a", r0_region, r0_price, r0_json, r0_body),
            (2, "a", r1_region, r1_price, r1_json, r1_body),
            (3, "b", "eu", 50, r#"{"k":"x"}"#, "alpha"),
            (4, "b", "us", 150, r#"{"k":"y"}"#, "beta"),
        ];
        let mut tx = engine.begin();
        for (id, cat, region, price, js, body) in rows {
            tx.insert(
                tbl,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(cat),
                    Value::text(region),
                    Value::Int64(price),
                    Value::Json(Json::parse(js).unwrap()),
                    Value::text(body),
                ]),
            )
            .expect("insert");
        }
        tx.commit().expect("commit").expect("committed");
        engine.checkpoint_flushing().expect("checkpoint");
        engine.close().expect("close");
        vfs
    };

    let base_vfs = build_vfs(None);
    let cfg = EngineConfig {
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let clean = Engine::verify_offline(
        Arc::new(base_vfs.clone()),
        cfg.clone(),
        VerifyOptions::default(),
    )
    .expect("clean verify_offline");
    assert!(clean.is_ok(), "clean db findings: {:?}", clean.findings);

    let read_manifest = |vfs: &SimVfs| -> (String, ManifestV2) {
        let mname = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("MANIFEST-"))
            .max()
            .expect("manifest file");
        let bytes = vfs.open_read(&mname).unwrap().read_all().unwrap();
        let m = ManifestV2::decode_checked(&mname, &bytes).expect("decode manifest");
        (mname, m)
    };

    for (swap_label, target_family) in [
        ("bm_pos1", IndexSegmentFamily::Bitmap),
        ("bm_bands", IndexSegmentFamily::Bitmap),
        ("json", IndexSegmentFamily::JsonBitmap),
        ("fts", IndexSegmentFamily::Fulltext),
    ] {
        let swapped_vfs = build_vfs(Some(swap_label));
        let (_, swapped_m) = read_manifest(&swapped_vfs);
        let test_vfs = base_vfs.clone();
        let (mname, mut test_m) = read_manifest(&test_vfs);

        let (&idx_id, swapped_entry) = swapped_m
            .index_segments
            .iter()
            .find(|(_, e)| e.family == target_family)
            .expect("target family entry in swapped manifest");
        let swapped_seg = swapped_entry.base.expect("base segment in swapped db");
        let swapped_seg_name = rizzdb_log::files::file_name(
            swapped_seg.file.id,
            rizzdb_log::files::FileKind::IndexSegment,
        );
        let swapped_seg_bytes = swapped_vfs
            .open_read(&swapped_seg_name)
            .unwrap()
            .read_all()
            .unwrap();

        let test_entry = test_m
            .index_segments
            .get_mut(&idx_id)
            .expect("target family entry in test manifest");
        let test_seg = test_entry.base.as_mut().expect("base segment in test db");
        let test_seg_name = rizzdb_log::files::file_name(
            test_seg.file.id,
            rizzdb_log::files::FileKind::IndexSegment,
        );
        test_vfs.remove(&test_seg_name).unwrap();
        let mut f = test_vfs.create(&test_seg_name).unwrap();
        f.append(&swapped_seg_bytes).unwrap();
        f.sync().unwrap();
        test_seg.file.len = swapped_seg.file.len;
        test_seg.file.footer_crc = swapped_seg.file.footer_crc;

        let new_m_bytes = test_m.encode(0x55AA_1234).expect("encode manifest");
        test_vfs.remove(&mname).unwrap();
        let mut mf = test_vfs.create(&mname).unwrap();
        mf.append(&new_m_bytes).unwrap();
        mf.sync().unwrap();

        let report =
            Engine::verify_offline(Arc::new(test_vfs), cfg.clone(), VerifyOptions::default())
                .expect("verify_offline on swapped seg");
        assert!(
            !report.findings.iter().any(|f| matches!(
                f.kind,
                VerifyFindingKind::FileCorrupted | VerifyFindingKind::ManifestCorrupted
            )),
            "[{swap_label}] swapped seg should be internally valid, got {:?}",
            report.findings
        );
        assert!(
            report.findings.iter().any(|f| {
                f.kind == VerifyFindingKind::IndexMismatch
                    && f.detail.contains("RowId set mismatch")
            }),
            "[{swap_label}] expected IndexMismatch with RowId set mismatch, got {:?}",
            report.findings
        );
    }
}

#[test]
fn verify_online_and_offline_cancel_mid_scan_and_mid_replay() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let vfs = SimVfs::new(0xCA4C_E102);
    let cfg = EngineConfig {
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).expect("create");
    let (tbl, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("cancel_tbl"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "val".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .expect("create table");
    let mut tx = engine.begin();
    for i in 0..200i64 {
        tx.insert(
            tbl,
            Row::new(vec![Value::Int64(i), Value::text(&format!("row-{i}"))]),
        )
        .unwrap();
    }
    tx.commit().unwrap().unwrap();
    engine.checkpoint_flushing().unwrap();

    // 1. Online `verify_cancellable`: flip the shared `Arc<AtomicBool>` AFTER `verify_cancellable`
    //    begins (via `verify_hook`), verifying live propagation into cross-structure scans.
    let live_cancel = Arc::new(AtomicBool::new(false));
    let hook_cancel = Arc::clone(&live_cancel);
    engine.set_verify_hook(Some(Arc::new(move || {
        hook_cancel.store(true, Ordering::Release);
    })));
    let err = engine
        .verify_cancellable(VerifyOptions::default(), Some(live_cancel))
        .expect_err("mid-run live Arc<AtomicBool> flip must cancel verify_cancellable");
    assert!(
        matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {err:?}"
    );
    engine.set_verify_hook(None);

    // 2. Append 80 uncheckpointed WAL commits, then drop engine without checkpointing so Step B
    //    offline verification must replay them from WAL.
    for i in 200..280i64 {
        let mut t = engine.begin();
        t.insert(
            tbl,
            Row::new(vec![Value::Int64(i), Value::text(&format!("wal-{i}"))]),
        )
        .unwrap();
        t.commit().unwrap().unwrap();
    }
    drop(engine);

    // Wrapper that flips `cancel` only once Step B opens WAL segments for overlay replay
    // (after Step A's `plan_cancellable` and `verify_wal_on_vfs` have already read the WAL).
    struct TripOnStepBWalReplayVfs {
        inner: SimVfs,
        wal_opens: AtomicUsize,
        trip_at: usize,
        cancel: Arc<AtomicBool>,
    }

    impl Vfs for TripOnStepBWalReplayVfs {
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsReadFile>> {
            if name.starts_with("wal-") && name.ends_with(".log") {
                let n = self.wal_opens.fetch_add(1, Ordering::AcqRel) + 1;
                if n >= self.trip_at {
                    self.cancel.store(true, Ordering::Release);
                }
            }
            self.inner.open_read(name)
        }
        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.inner.list()
        }
        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.inner.rename(from, to)
        }
        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.inner.remove(name)
        }
        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.inner.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.inner.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    // Count how many WAL opens Step A + Step B perform when uncancelled, then trip inside Step B.
    let probe_cancel = Arc::new(AtomicBool::new(false));
    let probe_vfs = Arc::new(TripOnStepBWalReplayVfs {
        inner: vfs.clone(),
        wal_opens: AtomicUsize::new(0),
        trip_at: usize::MAX,
        cancel: probe_cancel,
    });
    let full = Engine::verify_offline_cancellable(
        probe_vfs.clone(),
        cfg.clone(),
        VerifyOptions::default(),
        None,
    )
    .expect("uncancelled offline verify");
    assert!(full.is_ok(), "unexpected findings: {:?}", full.findings);
    let total_wal_opens = probe_vfs.wal_opens.load(Ordering::Acquire);
    assert!(
        total_wal_opens >= 3,
        "expected Step A + Step B WAL opens, got {total_wal_opens}"
    );

    let replay_cancel = Arc::new(AtomicBool::new(false));
    let trip_vfs = Arc::new(TripOnStepBWalReplayVfs {
        inner: vfs,
        wal_opens: AtomicUsize::new(0),
        trip_at: total_wal_opens,
        cancel: Arc::clone(&replay_cancel),
    });
    let err = Engine::verify_offline_cancellable(
        trip_vfs,
        cfg,
        VerifyOptions::default(),
        Some(replay_cancel),
    )
    .expect_err("mid-Step-B WAL replay cancel must abort verify_offline_cancellable");
    assert!(
        matches!(err, rizzdb_core::Error::QueryCancelled { .. }),
        "expected QueryCancelled during Step B WAL replay, got {err:?}"
    );
}
