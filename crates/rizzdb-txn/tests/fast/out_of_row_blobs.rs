//! Out-of-row storage for large values (`ADR-0089`):
//! - parity across `RowStorage::Lsm`, `RowStorage::Column`, and `RowStorage::Reference` for
//!   `Text`, `Json`, and `Bytes` values above `inline_value_threshold` (including `> 16 MiB` and
//!   `bulk_load` direct & fallback paths),
//! - zero `.blb` reads on unprojected wide-row scans, gather-only `.blb` reads on filtered scans,
//!   and zero `.blb` reads/rewrites on small-column `update_columns` patches,
//! - secondary indexes (ordered/unique, bitmap, JSON bitmap, FTS) over out-of-row values live and
//!   across WAL crash replay,
//! - crash recovery (WAL-referenced unmanifested `.blb` preserved and registered, uncommitted
//!   orphan `.blb` swept, corrupt/missing `.blb` rejected),
//! - online backup + restore (including WAL-committed unmanifested `.blb`),
//! - MVCC GC with pinned snapshots (overwritten/deleted/dropped `.blb` stays readable until the
//!   pin drops and is then removed from disk).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Json, Key, KeyRange, Row, TableDefInput, Value,
};
use rizzdb_log::vfs::{VfsFile, VfsLock, VfsReadFile};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{BackupOptions, Engine, EngineConfig, JsonBitmapPred, LsmConfig, RowStorage};

/// Counting `Vfs` wrapper that counts `read_at` calls on `.blb` files.
struct BlobCountingVfs {
    inner: Arc<SimVfs>,
    blob_reads: Arc<AtomicUsize>,
}

struct CountingReadFile {
    inner: Box<dyn VfsReadFile>,
    counter: Option<Arc<AtomicUsize>>,
}

impl VfsReadFile for CountingReadFile {
    fn len(&self) -> rizzdb_core::Result<u64> {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, len: usize) -> rizzdb_core::Result<Vec<u8>> {
        if let Some(c) = &self.counter {
            c.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.read_at(offset, len)
    }
}

impl Vfs for BlobCountingVfs {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
        self.inner.create(name)
    }

    fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
        self.inner.open(name)
    }

    fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
        let inner = self.inner.open_read(name)?;
        let counter = name.ends_with(".blb").then(|| Arc::clone(&self.blob_reads));
        Ok(Box::new(CountingReadFile { inner, counter }))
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

    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> rizzdb_core::Result<u64> {
        self.inner.export(name, len, dest, to)
    }
}

fn wide_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "tag".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "body".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
            ColumnDef {
                name: "doc".to_owned(),
                data_type: DataType::Json,
                nullable: true,
            },
            ColumnDef {
                name: "raw".to_owned(),
                data_type: DataType::Bytes,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::new(0)],
    }
}

fn cfg_for(storage: RowStorage, threshold: usize) -> EngineConfig {
    let mut cfg = EngineConfig {
        row_storage: storage,
        inline_value_threshold: threshold,
        maintenance: rizzdb_txn::Maintenance::Manual,
        lsm: LsmConfig {
            run_target_bytes: 32 << 10,
            level_base_bytes: 64 << 10,
            checkpoint_wal_bytes: 1 << 20,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(16 << 10),
        ..EngineConfig::default()
    };
    cfg.durable.preallocate = false;
    cfg
}

fn blob_files(vfs: &SimVfs) -> Vec<String> {
    let mut files: Vec<String> = vfs
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".blb"))
        .collect();
    files.sort();
    files
}

fn json_val(s: &str) -> Value {
    Value::Json(Json::parse(s).unwrap())
}

#[test]
fn parity_across_all_storages_crud_abort_savepoint_and_reopen() {
    for storage in [RowStorage::Lsm, RowStorage::Column, RowStorage::Reference] {
        let vfs = Arc::new(SimVfs::new(9001 + storage as u64));
        let cfg = cfg_for(storage, 128);
        let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
        let (tid, _) = e.create_table(wide_table("items")).unwrap();

        let big_text_1 = "T1-".repeat(200);
        let big_json_1 = format!("{{\"k\":\"v1\",\"pad\":\"{}\"}}", "a".repeat(300));
        let big_bytes_1 = vec![0x5Au8; 512];

        // Aborted transaction must clean up its uncommitted `.blb` file on drop.
        {
            let mut aborted = e.begin();
            aborted
                .insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(999),
                        Value::Int64(0),
                        Value::text(&"aborted-".repeat(100)),
                        Value::Null,
                        Value::Null,
                    ]),
                )
                .unwrap();
            assert!(!blob_files(&vfs).is_empty());
            // Read-your-own-write before drop resolves the staged blob cleanly.
            let got = aborted
                .get_by_pk(tid, &[Value::Int64(999)])
                .unwrap()
                .unwrap();
            assert_eq!(got.1.values()[2], Value::text(&"aborted-".repeat(100)));
        }
        assert!(
            blob_files(&vfs).is_empty(),
            "aborted txn must remove uncommitted .blb files ({storage:?})"
        );

        // Savepoint rollback + committed insert + read-your-own-writes.
        let mut tx = e.begin();
        let rid1 = tx
            .insert(
                tid,
                Row::new(vec![
                    Value::Int64(1),
                    Value::Int64(10),
                    Value::text(&big_text_1),
                    json_val(&big_json_1),
                    Value::bytes(big_bytes_1.as_slice()),
                ]),
            )
            .unwrap();
        let sp = tx.savepoint();
        tx.insert(
            tid,
            Row::new(vec![
                Value::Int64(2),
                Value::Int64(20),
                Value::text(&"rolled-back-".repeat(100)),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap();
        tx.rollback_to(sp);
        assert!(tx.get_by_pk(tid, &[Value::Int64(2)]).unwrap().is_none());
        assert_eq!(
            tx.get(tid, rid1).unwrap().unwrap().values()[2],
            Value::text(&big_text_1)
        );
        tx.commit().unwrap();
        assert!(!blob_files(&vfs).is_empty());

        // Small-column patch preserves existing blobs; replacing a blob updates it; replacing
        // with inline/NULL works.
        let mut tx = e.begin();
        tx.update_columns(tid, rid1, &[(ColumnId::new(1), Value::Int64(11))])
            .unwrap();
        tx.commit().unwrap();

        let ro = e.begin_read_only();
        let row = ro.get(tid, rid1).unwrap().unwrap();
        assert_eq!(row.values()[1], Value::Int64(11));
        assert_eq!(row.values()[2], Value::text(&big_text_1));
        assert_eq!(row.values()[3], json_val(&big_json_1));
        assert_eq!(row.values()[4], Value::bytes(big_bytes_1.as_slice()));
        drop(ro);

        // Update blob column to a new blob, and another blob column to a small inline value.
        let big_text_2 = "T2-".repeat(300);
        let mut tx = e.begin();
        tx.update_columns(
            tid,
            rid1,
            &[
                (ColumnId::new(2), Value::text(&big_text_2)),
                (ColumnId::new(4), Value::bytes(b"small".as_slice())),
            ],
        )
        .unwrap();
        tx.commit().unwrap();

        // Insert a second row, delete it, and reopen WITHOUT checkpointing (tests WAL replay).
        let mut tx = e.begin();
        let rid2 = tx
            .insert(
                tid,
                Row::new(vec![
                    Value::Int64(2),
                    Value::Int64(20),
                    Value::text(&"temp-".repeat(100)),
                    Value::Null,
                    Value::Null,
                ]),
            )
            .unwrap();
        tx.commit().unwrap();
        let mut tx = e.begin();
        tx.delete(tid, rid2).unwrap();
        tx.commit().unwrap();

        drop(e);
        let e2 = Engine::open(vfs.clone(), cfg).unwrap();
        let ro = e2.begin_read_only();
        let rows = ro.scan(tid).unwrap();
        assert_eq!(rows.len(), 1, "storage={storage:?}");
        assert_eq!(rows[0].1.values()[0], Value::Int64(1));
        assert_eq!(rows[0].1.values()[1], Value::Int64(11));
        assert_eq!(rows[0].1.values()[2], Value::text(&big_text_2));
        assert_eq!(rows[0].1.values()[3], json_val(&big_json_1));
        assert_eq!(rows[0].1.values()[4], Value::bytes(b"small".as_slice()));

        // Projected scan matches full scan.
        let batch = ro
            .scan_table_columns(tid, &[ColumnId::new(0), ColumnId::new(2)], &[])
            .unwrap();
        assert_eq!(batch.row_ids.len(), 1);
        assert_eq!(batch.columns[1].get(0), Value::text(&big_text_2));
    }
}

#[test]
fn large_value_above_16mib_commits_via_txn_and_bulk_load_and_survives_reopen() {
    let vfs = Arc::new(SimVfs::new(9010));
    let mut cfg = cfg_for(RowStorage::Column, 4096);
    // Decoding an 18 MiB Text blob transiently overlaps the read buffer and `Arc<str>` (36 MiB).
    cfg.lsm.memory_budget = 512 << 20;
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(wide_table("huge_txn")).unwrap();
    let (btid, _) = e.create_table(wide_table("huge_bulk")).unwrap();

    // 18 MiB (> MAX_RECORD = 16 MiB) single value commits cleanly through normal Txn::insert.
    let huge_18m = "H".repeat(18 * 1024 * 1024);
    let mut tx = e.begin();
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(1),
            Value::Int64(42),
            Value::text(&huge_18m),
            Value::Null,
            Value::Null,
        ]),
    )
    .unwrap();
    tx.commit().unwrap();

    // Direct bulk_load with > 16 MiB value succeeds too.
    let loaded = e
        .bulk_load(
            btid,
            vec![Row::new(vec![
                Value::Int64(7),
                Value::Int64(99),
                Value::text(&huge_18m),
                Value::Null,
                Value::Null,
            ])],
        )
        .unwrap();
    assert_eq!(loaded, 1);

    drop(e);
    let e2 = Engine::open(vfs, cfg).unwrap();
    let ro = e2.begin_read_only();
    let r1 = ro.get_by_pk(tid, &[Value::Int64(1)]).unwrap().unwrap().1;
    assert_eq!(r1.values()[2], Value::text(&huge_18m));
    let r2 = ro.get_by_pk(btid, &[Value::Int64(7)]).unwrap().unwrap().1;
    assert_eq!(r2.values()[2], Value::text(&huge_18m));
}

#[test]
fn unprojected_scan_and_small_column_patch_do_zero_blob_reads() {
    for storage in [RowStorage::Column, RowStorage::Lsm] {
        let raw_vfs = Arc::new(SimVfs::new(9020 + storage as u64));
        let blob_reads = Arc::new(AtomicUsize::new(0));
        let counting_vfs: Arc<dyn Vfs> = Arc::new(BlobCountingVfs {
            inner: Arc::clone(&raw_vfs),
            blob_reads: Arc::clone(&blob_reads),
        });
        let cfg = cfg_for(storage, 128);
        let e = Engine::create(counting_vfs, cfg).unwrap();
        let (tid, _) = e.create_table(wide_table("wide")).unwrap();

        let mut tx = e.begin();
        let mut rids = Vec::new();
        for i in 0..40i64 {
            let body = format!("row-{i:03}-{}", "X".repeat(2_048));
            let doc = format!("{{\"i\":{i},\"pad\":\"{}\"}}", "Y".repeat(1_024));
            let raw = vec![(i as u8).wrapping_add(1); 1_536];
            rids.push(
                tx.insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::Int64(i % 5),
                        Value::text(&body),
                        json_val(&doc),
                        Value::bytes(raw.as_slice()),
                    ]),
                )
                .unwrap(),
            );
        }
        tx.commit().unwrap();
        e.checkpoint_flushing().unwrap();
        while e.maintain_storage() {}
        let blobs_before_patch = blob_files(&raw_vfs);
        assert!(!blobs_before_patch.is_empty());

        // 1. Unprojected scan (`id`, `tag` only): ZERO `.blb` reads!
        blob_reads.store(0, Ordering::SeqCst);
        let ro = e.begin_read_only();
        let batch = ro
            .scan_table_columns(tid, &[ColumnId::new(0), ColumnId::new(1)], &[])
            .unwrap();
        assert_eq!(batch.row_ids.len(), 40);
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "unprojected scan must perform 0 .blb reads ({storage:?})"
        );
        drop(ro);

        // 2. Small-column update (`tag` only) on a blob-bearing row: ZERO `.blb` reads and ZERO
        //    new `.blb` files created!
        blob_reads.store(0, Ordering::SeqCst);
        let mut tx = e.begin();
        tx.update_columns(tid, rids[7], &[(ColumnId::new(1), Value::Int64(777))])
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "small-column update_columns must not read .blb ({storage:?})"
        );
        assert_eq!(
            blob_files(&raw_vfs),
            blobs_before_patch,
            "small-column update_columns must not create new .blb files ({storage:?})"
        );

        // 3. Projected read of `body` for the patched row reads the preserved blob intact.
        let ro = e.begin_read_only();
        let got = ro.get(tid, rids[7]).unwrap().unwrap();
        assert_eq!(got.values()[1], Value::Int64(777));
        assert_eq!(
            got.values()[2],
            Value::text(&format!("row-007-{}", "X".repeat(2_048)))
        );
        assert!(blob_reads.load(Ordering::SeqCst) > 0);
    }
}

#[test]
fn secondary_indexes_on_blob_columns_live_and_across_wal_replay() {
    let vfs = Arc::new(SimVfs::new(9030));
    let cfg = cfg_for(RowStorage::Column, 64);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let mut def = wide_table("indexed");
    def.columns[2].nullable = false;
    let (tid, _) = e.create_table(def).unwrap();

    // Create ordered unique index on `body`, bitmap index on `body`, JSON bitmap on `doc`,
    // and FTS index on `body` BEFORE inserting blob rows.
    let (ix_ord, _) = e
        .create_ordered_index("ix_body_ord", tid, vec![ColumnId::new(2)], true)
        .unwrap();
    let (ix_bm, _) = e.create_index("ix_body_bm", tid, ColumnId::new(2)).unwrap();
    let (ix_jbm, _) = e
        .create_json_bitmap_index("ix_doc_jbm", tid, ColumnId::new(3))
        .unwrap();
    let (_ix_fts, _) = e
        .create_fulltext_index("ix_body_fts", tid, vec![ColumnId::new(2)])
        .unwrap();
    e.wait_index_ready(ix_ord, std::time::Duration::from_secs(5))
        .unwrap();

    let body_a = format!("alpha aurora {}", "x".repeat(200));
    let body_b = format!("beta nebula {}", "y".repeat(200));
    let doc_a = format!("{{\"env\":\"prod\",\"pad\":\"{}\"}}", "p".repeat(200));
    let doc_b = format!("{{\"env\":\"dev\",\"pad\":\"{}\"}}", "q".repeat(200));

    let mut tx = e.begin();
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(1),
            Value::Int64(1),
            Value::text(&body_a),
            json_val(&doc_a),
            Value::Null,
        ]),
    )
    .unwrap();
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(2),
            Value::Int64(2),
            Value::text(&body_b),
            json_val(&doc_b),
            Value::Null,
        ]),
    )
    .unwrap();
    // Read-your-own-writes through bitmap index before commit.
    let own_bm = tx.index_lookup(ix_bm, &Value::text(&body_a)).unwrap();
    assert_eq!(own_bm.len(), 1);
    assert_eq!(own_bm[0].1.values()[0], Value::Int64(1));
    tx.commit().unwrap();

    // Duplicate unique blob text must be rejected.
    let mut dup = e.begin();
    let err = dup
        .insert(
            tid,
            Row::new(vec![
                Value::Int64(3),
                Value::Int64(3),
                Value::text(&body_a),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap_err();
    assert!(matches!(err, Error::UniqueViolation { .. }), "got {err:?}");
    drop(dup);

    let verify_all = |eng: &Engine| {
        let ro = eng.begin_read_only();
        let def = ro.table_def(tid).unwrap();
        let cols = [rizzdb_core::IndexColumn::of(&def, ColumnId::new(2))];
        let lo =
            Key::encode_index(&cols, &[Value::text(&body_a)], rizzdb_core::RowId::new(0)).unwrap();
        let hi = Key::encode_index(
            &cols,
            &[Value::text(&body_a)],
            rizzdb_core::RowId::new(u64::MAX),
        )
        .unwrap();
        let range_a = KeyRange {
            lower: Bound::Included(lo),
            upper: Bound::Included(hi),
        };
        // Ordered index range scan
        let ord = ro.index_range(ix_ord, &range_a, None).unwrap();
        assert_eq!(ord.len(), 1);
        assert_eq!(ord[0].1.values()[0], Value::Int64(1));

        // Bitmap lookup
        let bm = ro.index_lookup(ix_bm, &Value::text(&body_b)).unwrap();
        assert_eq!(bm.len(), 1);
        assert_eq!(bm[0].1.values()[0], Value::Int64(2));

        // JSON bitmap query
        let prod_vals = [Value::text("prod")];
        let jbm = ro
            .json_bitmap_eval(
                ix_jbm,
                &[JsonBitmapPred::Values {
                    path: "$.env",
                    values: &prod_vals,
                }],
            )
            .unwrap();
        assert_eq!(jbm.len(), 1);

        // FTS search
        let fts = eng.fts_search("ix_body_fts", "nebula", 10).unwrap();
        assert_eq!(fts.ids.len(), 1);
        assert_eq!(fts.ids[0], bm[0].0);
    };

    verify_all(&e);

    // Reopen WITHOUT checkpointing so every index replays WAL records containing `BlobRef`s!
    drop(e);
    let e2 = Engine::open(vfs.clone(), cfg.clone()).unwrap();
    verify_all(&e2);

    // Checkpoint and reopen again to verify persisted runs + segments + manifest blobs.
    e2.checkpoint_flushing().unwrap();
    drop(e2);
    let e3 = Engine::open(vfs, cfg).unwrap();
    verify_all(&e3);
}

#[test]
fn recovery_preserves_wal_blobs_sweeps_orphan_blobs_and_detects_corrupt_blobs() {
    let vfs = Arc::new(SimVfs::new(9040));
    let cfg = cfg_for(RowStorage::Column, 128);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(wide_table("crash_t")).unwrap();
    e.checkpoint_flushing().unwrap();

    // Commit a blob row WITHOUT checkpointing (so `.blb` is only referenced by WAL).
    let payload = "durable-wal-blob-".repeat(100);
    let mut tx = e.begin();
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(1),
            Value::Int64(1),
            Value::text(&payload),
            Value::Null,
            Value::Null,
        ]),
    )
    .unwrap();
    tx.commit().unwrap();
    let leased_orphan_id = e.current_manifest().next_file_id.get() - 1;
    drop(e);

    let live_blobs = blob_files(&vfs);
    assert_eq!(live_blobs.len(), 1);

    // Plant an unreferenced orphan `.blb` file inside the manifest's leased ID range simulating a
    // crash after `allocate()` and before WAL commit (`docs/internals/storage-and-wal.md`, `ADR-0089`).
    let orphan_name = format!("{leased_orphan_id:020}.blb");
    {
        let mut wf = vfs.create(&orphan_name).unwrap();
        wf.append(b"orphan-garbage").unwrap();
        wf.sync().unwrap();
    }
    vfs.sync_dir().unwrap();

    // Reopen: WAL-referenced `.blb` survives and is registered in the manifest; orphan `.blb` is
    // swept!
    let e2 = Engine::open(vfs.clone(), cfg.clone()).unwrap();
    assert!(
        !vfs.exists(&orphan_name).unwrap(),
        "orphan .blb must be swept"
    );
    assert!(
        vfs.exists(&live_blobs[0]).unwrap(),
        "WAL-committed .blb must survive recovery"
    );
    let ro = e2.begin_read_only();
    let row = ro.get_by_pk(tid, &[Value::Int64(1)]).unwrap().unwrap().1;
    assert_eq!(row.values()[2], Value::text(&payload));
    drop(ro);
    drop(e2);

    // Corrupt the manifested `.blb` file by truncating/overwriting it: reopen must fail with
    // `CheckpointCorrupted`.
    vfs.remove(&live_blobs[0]).unwrap();
    {
        let mut wf = vfs.create(&live_blobs[0]).unwrap();
        wf.append(b"corrupted").unwrap();
        wf.sync().unwrap();
    }
    let err = Engine::open(vfs, cfg).expect_err("corrupt blob must fail open");
    assert!(
        matches!(err, Error::CheckpointCorrupted(_)),
        "expected CheckpointCorrupted, got {err:?}"
    );
}

#[test]
fn online_backup_includes_manifested_and_unmanifested_wal_blobs() {
    let vfs = Arc::new(SimVfs::new(9050));
    let cfg = cfg_for(RowStorage::Column, 128);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(wide_table("bkp")).unwrap();

    // Row 1: checkpointed (manifested `.blb`).
    let p1 = "manifested-blob-".repeat(100);
    let mut tx = e.begin();
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(1),
            Value::Int64(1),
            Value::text(&p1),
            Value::Null,
            Value::Null,
        ]),
    )
    .unwrap();
    tx.commit().unwrap();
    e.checkpoint_flushing().unwrap();

    // Row 2: committed to WAL WITHOUT checkpointing (unmanifested `.blb`).
    let p2 = "wal-only-blob-".repeat(100);
    let mut tx = e.begin();
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(2),
            Value::Int64(2),
            Value::text(&p2),
            Value::Null,
            Value::Null,
        ]),
    )
    .unwrap();
    tx.commit().unwrap();

    let dest = Arc::new(SimVfs::new(9051));
    e.backup(dest.clone(), BackupOptions::default()).unwrap();

    let restored = Engine::open(dest, cfg).unwrap();
    let ro = restored.begin_read_only();
    let mut map: BTreeMap<i64, Value> = BTreeMap::new();
    for (_, r) in ro.scan(tid).unwrap() {
        let Value::Int64(id) = r.values()[0] else {
            panic!("expected Int64");
        };
        map.insert(id, r.values()[2].clone());
    }
    assert_eq!(map.get(&1), Some(&Value::text(&p1)));
    assert_eq!(map.get(&2), Some(&Value::text(&p2)));
}

#[test]
fn mvcc_gc_retains_blobs_for_pinned_snapshot_and_reclaims_after_unpin() {
    let vfs = Arc::new(SimVfs::new(9060));
    let mut cfg = cfg_for(RowStorage::Column, 128);
    cfg.lsm.l0_trigger = 2;
    cfg.lsm.l0_overlap_ratio = 1000;
    let e = Engine::create(vfs.clone(), cfg).unwrap();
    let (tid, _) = e.create_table(wide_table("gc_t")).unwrap();

    let old_val = "old-version-blob-".repeat(200);
    let mut tx = e.begin();
    let rid = tx
        .insert(
            tid,
            Row::new(vec![
                Value::Int64(1),
                Value::Int64(1),
                Value::text(&old_val),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap();
    tx.commit().unwrap();
    e.checkpoint_flushing().unwrap();
    let old_blobs = blob_files(&vfs);
    assert_eq!(old_blobs.len(), 1);
    let old_blob = old_blobs[0].clone();

    // Pin a read snapshot seeing `old_val`.
    let pinned = e.begin_read_only();
    assert_eq!(
        pinned.get(tid, rid).unwrap().unwrap().values()[2],
        Value::text(&old_val)
    );

    // Overwrite with a new blob value, flush, compact, checkpoint, and GC while `pinned` is alive.
    let new_val = "new-version-blob-".repeat(200);
    let mut tx = e.begin();
    tx.update_columns(tid, rid, &[(ColumnId::new(2), Value::text(&new_val))])
        .unwrap();
    tx.commit().unwrap();
    e.checkpoint_flushing().unwrap();
    while e.maintain_storage() {}
    let _ = e.gc();

    // `old_blob` MUST still exist on disk and `pinned` MUST still read `old_val`!
    assert!(
        vfs.exists(&old_blob).unwrap(),
        "pinned snapshot must prevent GC of old .blb file"
    );
    assert_eq!(
        pinned.get(tid, rid).unwrap().unwrap().values()[2],
        Value::text(&old_val)
    );

    // Drop the pin, compact/prune old versions, checkpoint to raise `min_replay_from`, and GC:
    // `old_blob` must be reclaimed from disk while `new_val` remains readable!
    drop(pinned);
    let _ = e.gc();
    e.checkpoint_flushing().unwrap();
    while e.maintain_storage() {}
    let _ = e.gc();
    let mut bump = e.begin();
    bump.update_columns(tid, rid, &[(ColumnId::new(1), Value::Int64(2))])
        .unwrap();
    bump.commit().unwrap();
    e.checkpoint_flushing().unwrap();
    while e.maintain_storage() {}
    let _ = e.gc();

    assert!(
        !vfs.exists(&old_blob).unwrap(),
        "unpinned obsolete .blb file must be reclaimed by GC; remaining={:?}",
        blob_files(&vfs)
    );
    let ro = e.begin_read_only();
    assert_eq!(
        ro.get(tid, rid).unwrap().unwrap().values()[2],
        Value::text(&new_val)
    );
}

#[test]
fn crash_after_l0_flush_without_checkpoint_preserves_blobs() {
    for storage in [RowStorage::Column, RowStorage::Lsm] {
        let vfs = Arc::new(SimVfs::new(9060 + storage as u64));
        let mut cfg = cfg_for(storage, 128);
        cfg.lsm = cfg.lsm.with_memtable_bytes(4 * 1024);
        let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
        let (tid, _) = e.create_table(wide_table("flush_t")).unwrap();
        // Establish an initial checkpoint so the table has an LSM manifest entry and Step 4
        // durable flush installs are active.
        e.checkpoint_flushing().unwrap();

        // Insert enough rows with out-of-row blobs to trigger a memtable freeze + durable L0 flush
        // WITHOUT running another checkpoint!
        let mut expected = Vec::new();
        for i in 0..80i64 {
            let body = format!("flushed-blob-{i:03}-{}", "F".repeat(512));
            let mut tx = e.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::Int64(i % 7),
                    Value::text(&body),
                    Value::Null,
                    Value::Null,
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
            expected.push((i, body));
        }
        // Drive flush(es) into MANIFEST without running a checkpoint.
        while e.maintain_storage() {}
        let blobs_before_crash = blob_files(&vfs);
        assert!(
            !blobs_before_crash.is_empty(),
            "expected .blb files after blob inserts ({storage:?})"
        );
        // Every flushed L0 run's blob must already be recorded in MANIFEST before any checkpoint!
        let manifest_blobs = &e.current_manifest().blobs;
        assert!(
            !manifest_blobs.is_empty(),
            "durable L0 flush must atomically register referenced .blb files in MANIFEST ({storage:?})"
        );
        // Simulate abrupt crash (drop without checkpoint) and reopen.
        drop(e);

        let e2 = Engine::open(vfs.clone(), cfg).unwrap();
        let ro = e2.begin_read_only();
        for (i, body) in &expected {
            let (_, row) = ro
                .get_by_pk(tid, &[Value::Int64(*i)])
                .unwrap()
                .unwrap_or_else(|| panic!("row {i} missing after L0-flush crash ({storage:?})"));
            assert_eq!(row.values()[2], Value::text(body));
        }
        // Also verify `latest_versions` resolves blobs cleanly.
        let versions = e2.latest_versions(tid).unwrap();
        assert_eq!(versions.len(), expected.len());
        for (_, _, row) in &versions {
            assert!(!row.has_blobs(), "latest_versions must resolve all blobs");
        }
    }
}

#[test]
fn alter_table_add_and_drop_column_preserves_uncommitted_blobs() {
    let vfs = Arc::new(SimVfs::new(9070));
    let cfg = cfg_for(RowStorage::Column, 64);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(wide_table("alter_blob")).unwrap();
    let (ix_tag, _) = e
        .create_ordered_index("ix_tag", tid, vec![ColumnId::new(1)], false)
        .unwrap();
    e.wait_index_ready(ix_tag, std::time::Duration::from_secs(5))
        .unwrap();

    // Commit one base row with an out-of-row blob so we test BOTH Insert and Patch writes.
    let base_body = format!("base-body-{}", "A".repeat(256));
    let mut tx0 = e.begin();
    let rid_base = tx0
        .insert(
            tid,
            Row::new(vec![
                Value::Int64(1),
                Value::Int64(10),
                Value::text(&base_body),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap();
    tx0.commit().unwrap();

    // Now in one transaction:
    // - Insert row 2 with blobs in `body` (col 2) and `raw` (col 4)
    // - Patch row 1's `tag` (col 1) while keeping its blob in `body` (col 2)
    // - ADD COLUMN `extra` (col 5)
    // - DROP COLUMN `doc` (col 3)
    let ins_body = format!("ins-body-{}", "B".repeat(256));
    let ins_raw = vec![0x5Au8; 256];
    let mut tx = e.begin();
    let rid_ins = tx
        .insert(
            tid,
            Row::new(vec![
                Value::Int64(2),
                Value::Int64(20),
                Value::text(&ins_body),
                json_val(&format!("{{\"pad\":\"{}\"}}", "Z".repeat(256))),
                Value::bytes(ins_raw.as_slice()),
            ]),
        )
        .unwrap();
    tx.update_columns(tid, rid_base, &[(ColumnId::new(1), Value::Int64(11))])
        .unwrap();
    let extra_col = tx
        .add_column(
            tid,
            ColumnDef {
                name: "extra".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
            Value::text("default-val"),
        )
        .unwrap();
    tx.drop_column(tid, ColumnId::new(3)).unwrap();

    // Verify own reads before commit still see intact blobs!
    let r1 = tx.get(tid, rid_base).unwrap().unwrap();
    assert_eq!(r1.values()[1], Value::Int64(11));
    assert_eq!(r1.values()[2], Value::text(&base_body));
    assert_eq!(r1.values()[extra_col.index()], Value::text("default-val"));
    let r2 = tx.get(tid, rid_ins).unwrap().unwrap();
    assert_eq!(r2.values()[2], Value::text(&ins_body));
    assert_eq!(r2.values()[4], Value::bytes(ins_raw.as_slice()));
    assert_eq!(r2.values()[extra_col.index()], Value::text("default-val"));
    tx.commit().unwrap();

    // Verify after reopen too.
    drop(e);
    let e2 = Engine::open(vfs, cfg).unwrap();
    let ro = e2.begin_read_only();
    let r1 = ro.get(tid, rid_base).unwrap().unwrap();
    assert_eq!(r1.values()[2], Value::text(&base_body));
    let r2 = ro.get(tid, rid_ins).unwrap().unwrap();
    assert_eq!(r2.values()[2], Value::text(&ins_body));
    assert_eq!(r2.values()[4], Value::bytes(ins_raw.as_slice()));
}

#[test]
fn update_columns_to_blob_with_non_unique_ordered_index_stays_consistent() {
    let vfs = Arc::new(SimVfs::new(9080));
    let cfg = cfg_for(RowStorage::Column, 64);
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e.create_table(wide_table("patch_ix")).unwrap();
    let (ix_tag, _) = e
        .create_ordered_index("ix_tag_nonuniq", tid, vec![ColumnId::new(1)], false)
        .unwrap();
    e.wait_index_ready(ix_tag, std::time::Duration::from_secs(5))
        .unwrap();

    let mut tx0 = e.begin();
    let rid = tx0
        .insert(
            tid,
            Row::new(vec![
                Value::Int64(1),
                Value::Int64(42),
                Value::text("tiny"),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap();
    tx0.commit().unwrap();

    // Update a NON-indexed column (`body`) from inline to a >64 B blob via `update_columns`.
    // Previously `skip_index` left `old_entries` unrecorded when `Patch` upgraded to `Update`.
    let big_body = format!("upgraded-blob-{}", "U".repeat(300));
    let mut tx = e.begin();
    tx.update_columns(tid, rid, &[(ColumnId::new(2), Value::text(&big_body))])
        .unwrap();
    tx.commit().unwrap();

    let ro = e.begin_read_only();
    let def = ro.table_def(tid).unwrap();
    let cols = [rizzdb_core::IndexColumn::of(&def, ColumnId::new(1))];
    let lo = Key::encode_index(&cols, &[Value::Int64(42)], rizzdb_core::RowId::new(0)).unwrap();
    let hi = Key::encode_index(
        &cols,
        &[Value::Int64(42)],
        rizzdb_core::RowId::new(u64::MAX),
    )
    .unwrap();
    let range = KeyRange {
        lower: Bound::Included(lo),
        upper: Bound::Included(hi),
    };
    let rows = ro.index_range(ix_tag, &range, None).unwrap();
    assert_eq!(
        rows.len(),
        1,
        "ordered index must not accumulate duplicates"
    );
    assert_eq!(rows[0].1.values()[2], Value::text(&big_body));
}

#[test]
fn own_write_overlays_resolve_blobs_and_savepoint_restores_budget() {
    let vfs = Arc::new(SimVfs::new(9090));
    let mut cfg = cfg_for(RowStorage::Column, 64);
    cfg.max_transaction_bytes = Some(4096);
    let e = Engine::create(vfs.clone(), cfg).unwrap();
    let mut def = wide_table("overlay_t");
    def.columns[2].nullable = false;
    let (tid, _) = e.create_table(def).unwrap();
    let (ix_bm, _) = e.create_index("ix_bm", tid, ColumnId::new(2)).unwrap();
    let (ix_jbm, _) = e
        .create_json_bitmap_index("ix_jbm", tid, ColumnId::new(3))
        .unwrap();
    let (_ix_fts, _) = e
        .create_fulltext_index("ix_fts", tid, vec![ColumnId::new(2)])
        .unwrap();

    // Test 1: Savepoint rollback restores `max_transaction_bytes` budget and cleans up
    // post-savepoint `.blb` files so subsequent writes fit within the cap.
    let mut tx = e.begin();
    let sp = tx.savepoint();
    let large_2k = "S".repeat(2500);
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(100),
            Value::Int64(1),
            Value::text(&large_2k),
            Value::Null,
            Value::Null,
        ]),
    )
    .unwrap();
    tx.rollback_to(sp);
    assert!(
        blob_files(&vfs).is_empty(),
        "rollback_to savepoint before first blob must remove newly created .blb file"
    );
    // Inserting another 2.5 KiB row after rollback must succeed within the 4 KiB budget!
    let body_own = format!("solstice quasar {}", "q".repeat(2500));
    let doc_own = format!("{{\"tier\":\"gold\",\"pad\":\"{}\"}}", "g".repeat(200));
    tx.insert(
        tid,
        Row::new(vec![
            Value::Int64(1),
            Value::Int64(7),
            Value::text(&body_own),
            json_val(&doc_own),
            Value::Null,
        ]),
    )
    .unwrap();

    // Test 2: Uncommitted blob writes are visible and resolved via FTS, JSON bitmap, and bitmap.
    let fts_hits = tx.fts_search("ix_fts", "quasar", None, 10).unwrap();
    assert_eq!(fts_hits.ids.len(), 1);
    assert_eq!(fts_hits.rows.len(), 1);
    assert_eq!(fts_hits.rows[0].1.values()[2], Value::text(&body_own));

    let gold = [Value::text("gold")];
    let jbm_hits = tx
        .json_bitmap_eval(
            ix_jbm,
            &[JsonBitmapPred::Values {
                path: "$.tier",
                values: &gold,
            }],
        )
        .unwrap();
    assert_eq!(jbm_hits.len(), 1);

    let bm_hits = tx.index_lookup(ix_bm, &Value::text(&body_own)).unwrap();
    assert_eq!(bm_hits.len(), 1);
    assert_eq!(bm_hits[0].1.values()[2], Value::text(&body_own));
    tx.commit().unwrap();

    // Also verify committed FTS hits resolve `rows` via `Engine::fts_search`.
    let committed_fts = e.fts_search("ix_fts", "quasar", 10).unwrap();
    assert_eq!(committed_fts.rows.len(), 1);
    assert_eq!(committed_fts.rows[0].1.values()[2], Value::text(&body_own));
}

#[test]
fn committed_projected_blob_reads_enforce_pre_io_budget_and_cancel_across_storage_modes() {
    use rizzdb_core::ctx::{Resources, SharedResources};
    use rizzdb_txn::{FacetRequest, FacetSelect, IndexColumn};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    struct BudgetRes {
        limit: AtomicUsize,
        used: AtomicUsize,
        cancelled: AtomicBool,
    }

    impl Resources for BudgetRes {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            if self.cancelled.load(Ordering::SeqCst) {
                return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
            }
            Ok(())
        }

        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            self.check_cancel()?;
            let limit = self.limit.load(Ordering::SeqCst);
            let prev = self.used.fetch_add(bytes, Ordering::SeqCst);
            if prev.saturating_add(bytes) > limit {
                self.used.fetch_sub(bytes, Ordering::SeqCst);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
                    budget: limit,
                });
            }
            Ok(())
        }

        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::SeqCst);
        }

        fn remaining_bytes(&self) -> Option<usize> {
            let limit = self.limit.load(Ordering::SeqCst);
            Some(limit.saturating_sub(self.used.load(Ordering::SeqCst)))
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

    for (label, storage) in [("row", RowStorage::Lsm), ("column", RowStorage::Column)] {
        let inner = Arc::new(SimVfs::new(
            0x50B0_9001 + u64::from(storage == RowStorage::Column),
        ));
        let blob_reads = Arc::new(AtomicUsize::new(0));
        let vfs = Arc::new(BlobCountingVfs {
            inner,
            blob_reads: Arc::clone(&blob_reads),
        });
        let e = Engine::create(vfs, cfg_for(storage, 64)).unwrap();
        let mut def = wide_table("committed_blobs");
        def.columns[2].nullable = false;
        let (tid, _) = e.create_table(def).unwrap();
        let (ix_ord, _) = e
            .create_ordered_index("ix_tag_ord", tid, vec![ColumnId::new(1)], false)
            .unwrap();
        let (ix_bm_tag, _) = e.create_index("ix_tag_bm", tid, ColumnId::new(1)).unwrap();
        let (ix_bm_body, _) = e.create_index("ix_body_bm", tid, ColumnId::new(2)).unwrap();
        let (ix_jbm, _) = e
            .create_json_bitmap_index("ix_doc_jbm", tid, ColumnId::new(3))
            .unwrap();
        let (_ix_fts, _) = e
            .create_fulltext_index("ix_body_fts", tid, vec![ColumnId::new(2)])
            .unwrap();

        let big_body = format!("needle {}", "b".repeat(4096));
        let big_doc = format!(r#"{{"tier":"gold","pad":"{}"}}"#, "j".repeat(4096));
        let rid = {
            let mut tx = e.begin();
            let rid = tx
                .insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(1),
                        Value::Int64(7),
                        Value::text(&big_body),
                        json_val(&big_doc),
                        Value::Null,
                    ]),
                )
                .unwrap();
            tx.commit().unwrap();
            rid
        };

        // Flush rows into LSM runs and wait for all derived indexes to catch up.
        for _ in 0..32 {
            let _ = e.maintain();
            let _ = e.maintain_storage();
        }
        let vis = e.visible_ts();
        e.wait_index_ready(ix_ord, Duration::from_secs(2)).unwrap();
        assert!(e.wait_for_index(ix_bm_tag, vis, Duration::from_secs(2)));
        assert!(e.wait_for_index(ix_bm_body, vis, Duration::from_secs(2)));

        // Pin an older snapshot before committing a second version so `D` (dirty rows
        // requiring committed row recheck in `facet_counts_filtered` and `json_bitmap_eval`)
        // contains `rid` at `pin`'s snapshot!
        let pin = e.begin_read_only();
        let big_body_v2 = format!("needle {}", "c".repeat(4096));
        let big_doc_v2 = format!(r#"{{"tier":"silver","pad":"{}"}}"#, "k".repeat(4096));
        {
            let mut tx = e.begin();
            tx.update(
                tid,
                rid,
                Row::new(vec![
                    Value::Int64(1),
                    Value::Int64(7),
                    Value::text(&big_body_v2),
                    json_val(&big_doc_v2),
                    Value::Null,
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        for _ in 0..32 {
            let _ = e.maintain();
            let _ = e.maintain_storage();
        }
        let vis2 = e.visible_ts();
        assert!(e.wait_for_index(ix_bm_body, vis2, Duration::from_secs(2)));

        let res = Arc::new(BudgetRes {
            limit: AtomicUsize::new(1024),
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        });
        let ro = e.begin_read_only();
        let _guard = ro.enter_statement(SharedResources::new(res.clone()));
        let _pin_guard = pin.enter_statement(SharedResources::new(res.clone()));
        blob_reads.store(0, Ordering::SeqCst);

        let body_cols = [ColumnId::new(2)];
        // 1. BatchStream (`table_columns`) projected committed `.blb` read.
        {
            let mut stream = ro.table_columns(tid, &body_cols, &[]).unwrap();
            assert!(
                matches!(stream.next(), Some(Err(Error::MemoryBudgetExceeded { .. }))),
                "[{label}] BatchStream must reject oversized committed .blb before VFS I/O"
            );
            assert_eq!(
                blob_reads.load(Ordering::SeqCst),
                0,
                "[{label}] BatchStream read .blb"
            );
        }
        // 2. `index_scan` projected committed `.blb` read.
        assert!(
            matches!(
                ro.index_scan(ix_bm_tag, &Value::Int64(7), &body_cols),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] index_scan must reject oversized committed .blb before VFS I/O"
        );
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "[{label}] index_scan read .blb"
        );
        // 3. `index_range_chunk_columns` projected committed `.blb` read.
        assert!(
            matches!(
                ro.index_range_chunk_columns(ix_ord, &KeyRange::all(), &body_cols, 16),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] index_range_chunk_columns must reject oversized committed .blb before VFS I/O"
        );
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "[{label}] index_range_chunk_columns read .blb"
        );
        // 4. `json_bitmap_eval` dirty committed `.blb` recheck on pinned snapshot.
        let gold = [Value::text("gold")];
        let jbm_got = pin.json_bitmap_eval(
            ix_jbm,
            &[JsonBitmapPred::Values {
                path: "$.tier",
                values: &gold,
            }],
        );
        assert!(
            matches!(jbm_got, Err(Error::MemoryBudgetExceeded { .. })),
            "[{label}] json_bitmap_eval must reject oversized committed .blb before VFS I/O, got {jbm_got:?}"
        );
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "[{label}] json_bitmap_eval read .blb"
        );
        // 5. `fts_search` committed `.blb` read.
        let fts_got = ro.fts_search("ix_body_fts", "needle", None, 10);
        assert!(
            matches!(fts_got, Err(Error::MemoryBudgetExceeded { .. })),
            "[{label}] fts_search must reject oversized committed .blb before VFS I/O, got {fts_got:?}"
        );
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "[{label}] fts_search read .blb"
        );
        // 6. `facet_counts_filtered` dirty committed `.blb` recheck on pinned snapshot.
        let facet_req = FacetRequest {
            table: tid,
            filters: vec![],
            selections: vec![FacetSelect::new(ix_bm_tag, 0, vec![Value::Int64(7)])],
            counts: vec![IndexColumn::new(ix_bm_body, 0)],
            rows: None,
            rows_not: None,
        };
        let facet_got = pin.facet_counts_filtered(&facet_req);
        assert!(
            matches!(facet_got, Err(Error::MemoryBudgetExceeded { .. })),
            "[{label}] facet_counts_filtered must reject oversized committed .blb before VFS I/O, got {facet_got:?}"
        );
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "[{label}] facet_counts_filtered read .blb"
        );
        // 7. `get_many_columns` projected committed `.blb` read.
        assert!(
            matches!(
                ro.get_many_columns(tid, &[rid], &body_cols),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] get_many_columns must reject oversized committed .blb before VFS I/O"
        );
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "[{label}] tight budget must perform 0 .blb VFS reads"
        );
        assert_eq!(
            res.used.load(Ordering::SeqCst),
            0,
            "[{label}] tight budget must release all reservations"
        );

        // Generous budget + cancelled statement: must reject with QueryCancelled before VFS I/O.
        res.limit.store(1 << 20, Ordering::SeqCst);
        res.cancelled.store(true, Ordering::SeqCst);
        {
            let mut stream = ro.table_columns(tid, &body_cols, &[]).unwrap();
            assert!(matches!(
                stream.next(),
                Some(Err(Error::QueryCancelled { .. }))
            ));
        }
        assert!(matches!(
            ro.index_scan(ix_bm_tag, &Value::Int64(7), &[ColumnId::new(2)]),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            ro.index_range_chunk_columns(ix_ord, &KeyRange::all(), &[ColumnId::new(2)], 16),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            ro.get_many_columns(tid, &[rid], &[ColumnId::new(2)]),
            Err(Error::QueryCancelled { .. })
        ));
        assert_eq!(
            blob_reads.load(Ordering::SeqCst),
            0,
            "[{label}] cancelled statement must perform 0 .blb VFS reads"
        );
        assert_eq!(res.used.load(Ordering::SeqCst), 0);

        // Uncancelled + generous budget: reads succeed and release all reservations cleanly.
        res.cancelled.store(false, Ordering::SeqCst);
        let batch = ro
            .get_many_columns(tid, &[rid], &[ColumnId::new(2)])
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.columns[0].get(0), Value::text(&big_body_v2));
        assert_eq!(res.used.load(Ordering::SeqCst), 0);

        drop(_pin_guard);
        drop(_guard);
        drop(ro);
        drop(pin);
        e.close().unwrap();
    }
}

#[test]
fn cumulative_txn_multi_row_blob_reads_enforce_budget() {
    use rizzdb_core::ctx::{Resources, SharedResources};

    struct CapRes {
        limit: usize,
        used: AtomicUsize,
    }

    impl Resources for CapRes {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            Ok(())
        }

        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::SeqCst);
            if prev.saturating_add(bytes) > self.limit {
                self.used.fetch_sub(bytes, Ordering::SeqCst);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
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

    for (label, storage) in [("row", RowStorage::Lsm), ("column", RowStorage::Column)] {
        let inner = Arc::new(SimVfs::new(
            0x50B0_9101 + u64::from(storage == RowStorage::Column),
        ));
        let blob_reads = Arc::new(AtomicUsize::new(0));
        let vfs = Arc::new(BlobCountingVfs {
            inner,
            blob_reads: Arc::clone(&blob_reads),
        });
        let e = Engine::create(vfs, cfg_for(storage, 64)).unwrap();
        let (tid, _) = e.create_table(wide_table("cumul_blobs")).unwrap();

        let mut rids = Vec::new();
        {
            let mut tx = e.begin();
            for i in 0..6i64 {
                let body = format!("row-{i}-{}", "x".repeat(600));
                let rid = tx
                    .insert(
                        tid,
                        Row::new(vec![
                            Value::Int64(i),
                            Value::Int64(i),
                            Value::text(&body),
                            Value::Null,
                            Value::Null,
                        ]),
                    )
                    .unwrap();
                rids.push(rid);
            }
            tx.commit().unwrap();
        }
        for _ in 0..16 {
            let _ = e.maintain();
            let _ = e.maintain_storage();
        }

        // Budget of 1800 B fits 1–2 rows (each ~600 B blob) but rejects all 6 (~3600 B).
        let cap = Arc::new(CapRes {
            limit: 1800,
            used: AtomicUsize::new(0),
        });
        let ro = e.begin_read_only();
        let _guard = ro.enter_statement(SharedResources::new(cap.clone()));

        // Single-row get fits within the 1800 B budget.
        blob_reads.store(0, Ordering::SeqCst);
        assert!(ro.get(tid, rids[0]).unwrap().is_some());
        let reads_per_blob = blob_reads.load(Ordering::SeqCst).max(1);
        assert_eq!(cap.used.load(Ordering::SeqCst), 0);

        // Multi-row readers must cumulatively enforce the 1800 B budget and stop early.
        blob_reads.store(0, Ordering::SeqCst);
        assert!(
            matches!(
                ro.get_many(tid, &rids),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] get_many must cumulatively enforce ReadBudget across rows"
        );
        assert!(
            blob_reads.load(Ordering::SeqCst) < 6 * reads_per_blob,
            "[{label}] get_many must reject before reading all 6 .blb payloads (got {}, per_blob={reads_per_blob})",
            blob_reads.load(Ordering::SeqCst)
        );
        assert_eq!(cap.used.load(Ordering::SeqCst), 0);

        blob_reads.store(0, Ordering::SeqCst);
        assert!(
            matches!(
                ro.get_many_columns(tid, &rids, &[ColumnId::new(2)]),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] get_many_columns must cumulatively enforce ReadBudget across rows"
        );
        assert!(
            blob_reads.load(Ordering::SeqCst) < 6 * reads_per_blob,
            "[{label}] get_many_columns must reject before reading all 6 .blb payloads"
        );
        assert_eq!(cap.used.load(Ordering::SeqCst), 0);

        blob_reads.store(0, Ordering::SeqCst);
        assert!(
            matches!(ro.scan(tid), Err(Error::MemoryBudgetExceeded { .. })),
            "[{label}] scan must cumulatively enforce ReadBudget across rows"
        );
        assert!(blob_reads.load(Ordering::SeqCst) < 6 * reads_per_blob);
        assert_eq!(cap.used.load(Ordering::SeqCst), 0);

        blob_reads.store(0, Ordering::SeqCst);
        assert!(
            matches!(
                ro.scan_range(tid, &KeyRange::all()),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] scan_range must cumulatively enforce ReadBudget across rows"
        );
        assert!(blob_reads.load(Ordering::SeqCst) < 6 * reads_per_blob);
        assert_eq!(cap.used.load(Ordering::SeqCst), 0);

        drop(_guard);
        drop(ro);

        // Also exercise the own-write overlay branch of `get_many_columns` and `scan_range`.
        let mut rw = e.begin();
        let own_rid = rw
            .insert(
                tid,
                Row::new(vec![
                    Value::Int64(99),
                    Value::Int64(99),
                    Value::text(&"y".repeat(600)),
                    Value::Null,
                    Value::Null,
                ]),
            )
            .unwrap();
        let mut all_rids = rids.clone();
        all_rids.push(own_rid);
        let _rw_guard = rw.enter_statement(SharedResources::new(cap.clone()));
        assert!(matches!(
            rw.get_many_columns(tid, &all_rids, &[ColumnId::new(2)]),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(cap.used.load(Ordering::SeqCst), 0);
        assert!(matches!(
            rw.scan_range(tid, &KeyRange::all()),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(cap.used.load(Ordering::SeqCst), 0);

        drop(_rw_guard);
        drop(rw);
        e.close().unwrap();
    }
}

#[test]
fn index_range_chunk_columns_caps_blob_chunks_to_remaining_headroom() {
    use rizzdb_core::ctx::{Resources, SharedResources};
    struct CapRes {
        limit: usize,
        used: AtomicUsize,
        speculative: AtomicUsize,
        latched: std::sync::atomic::AtomicBool,
    }
    impl Resources for CapRes {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            Ok(())
        }

        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            if self.latched.load(Ordering::SeqCst) {
                return Err(Error::MemoryBudgetExceeded {
                    used: self.used.load(Ordering::SeqCst).saturating_add(bytes),
                    budget: self.limit,
                });
            }
            let prev = self.used.fetch_add(bytes, Ordering::SeqCst);
            if prev.saturating_add(bytes) > self.limit {
                self.used.fetch_sub(bytes, Ordering::SeqCst);
                if self.speculative.load(Ordering::SeqCst) == 0 {
                    self.latched.store(true, Ordering::SeqCst);
                }
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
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

        fn enter_speculative_raw(&self) {
            self.speculative.fetch_add(1, Ordering::SeqCst);
        }

        fn exit_speculative_raw(&self) {
            self.speculative.fetch_sub(1, Ordering::SeqCst);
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

    for (label, storage) in [("row", RowStorage::Lsm), ("column", RowStorage::Column)] {
        let vfs = Arc::new(SimVfs::new(
            0x50B0_9201 + u64::from(storage == RowStorage::Column),
        ));
        let e = Engine::create(vfs, cfg_for(storage, 64)).unwrap();
        let (tid, _) = e.create_table(wide_table("idx_blob_headroom")).unwrap();
        let def = e.begin_read_only().table_def(tid).unwrap().clone();
        let pk_idx = def.primary_key_index.unwrap();

        let expected: Vec<(i64, String)> = (0..8i64)
            .map(|i| (i, format!("idx-row-{i}-{}", "b".repeat(800))))
            .collect();
        {
            let mut tx = e.begin();
            for (i, body) in &expected {
                tx.insert(
                    tid,
                    Row::new(vec![
                        Value::Int64(*i),
                        Value::Int64(*i),
                        Value::text(body),
                        Value::Null,
                        Value::Null,
                    ]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        for _ in 0..16 {
            let _ = e.maintain();
            let _ = e.maintain_storage();
        }

        // Budget of 2400 B fits 1–2 rows (~800 B blobs) but rejects all 8 (~6400 B) in one chunk.
        let run_stream = |tag: &str, ro: &rizzdb_txn::Txn| {
            let cap = Arc::new(CapRes {
                limit: 2400,
                used: AtomicUsize::new(0),
                speculative: AtomicUsize::new(0),
                latched: std::sync::atomic::AtomicBool::new(false),
            });
            let _guard = ro.enter_statement(SharedResources::new(cap.clone()));
            let mut range = KeyRange::all();
            let mut got: Vec<(i64, String)> = Vec::new();
            let mut chunks = 0usize;
            loop {
                let (batch, resume) = ro
                    .index_range_chunk_columns(
                        pk_idx,
                        &range,
                        &[ColumnId::new(0), ColumnId::new(2)],
                        64,
                    )
                    .unwrap_or_else(|err| {
                        panic!(
                            "[{label}/{tag}] chunk {chunks} failed under tight headroom: {err:?}"
                        )
                    });
                chunks += 1;
                for row_i in 0..batch.row_ids.len() {
                    let Value::Int64(id) = batch.columns[0].get(row_i) else {
                        panic!("expected Int64 id");
                    };
                    let Value::Text(body) = batch.columns[1].get(row_i) else {
                        panic!("expected Text body");
                    };
                    got.push((id, body.to_string()));
                }
                assert_eq!(cap.used.load(Ordering::SeqCst), 0);
                let Some(next_key) = resume else {
                    break;
                };
                range.lower = std::ops::Bound::Excluded(next_key);
            }
            assert_eq!(got, expected, "[{label}/{tag}] streamed rows must match");
            assert!(
                chunks >= 4,
                "[{label}/{tag}] expected multiple headroom-capped chunks, got {chunks}"
            );
            assert!(
                !cap.latched.load(Ordering::SeqCst),
                "[{label}/{tag}] speculative shrink must not latch statement OOM"
            );
        };

        // Cold path (direct row_tree / columnar gather).
        let ro = e.begin_read_only();
        run_stream("cold", &ro);

        // Warm RowCache via primary-key point reads and exercise the mixed cache path.
        for (i, _) in &expected {
            assert!(ro.get_by_pk(tid, &[Value::Int64(*i)]).unwrap().is_some());
        }
        run_stream("warm-row-cache", &ro);
        drop(ro);

        // A single row whose blob genuinely exceeds the statement limit must still return OOM.
        {
            let mut tx = e.begin();
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(99),
                    Value::Int64(99),
                    Value::text(&"z".repeat(4000)),
                    Value::Null,
                    Value::Null,
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let ro2 = e.begin_read_only();
        let cap_oom = Arc::new(CapRes {
            limit: 2400,
            used: AtomicUsize::new(0),
            speculative: AtomicUsize::new(0),
            latched: std::sync::atomic::AtomicBool::new(false),
        });
        let _guard2 = ro2.enter_statement(SharedResources::new(cap_oom.clone()));
        let key99 = rizzdb_core::Key::encode(&def, &[Value::Int64(99)]).unwrap();
        let single_range = KeyRange {
            lower: std::ops::Bound::Included(key99),
            upper: std::ops::Bound::Unbounded,
        };
        assert!(
            matches!(
                ro2.index_range_chunk_columns(
                    pk_idx,
                    &single_range,
                    &[ColumnId::new(0), ColumnId::new(2)],
                    64,
                ),
                Err(Error::MemoryBudgetExceeded { .. })
            ),
            "[{label}] genuinely oversized single-row blob must still return MemoryBudgetExceeded"
        );
        assert!(cap_oom.latched.load(Ordering::SeqCst));
        assert_eq!(cap_oom.used.load(Ordering::SeqCst), 0);
        drop(_guard2);
        drop(ro2);

        e.close().unwrap();
    }
}
