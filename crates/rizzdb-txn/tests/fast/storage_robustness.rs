//! Regression tests for storage, recovery, verification, blob rollover, file retirement, and
//! lock-order / shutdown robustness.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // real threads in concurrency race tests

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Json, Row, TableDefInput, Value};
use rizzdb_log::probe::{arm_buggify, clear_buggify, probe_hits, reset_probes};
use rizzdb_log::vfs::{SyncHandle, VfsFile, VfsLock, VfsReadFile};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{
    Engine, EngineConfig, JsonBitmapPred, LsmConfig, Maintenance, RowStorage, VerifyOptions,
};

fn docs_schema(name: &str) -> TableDefInput {
    let col = |n: &str, data_type, nullable| ColumnDef {
        name: n.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            col("id", DataType::Int64, false),
            col("cat", DataType::Text, false),
            col("body", DataType::Text, false),
            col("meta", DataType::Json, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn make_doc(id: i64, cat: &str, body: &str, tier: &str) -> Row {
    Row::new(vec![
        Value::Int64(id),
        Value::text(cat),
        Value::text(body),
        Value::Json(Json::parse(&format!(r#"{{"tier":"{tier}","id":{id}}}"#)).unwrap()),
    ])
}

fn tiny_lsm_cfg(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 4096,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            run_target_bytes: 8192,
            l0_trigger: 4,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(4096),
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    }
}

// 1. Derived-index recovery ordering: crashing between Step 5a (table persistence) and Step 5b
// (derived index segment persistence) MUST NOT drop `ts - 1` pre-images needed on the next reopen.
#[test]
fn step5a_to_step5b_crash_preserves_derived_index_preimages() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        reset_probes();
        clear_buggify();

        let vfs = Arc::new(SimVfs::new(9411));
        let cfg = tiny_lsm_cfg(storage);
        let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
        let (tid, _) = e.create_table(docs_schema("docs")).unwrap();
        let (bm_ix, _) = e
            .create_index("docs_cat_bm", tid, ColumnId::new(1))
            .unwrap();
        let (jbm_ix, _) = e
            .create_json_bitmap_index("docs_meta_jbm", tid, ColumnId::new(3))
            .unwrap();
        let (_fts_ix, _) = e
            .create_fulltext_index("docs_body_fts", tid, vec![ColumnId::new(2)])
            .unwrap();

        let mut rids = Vec::new();
        {
            let mut tx = e.begin();
            for i in 1..=8i64 {
                let rid = tx
                    .insert(
                        tid,
                        make_doc(i, "oldcat", &format!("aurora doc {i}"), "bronze"),
                    )
                    .unwrap();
                rids.push(rid);
            }
            tx.commit().unwrap();
        }
        e.checkpoint().unwrap();

        // Multi-version WAL tail: update the same rows twice and delete two rows so Step 5b
        // replay on a second reopen MUST read `ts - 1` pre-images from persisted table runs.
        for (idx, &rid) in rids.iter().enumerate() {
            let id = (idx as i64) + 1;
            let mut tx = e.begin();
            tx.update(
                tid,
                rid,
                make_doc(id, "midcat", &format!("nebula mid {id}"), "silver"),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        for (idx, &rid) in rids.iter().take(6).enumerate() {
            let id = (idx as i64) + 1;
            let mut tx = e.begin();
            tx.update(
                tid,
                rid,
                make_doc(id, "finalcat", &format!("quasar final {id}"), "gold"),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        {
            let mut tx = e.begin();
            tx.delete(tid, rids[6]).unwrap();
            tx.delete(tid, rids[7]).unwrap();
            tx.commit().unwrap();
        }

        // Simulate abrupt power loss (no `close()`).
        let crashed = Arc::new(vfs.crash(101));
        drop(e);

        // Reopen #1: fail immediately AFTER Step 5a persisted the tables (and flushed their runs)
        // but BEFORE Step 5b wrote/installed the derived index segments.
        arm_buggify("recovery.fail_after_step5a", 1);
        let err = Engine::open(crashed.clone(), cfg.clone()).unwrap_err();
        assert!(
            matches!(err, Error::Io { .. }),
            "[{storage:?}] expected injected Step 5a crash error, got {err:?}"
        );
        assert!(
            probe_hits("recovery.step5a_preserved_preimages") >= 1,
            "[{storage:?}] expected recovery.step5a_preserved_preimages code probe"
        );

        // Reopen #2: table `replay_from` is already at `visible_ts`, while derived index segments
        // are still at the initial checkpoint; WAL replay must read exact `ts - 1` pre-images.
        let e2 = Engine::open(crashed.clone(), cfg.clone()).unwrap();
        let report = e2.verify(VerifyOptions::default()).unwrap();
        assert!(
            report.is_ok(),
            "[{storage:?}] verify after Step 5a->5b crash recovery failed: {report:?}"
        );

        let rtx = e2.begin_read_only();
        assert_eq!(
            rtx.index_lookup(bm_ix, &Value::text("oldcat"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            rtx.index_lookup(bm_ix, &Value::text("midcat"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            rtx.index_lookup(bm_ix, &Value::text("finalcat"))
                .unwrap()
                .len(),
            6
        );

        let gold = [Value::text("gold")];
        let bronze = [Value::text("bronze")];
        let silver = [Value::text("silver")];
        assert_eq!(
            rtx.json_bitmap_eval(
                jbm_ix,
                &[JsonBitmapPred::Values {
                    path: "$.tier",
                    values: &bronze
                }]
            )
            .unwrap()
            .len(),
            0
        );
        assert_eq!(
            rtx.json_bitmap_eval(
                jbm_ix,
                &[JsonBitmapPred::Values {
                    path: "$.tier",
                    values: &silver
                }]
            )
            .unwrap()
            .len(),
            0
        );
        assert_eq!(
            rtx.json_bitmap_eval(
                jbm_ix,
                &[JsonBitmapPred::Values {
                    path: "$.tier",
                    values: &gold
                }]
            )
            .unwrap()
            .len(),
            6
        );

        assert_eq!(
            rtx.fts_search("docs_body_fts", "aurora", None, 20)
                .unwrap()
                .ids
                .len(),
            0
        );
        assert_eq!(
            rtx.fts_search("docs_body_fts", "nebula", None, 20)
                .unwrap()
                .ids
                .len(),
            0
        );
        assert_eq!(
            rtx.fts_search("docs_body_fts", "quasar", None, 20)
                .unwrap()
                .ids
                .len(),
            6
        );
        drop(rtx);
        e2.close().unwrap();
    }
    clear_buggify();
}

// 2. WAL-end coverage must include `manifest.index_segments`: if the WAL ends before a derived
// segment's `replay_from`, `Engine::open` must fail with `Error::WalCorrupted`.
#[test]
fn wal_truncation_before_index_segment_replay_from_returns_wal_corrupted() {
    reset_probes();
    let vfs = Arc::new(SimVfs::new(9412));
    let mut cfg = tiny_lsm_cfg(RowStorage::Lsm);
    cfg.durable.segment_size = 512;
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(docs_schema("docs")).unwrap();
    let (bm_ix, _) = e
        .create_index("docs_cat_bm", tid, ColumnId::new(1))
        .unwrap();

    // Commit + checkpoint at T1.
    let mut tx1 = e.begin();
    tx1.insert(tid, make_doc(1, "alpha", "first", "t1"))
        .unwrap();
    tx1.commit().unwrap();
    e.checkpoint().unwrap();

    // Commit more writes across WAL segments so WAL advances well past T1, then flush ONLY the
    // bitmap index segment (raising `manifest.index_segments[bm_ix].replay_from` above T1 while
    // `system.replay_from` and `table.replay_from` remain at T1).
    let pad = "p".repeat(300);
    let mut last_ts = rizzdb_core::Timestamp::ZERO;
    for i in 2..=12i64 {
        let mut tx = e.begin();
        tx.insert(tid, make_doc(i, "beta", &format!("doc {i} {pad}"), "t2"))
            .unwrap();
        last_ts = tx.commit().unwrap().unwrap();
    }
    // Flush the bitmap index via GC + maintenance so its manifest segment advances to `last_ts`.
    e.gc();
    for _ in 0..16 {
        let _ = e.maintain_one(rizzdb_txn::RepId::Index(bm_ix));
    }
    let snap = Arc::new(vfs.crash(102));
    drop(e);

    // Delete the newest WAL segment(s) so the WAL ends strictly before `last_ts` while still
    // covering `system.replay_from` and `table.replay_from` (both at T1).
    let mut wal_files: Vec<String> = snap
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".log"))
        .collect();
    wal_files.sort();
    assert!(
        wal_files.len() >= 2,
        "expected multiple WAL segments, got {wal_files:?} (last_ts={last_ts})"
    );
    let newest = wal_files.pop().unwrap();
    snap.remove(&newest).unwrap();

    let err = Engine::open(snap, cfg).unwrap_err();
    assert!(
        matches!(err, Error::WalCorrupted { .. }),
        "expected WalCorrupted when WAL ends before index segment replay_from, got {err:?}"
    );
    assert!(
        probe_hits("recovery.wal_end_before_component") >= 1,
        "expected recovery.wal_end_before_component code probe"
    );
}

// VFS wrapper that fails the next `sync()` on a `.blb` file when `fail_next_blob_sync` is set.
struct FailBlobSyncVfs {
    inner: Arc<SimVfs>,
    fail_next_blob_sync: Arc<AtomicBool>,
}

struct FailBlobSyncFile {
    inner: Box<dyn VfsFile>,
    name: String,
    fail_next_blob_sync: Arc<AtomicBool>,
}

impl VfsFile for FailBlobSyncFile {
    fn len(&self) -> rizzdb_core::Result<u64> {
        self.inner.len()
    }

    fn read_all(&self) -> rizzdb_core::Result<Vec<u8>> {
        self.inner.read_all()
    }

    fn read_at(&self, offset: u64, len: usize) -> rizzdb_core::Result<Vec<u8>> {
        self.inner.read_at(offset, len)
    }

    fn append(&mut self, data: &[u8]) -> rizzdb_core::Result<()> {
        self.inner.append(data)
    }

    fn sync(&mut self) -> rizzdb_core::Result<()> {
        if self.name.ends_with(".blb") && self.fail_next_blob_sync.swap(false, Ordering::SeqCst) {
            return Err(Error::Io {
                op: "sync",
                file: self.name.clone(),
                message: "injected blob rollover finish ENOSPC".to_owned(),
            });
        }
        self.inner.sync()
    }

    fn sync_data(&mut self) -> rizzdb_core::Result<()> {
        self.inner.sync_data()
    }

    fn sync_handle(&self) -> rizzdb_core::Result<Box<dyn SyncHandle>> {
        self.inner.sync_handle()
    }
}

impl Vfs for FailBlobSyncVfs {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
        Ok(Box::new(FailBlobSyncFile {
            inner: self.inner.create(name)?,
            name: name.to_owned(),
            fail_next_blob_sync: Arc::clone(&self.fail_next_blob_sync),
        }))
    }

    fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
        Ok(Box::new(FailBlobSyncFile {
            inner: self.inner.open(name)?,
            name: name.to_owned(),
            fail_next_blob_sync: Arc::clone(&self.fail_next_blob_sync),
        }))
    }

    fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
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

    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> rizzdb_core::Result<u64> {
        self.inner.export(name, len, dest, to)
    }
}

// 3. Blob rollover `writer.finish()` failure must poison `StagedBlobs::torn_errors` so a
// subsequent `tx.commit()` cannot commit dangling `BlobRef`s to an unfinalized `.blb` file.
#[test]
fn blob_rollover_finish_error_poisons_txn_and_blocks_commit() {
    reset_probes();
    clear_buggify();

    let sim = Arc::new(SimVfs::new(9413));
    let fail_blob_sync = Arc::new(AtomicBool::new(false));
    let vfs: Arc<dyn Vfs> = Arc::new(FailBlobSyncVfs {
        inner: Arc::clone(&sim),
        fail_next_blob_sync: Arc::clone(&fail_blob_sync),
    });
    let mut cfg = tiny_lsm_cfg(RowStorage::Lsm);
    cfg.inline_value_threshold = 64;

    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (tid, _) = e.create_table(docs_schema("blobs")).unwrap();

    let big = "b".repeat(256);
    let mut tx = e.begin();
    tx.insert(tid, make_doc(1, "c", &big, "t")).unwrap();

    // Force rollover on the second blob and inject a sync error during `writer.finish()`.
    arm_buggify("blobs.force_rollover", 1);
    fail_blob_sync.store(true, Ordering::SeqCst);
    let err = tx.insert(tid, make_doc(2, "c", &big, "t")).unwrap_err();
    assert!(
        matches!(err, Error::Io { .. }),
        "expected Io error, got {err:?}"
    );
    assert!(
        probe_hits("blobs.rollover_finish_error") >= 1,
        "expected blobs.rollover_finish_error code probe"
    );

    // Even after the transient disk error clears, committing the transaction MUST fail.
    let commit_err = tx.commit().unwrap_err();
    assert!(
        matches!(commit_err, Error::Io { .. }),
        "commit must reject torn blob staging, got {commit_err:?}"
    );
    clear_buggify();

    e.close().unwrap();
    let e2 = Engine::open(sim, cfg).unwrap();
    let report = e2.verify(VerifyOptions::default()).unwrap();
    assert!(
        report.is_ok(),
        "verify after rejected blob rollover failed: {report:?}"
    );
    let rtx = e2.begin_read_only();
    assert!(rtx.scan(tid).unwrap().is_empty());
}

// VFS wrapper that fails `sync()` on `MANIFEST-*` files once when armed (simulating an ambiguous
// manifest write where `Checkpointer::deletions_suspended()` becomes true).
struct FailManifestSyncVfs {
    inner: Arc<SimVfs>,
    fail_manifest_sync: Arc<AtomicBool>,
    seg_removes: Arc<AtomicUsize>,
}

struct FailManifestSyncFile {
    inner: Box<dyn VfsFile>,
    name: String,
    fail_manifest_sync: Arc<AtomicBool>,
}

impl VfsFile for FailManifestSyncFile {
    fn len(&self) -> rizzdb_core::Result<u64> {
        self.inner.len()
    }

    fn read_all(&self) -> rizzdb_core::Result<Vec<u8>> {
        self.inner.read_all()
    }

    fn read_at(&self, offset: u64, len: usize) -> rizzdb_core::Result<Vec<u8>> {
        self.inner.read_at(offset, len)
    }

    fn append(&mut self, data: &[u8]) -> rizzdb_core::Result<()> {
        self.inner.append(data)
    }

    fn sync(&mut self) -> rizzdb_core::Result<()> {
        if self.name.starts_with("MANIFEST-")
            && self.fail_manifest_sync.swap(false, Ordering::SeqCst)
        {
            return Err(Error::Io {
                op: "sync",
                file: self.name.clone(),
                message: "injected ambiguous manifest sync failure".to_owned(),
            });
        }
        self.inner.sync()
    }

    fn sync_data(&mut self) -> rizzdb_core::Result<()> {
        if self.name.starts_with("MANIFEST-")
            && self.fail_manifest_sync.swap(false, Ordering::SeqCst)
        {
            return Err(Error::Io {
                op: "sync_data",
                file: self.name.clone(),
                message: "injected ambiguous manifest sync_data failure".to_owned(),
            });
        }
        self.inner.sync_data()
    }

    fn sync_handle(&self) -> rizzdb_core::Result<Box<dyn SyncHandle>> {
        self.inner.sync_handle()
    }
}

impl Vfs for FailManifestSyncVfs {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
        Ok(Box::new(FailManifestSyncFile {
            inner: self.inner.create(name)?,
            name: name.to_owned(),
            fail_manifest_sync: Arc::clone(&self.fail_manifest_sync),
        }))
    }

    fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsFile>> {
        Ok(Box::new(FailManifestSyncFile {
            inner: self.inner.open(name)?,
            name: name.to_owned(),
            fail_manifest_sync: Arc::clone(&self.fail_manifest_sync),
        }))
    }

    fn open_read(&self, name: &str) -> rizzdb_core::Result<Box<dyn VfsReadFile>> {
        self.inner.open_read(name)
    }

    fn list(&self) -> rizzdb_core::Result<Vec<String>> {
        self.inner.list()
    }

    fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
        self.inner.rename(from, to)
    }

    fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
        if name.ends_with(".seg") {
            self.seg_removes.fetch_add(1, Ordering::SeqCst);
        }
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

// 4. Ambiguous `install_edit` failure in `bitmap_segments` must quarantine the new `.seg` file in
// `Checkpointer::retire_queue()` rather than unlinking it directly via `vfs.remove`.
#[test]
fn bitmap_segment_ambiguous_install_edit_quarantines_via_retire_queue() {
    reset_probes();
    let sim = Arc::new(SimVfs::new(9414));
    let fail_manifest = Arc::new(AtomicBool::new(false));
    let seg_removes = Arc::new(AtomicUsize::new(0));
    let vfs: Arc<dyn Vfs> = Arc::new(FailManifestSyncVfs {
        inner: Arc::clone(&sim),
        fail_manifest_sync: Arc::clone(&fail_manifest),
        seg_removes: Arc::clone(&seg_removes),
    });
    let cfg = tiny_lsm_cfg(RowStorage::Lsm);
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e.create_table(docs_schema("docs")).unwrap();
    let (bm_ix, _) = e
        .create_index("docs_cat_bm", tid, ColumnId::new(1))
        .unwrap();

    let mut tx = e.begin();
    tx.insert(tid, make_doc(1, "alpha", "body", "t1")).unwrap();
    tx.commit().unwrap();
    e.gc();

    // Arm manifest sync failure right before bitmap maintenance installs the new `.seg` file.
    seg_removes.store(0, Ordering::SeqCst);
    fail_manifest.store(true, Ordering::SeqCst);
    let _ = e.maintain_one(rizzdb_txn::RepId::Index(bm_ix));
    assert!(
        probe_hits("bitmap_segments.install_edit_retire_queue") >= 1,
        "expected bitmap_segments.install_edit_retire_queue code probe"
    );
    // Because manifest write was ambiguous (`deletions_suspended() == true`), the new `.seg`
    // MUST stay quarantined on disk (zero `.seg` unlinks!).
    assert_eq!(
        seg_removes.load(Ordering::SeqCst),
        0,
        "ambiguous manifest failure must not directly unlink newly written .seg file"
    );
    let seg_files: Vec<String> = sim
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".seg"))
        .collect();
    assert!(
        !seg_files.is_empty(),
        "quarantined .seg file must remain on disk while deletions are suspended"
    );
}

// 5. Online `Engine::verify` and offline `Engine::verify_offline` must pass with zero findings on
// `RowStorage::Column` tables after post-`.sys` `ADD COLUMN` and `DROP TABLE`.
#[test]
fn verify_column_primary_after_add_column_and_drop_table() {
    let vfs = Arc::new(SimVfs::new(9415));
    let cfg = tiny_lsm_cfg(RowStorage::Column);
    let e = Engine::create(vfs.clone(), cfg.clone()).unwrap();
    let (t1, _) = e.create_table(docs_schema("t1")).unwrap();
    let (t2, _) = e.create_table(docs_schema("t2")).unwrap();

    {
        let mut tx = e.begin();
        for i in 1..=20i64 {
            tx.insert(t1, make_doc(i, "a", "t1-row", "gold")).unwrap();
            tx.insert(t2, make_doc(i, "b", "t2-row", "silver")).unwrap();
        }
        tx.commit().unwrap();
    }
    e.checkpoint().unwrap();

    // Post-`.sys` `ALTER TABLE ADD COLUMN` on `t1` + flush `t1`'s new column-primary `.run`
    // WITHOUT writing a new `.sys` checkpoint!
    e.add_column(
        t1,
        ColumnDef {
            name: "extra".to_owned(),
            data_type: DataType::Int64,
            nullable: true,
        },
        Value::Null,
    )
    .unwrap();
    {
        let mut tx = e.begin();
        for i in 21..=60i64 {
            tx.insert(
                t1,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text("a"),
                    Value::text("t1-wide"),
                    Value::Json(Json::parse(r#"{"tier":"gold"}"#).unwrap()),
                    Value::Int64(i * 10),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    // Flush `t1` to disk so a column-primary `.run` with 5 columns is installed in the manifest
    // while `.sys` still has only 4 columns!
    while e.maintain_storage_for(t1) {}

    // Now `DROP TABLE t2` (without checkpointing so the manifest still lists `t2`'s column-primary
    // `.run` files, while `catalog.table_def(latest_ver, t2)` returns `UnknownTable`!).
    e.drop_table(t2).unwrap();

    let online = e.verify(VerifyOptions::default()).unwrap();
    assert!(
        online.is_ok(),
        "online Engine::verify reported false findings after ADD COLUMN + DROP TABLE: {online:?}"
    );

    // Freeze a crash snapshot BEFORE close (so `.sys` still lacks `extra` AND `t2` is still in
    // `held.tables` while dropped in WAL; ignore in-flight uninstalled spill runs via
    // `check_orphans: false`, asserting zero corruption/format/cross-structure findings).
    let uncheckpointed = Arc::new(vfs.crash(105));
    let offline_uncheckpointed = Engine::verify_offline(
        uncheckpointed,
        cfg.clone(),
        VerifyOptions {
            check_orphans: false,
            ..VerifyOptions::default()
        },
    )
    .unwrap();
    assert!(
        offline_uncheckpointed.is_ok(),
        "verify_offline reported false findings on uncheckpointed ADD COLUMN + DROP TABLE: {offline_uncheckpointed:?}"
    );

    e.checkpoint().unwrap();
    e.close().unwrap();
    let offline = Engine::verify_offline(vfs, cfg.clone(), VerifyOptions::default()).unwrap();
    assert!(
        offline.is_ok(),
        "verify_offline reported false findings after checkpoint + close: {offline:?}"
    );

    // Case B: `ADD COLUMN` + 5-column `.run` manifested, followed by `DROP TABLE u2` sealed via
    // `close()` WITHOUT another checkpoint — `u2`'s column-primary `.run` files remain in the
    // manifest while `u2` is dropped in the WAL; `verify_offline` with `check_orphans: true`
    // must resolve `u2`'s historical `TableDef` and report zero findings.
    let vfs2 = Arc::new(SimVfs::new(9416));
    let e2 = Engine::create(vfs2.clone(), cfg.clone()).unwrap();
    let (u1, _) = e2.create_table(docs_schema("u1")).unwrap();
    let (u2, _) = e2.create_table(docs_schema("u2")).unwrap();
    {
        let mut tx = e2.begin();
        for i in 1..=12i64 {
            tx.insert(u1, make_doc(i, "a", "u1", "gold")).unwrap();
            tx.insert(u2, make_doc(i, "b", "u2", "silver")).unwrap();
        }
        tx.commit().unwrap();
    }
    e2.add_column(
        u1,
        ColumnDef {
            name: "extra".to_owned(),
            data_type: DataType::Int64,
            nullable: true,
        },
        Value::Null,
    )
    .unwrap();
    {
        let mut tx = e2.begin();
        for i in 13..=30i64 {
            tx.insert(
                u1,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text("a"),
                    Value::text("u1-after-add"),
                    Value::Json(Json::parse(r#"{"tier":"gold"}"#).unwrap()),
                    Value::Int64(i * 10),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    e2.checkpoint().unwrap();
    e2.drop_table(u2).unwrap();
    e2.close().unwrap();

    let offline2 = Engine::verify_offline(vfs2, cfg, VerifyOptions::default()).unwrap();
    assert!(
        offline2.is_ok(),
        "verify_offline reported false findings on dropped column-primary table runs: {offline2:?}"
    );
}

// 6. Draining a chunked commit from `CommitFence::enter_exclusive_manifest` (`bulk_load`) and
// concurrent `maintain_one` (`rank::MAINTENANCE`) must never panic on lock-rank inversion or
// deadlock.
#[test]
fn chunked_commit_drain_under_bulk_gate_and_maintenance_has_no_rank_inversion() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(9417));
        let mut cfg = tiny_lsm_cfg(storage);
        cfg.write_set_spill_bytes = 2048;
        cfg.lsm = LsmConfig {
            run_target_bytes: 16 * 1024,
            l0_trigger: 4,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(8192);
        let e = Arc::new(Engine::create(vfs, cfg).unwrap());

        let (t_chunked, _) = e.create_table(docs_schema("t_chunked")).unwrap();
        let (bm_ix, _) = e
            .create_index("t_chunked_bm", t_chunked, ColumnId::new(1))
            .unwrap();

        let pad = "c".repeat(180);
        for round in 0..4i64 {
            let (t_bulk, _) = e
                .create_table(docs_schema(&format!("t_bulk_{round}")))
                .unwrap();

            let e_chunk = Arc::clone(&e);
            let pad_clone = pad.clone();
            let h_chunk = std::thread::spawn(move || {
                let mut tx = e_chunk.begin();
                for i in 0..100i64 {
                    let id = round * 1000 + i;
                    tx.insert(
                        t_chunked,
                        make_doc(id, "alpha", &format!("chunked-{id}-{pad_clone}"), "prod"),
                    )
                    .unwrap();
                }
                tx.commit().unwrap().unwrap();
            });

            let e_bulk = Arc::clone(&e);
            let h_bulk = std::thread::spawn(move || {
                let rows: Vec<Row> = (0..32i64)
                    .map(|i| make_doc(i, "bulk", "bulk-body", "prod"))
                    .collect();
                e_bulk.bulk_load(t_bulk, rows).unwrap();
            });

            let e_maint = Arc::clone(&e);
            let h_maint = std::thread::spawn(move || {
                for _ in 0..4 {
                    let _ = e_maint.maintain_one(rizzdb_txn::RepId::Index(bm_ix));
                }
            });

            h_chunk.join().unwrap();
            h_bulk.join().unwrap();
            h_maint.join().unwrap();
        }

        let report = e.verify(VerifyOptions::default()).unwrap();
        assert!(
            report.is_ok(),
            "[{storage:?}] verify failed after concurrent chunked + bulk_load + maintenance: {report:?}"
        );
        Arc::try_unwrap(e).unwrap().close().unwrap();
    }
}

// 7. Concurrent `finish_staged_jbm_build` + `drop_index` / `Engine::close` must never deadlock
// holding the close gate across `remove_rep`.
#[test]
fn jbm_staged_build_concurrent_drop_and_close_never_deadlocks() {
    for round in 0..8u64 {
        let vfs = Arc::new(SimVfs::new(9420 + round));
        let mut cfg = tiny_lsm_cfg(RowStorage::Lsm);
        cfg.maintenance = Maintenance::Background { workers: 2 };
        let e = Arc::new(Engine::create(vfs, cfg).unwrap());
        let (tid, _) = e.create_table(docs_schema("docs")).unwrap();
        {
            let mut tx = e.begin();
            for i in 1..=64i64 {
                tx.insert(tid, make_doc(i, "a", "body", "prod")).unwrap();
            }
            tx.commit().unwrap();
        }

        let e_create = Arc::clone(&e);
        let h = std::thread::spawn(move || {
            if let Ok((idx_id, _)) =
                e_create.create_json_bitmap_index("docs_jbm", tid, ColumnId::new(3))
            {
                let _ = e_create.drop_index(idx_id);
            }
        });

        // Race a concurrent drop or close while the staged JBM build is finalizing.
        std::thread::sleep(Duration::from_millis(round % 3));
        h.join().unwrap();
        Arc::try_unwrap(e).unwrap().close().unwrap();
    }
}
