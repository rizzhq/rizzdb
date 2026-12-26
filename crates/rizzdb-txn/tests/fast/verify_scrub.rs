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
        name: "vf".to_owned(),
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
        name: "vj".to_owned(),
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
        let tid = engine.begin_read_only().table("docs").unwrap();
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

#[test]
#[allow(clippy::disallowed_methods)] // deterministic multi-thread online verify vs Engine::close()
fn verify_online_cross_structure_aborts_cooperatively_on_engine_close() {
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

    for (label, column_primary) in [("row", false), ("column", true)] {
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

        for i in 0..96i64 {
            let mut tx = engine.begin();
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

        // Arm the hook right before starting online `verify()`.
        vfs.armed.store(true, Ordering::Release);
        let verify_engine = Arc::clone(&engine);
        let verify_handle =
            std::thread::spawn(move || verify_engine.verify(VerifyOptions::default()));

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
            name: "docs".to_owned(),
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
