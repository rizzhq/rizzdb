//! Real-filesystem (`StdVfs`) durability & fsyncgate validation (`ADR-0011`, `ADR-0017`, `ADR-0092`):
//!
//! 1. **Post-"fsyncgate" `fsync`/`fdatasync` error handling:** wraps a real `StdVfs` on a temp
//!    directory and injects a *one-shot* `EIO` on `sync_data` / `sync` (mimicking Linux >= 4.13
//!    where a second `fsync` on the same fd can falsely succeed after `PG_dirty` was cleared).
//!    Proves the engine immediately poisons itself rather than retrying `fsync` or falsely reporting
//!    durability, rejects all later commits with `Error::Poisoned`, and recovers cleanly on reopen
//!    with `Engine::verify` clean.
//! 2. **Directory `sync_dir` failure:** injects a `sync_dir` failure during WAL rollover /
//!    checkpoint on real `StdVfs` and proves previously acknowledged commits remain intact and
//!    reopen + `Engine::verify` succeed cleanly.
//! 3. **Preallocated WAL rollover (`StdVfs::prefers_preallocation() == true`):** writes across
//!    multiple preallocated WAL segments on real `StdVfs` and verifies clean recovery and
//!    `Engine::verify` after abrupt drop without clean `close()`.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Result, Row, TableDefInput, Value};
use rizzdb_log::vfs::{SyncHandle, Vfs, VfsFile, VfsLock, VfsReadFile};
use rizzdb_log::{DurableConfig, StdVfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, Maintenance, RowStorage, VerifyOptions};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rizzdb-realfs-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Wraps a real [`StdVfs`] and injects one-shot `EIO` on `sync` / `sync_data` / `sync_dir`
/// to simulate Linux post-"fsyncgate" error semantics where a subsequent `fsync` call on the same
/// descriptor would succeed even though the prior writeback failed.
struct FsyncGateStdVfs {
    inner: Arc<StdVfs>,
    fail_next_wal_sync: Arc<AtomicBool>,
    fail_next_sync_dir: Arc<AtomicBool>,
    wal_sync_calls: Arc<AtomicUsize>,
}

impl FsyncGateStdVfs {
    fn new(inner: Arc<StdVfs>) -> Self {
        Self {
            inner,
            fail_next_wal_sync: Arc::new(AtomicBool::new(false)),
            fail_next_sync_dir: Arc::new(AtomicBool::new(false)),
            wal_sync_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn arm_wal_sync_failure(&self) {
        self.fail_next_wal_sync.store(true, Ordering::SeqCst);
    }

    fn arm_sync_dir_failure(&self) {
        self.fail_next_sync_dir.store(true, Ordering::SeqCst);
    }

    fn wal_sync_calls(&self) -> usize {
        self.wal_sync_calls.load(Ordering::SeqCst)
    }

    fn wrap_file(&self, name: &str, file: Box<dyn VfsFile>) -> Box<dyn VfsFile> {
        Box::new(FsyncGateFile {
            inner: file,
            is_wal: name.starts_with("wal-"),
            fail_next_wal_sync: Arc::clone(&self.fail_next_wal_sync),
            wal_sync_calls: Arc::clone(&self.wal_sync_calls),
        })
    }
}

struct FsyncGateFile {
    inner: Box<dyn VfsFile>,
    is_wal: bool,
    fail_next_wal_sync: Arc<AtomicBool>,
    wal_sync_calls: Arc<AtomicUsize>,
}

struct FsyncGateSyncHandle {
    inner: Box<dyn SyncHandle>,
    is_wal: bool,
    fail_next_wal_sync: Arc<AtomicBool>,
    wal_sync_calls: Arc<AtomicUsize>,
}

impl SyncHandle for FsyncGateSyncHandle {
    fn sync_data(&self) -> Result<()> {
        if self.is_wal {
            self.wal_sync_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_next_wal_sync.swap(false, Ordering::SeqCst) {
                return Err(Error::Io {
                    op: "sync_data",
                    file: "wal".to_owned(),
                    message: "injected fsyncgate EIO".to_owned(),
                });
            }
        }
        self.inner.sync_data()
    }
}

impl VfsFile for FsyncGateFile {
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        self.inner.read_all()
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.inner.read_at(offset, len)
    }

    fn append(&mut self, data: &[u8]) -> Result<()> {
        self.inner.append(data)
    }

    fn sync(&mut self) -> Result<()> {
        if self.is_wal {
            self.wal_sync_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_next_wal_sync.swap(false, Ordering::SeqCst) {
                return Err(Error::Io {
                    op: "sync",
                    file: "wal".to_owned(),
                    message: "injected fsyncgate EIO".to_owned(),
                });
            }
        }
        self.inner.sync()
    }

    fn sync_data(&mut self) -> Result<()> {
        if self.is_wal {
            self.wal_sync_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_next_wal_sync.swap(false, Ordering::SeqCst) {
                return Err(Error::Io {
                    op: "sync_data",
                    file: "wal".to_owned(),
                    message: "injected fsyncgate EIO".to_owned(),
                });
            }
        }
        self.inner.sync_data()
    }

    fn sync_handle(&self) -> Result<Box<dyn SyncHandle>> {
        Ok(Box::new(FsyncGateSyncHandle {
            inner: self.inner.sync_handle()?,
            is_wal: self.is_wal,
            fail_next_wal_sync: Arc::clone(&self.fail_next_wal_sync),
            wal_sync_calls: Arc::clone(&self.wal_sync_calls),
        }))
    }
}

impl Vfs for FsyncGateStdVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        let f = self.inner.create(name)?;
        Ok(self.wrap_file(name, f))
    }

    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        let f = self.inner.open(name)?;
        Ok(self.wrap_file(name, f))
    }

    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        let f = self.inner.create_preallocated(name, len)?;
        Ok(self.wrap_file(name, f))
    }

    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        self.inner.open_read(name)
    }

    fn list(&self) -> Result<Vec<String>> {
        self.inner.list()
    }

    fn list_other(&self) -> Result<Vec<String>> {
        self.inner.list_other()
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.inner.rename(from, to)
    }

    fn remove(&self, name: &str) -> Result<()> {
        self.inner.remove(name)
    }

    fn sync_dir(&self) -> Result<()> {
        if self.fail_next_sync_dir.swap(false, Ordering::SeqCst) {
            return Err(Error::Io {
                op: "sync_dir",
                file: String::new(),
                message: "injected directory fsync EIO".to_owned(),
            });
        }
        self.inner.sync_dir()
    }

    fn prefers_preallocation(&self) -> bool {
        self.inner.prefers_preallocation()
    }

    fn random_u64(&self) -> u64 {
        self.inner.random_u64()
    }

    fn lock(&self) -> Result<Box<dyn VfsLock>> {
        self.inner.lock()
    }

    fn exists(&self, name: &str) -> Result<bool> {
        self.inner.exists(name)
    }

    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
        self.inner.export(name, len, dest, to)
    }
}

fn kv_table() -> TableDefInput {
    TableDefInput {
        name: "real_fs_kv".to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn real_fs_config() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        durable: DurableConfig {
            segment_size: 16 * 1024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig::tiny(),
        inline_value_threshold: 64,
        ..EngineConfig::default()
    }
}

#[test]
fn std_vfs_wal_fsync_failure_poisons_engine_without_retry_and_recovers_cleanly() {
    let dir = TempDir::new("fsyncgate");
    let std_vfs = Arc::new(StdVfs::new(dir.path()).unwrap());
    assert!(std_vfs.prefers_preallocation());
    let gated = Arc::new(FsyncGateStdVfs::new(Arc::clone(&std_vfs)));

    let tid = {
        let engine = Engine::create(Arc::clone(&gated) as Arc<dyn Vfs>, real_fs_config()).unwrap();
        let (tid, _) = engine.create_table(kv_table()).unwrap();

        // Commit 5 acknowledged rows on real StdVfs.
        for k in 0..5i64 {
            let mut tx = engine.begin();
            tx.insert(tid, Row::new(vec![Value::Int64(k), Value::text("ack-ok")]))
                .unwrap();
            tx.commit().unwrap();
        }

        // Arm a one-shot EIO on WAL sync_data (Linux fsyncgate model: a retry would succeed).
        let calls_before = gated.wal_sync_calls();
        gated.arm_wal_sync_failure();
        let mut tx_fail = engine.begin();
        tx_fail
            .insert(
                tid,
                Row::new(vec![Value::Int64(99), Value::text("must-fail-sync")]),
            )
            .unwrap();
        let err = tx_fail.commit().unwrap_err();
        assert!(
            matches!(err, Error::CommitOutcomeUnknown),
            "expected CommitOutcomeUnknown on post-append WAL fsync failure, got {err:?}"
        );
        // Must have attempted sync exactly once (no fsync retry) and poisoned the engine.
        assert_eq!(gated.wal_sync_calls(), calls_before + 1);
        assert!(
            engine.poisoned(),
            "engine must poison itself after WAL fsync failure (fsyncgate safety)"
        );

        // Subsequent commits must fail with Poisoned without touching fsync again.
        let mut tx_after = engine.begin();
        let after_err = match tx_after.insert(
            tid,
            Row::new(vec![Value::Int64(100), Value::text("after-poison")]),
        ) {
            Ok(_) => tx_after.commit().unwrap_err(),
            Err(e) => e,
        };
        assert!(
            matches!(after_err, Error::Poisoned),
            "expected Poisoned after WAL fsync failure, got {after_err:?}"
        );
        assert_eq!(gated.wal_sync_calls(), calls_before + 1);
        tid
    };

    // Reopen on clean StdVfs: every previously acknowledged row (0..5) must survive and verify()
    // must report zero findings.
    let reopened = Engine::open(std_vfs as Arc<dyn Vfs>, real_fs_config()).unwrap();
    let ro = reopened.begin_read_only();
    for k in 0..5i64 {
        let (_, row) = ro
            .get_by_pk(tid, &[Value::Int64(k)])
            .unwrap()
            .unwrap_or_else(|| panic!("acknowledged key {k} lost after fsync-failure recovery"));
        assert_eq!(row.values()[1], Value::text("ack-ok"));
    }
    drop(ro);
    let report = reopened.verify(VerifyOptions::default()).unwrap();
    assert!(
        report.is_ok(),
        "verify after StdVfs fsync-failure recovery reported findings: {:?}",
        report.findings
    );
    reopened.close().unwrap();
}

#[test]
fn std_vfs_sync_dir_failure_and_preallocated_wal_rollover_recover_cleanly() {
    let dir = TempDir::new("syncdir");
    let std_vfs = Arc::new(StdVfs::new(dir.path()).unwrap());
    let gated = Arc::new(FsyncGateStdVfs::new(Arc::clone(&std_vfs)));

    let tid = {
        let engine = Engine::create(Arc::clone(&gated) as Arc<dyn Vfs>, real_fs_config()).unwrap();
        let (tid, _) = engine.create_table(kv_table()).unwrap();

        // Write enough rows + out-of-row blobs to trigger multiple preallocated WAL rollovers
        // (`segment_size = 16 KiB`) on real StdVfs.
        for k in 0..80i64 {
            let mut tx = engine.begin();
            let payload = format!("prealloc-row-{k}-{}", "z".repeat(256));
            tx.insert(tid, Row::new(vec![Value::Int64(k), Value::text(&payload)]))
                .unwrap();
            tx.commit().unwrap();
        }

        // Inject a directory sync failure during checkpoint; checkpoint must fail safely without
        // corrupting durable state or losing acknowledged rows.
        gated.arm_sync_dir_failure();
        let cp_err = engine.checkpoint_flushing();
        assert!(
            cp_err.is_err(),
            "expected checkpoint to fail when sync_dir returns EIO"
        );
        // Simulate abrupt crash by dropping engine without close().
        tid
    };

    let reopened = Engine::open(std_vfs as Arc<dyn Vfs>, real_fs_config()).unwrap();
    let ro = reopened.begin_read_only();
    for k in 0..80i64 {
        let expected = format!("prealloc-row-{k}-{}", "z".repeat(256));
        let (_, row) = ro
            .get_by_pk(tid, &[Value::Int64(k)])
            .unwrap()
            .unwrap_or_else(|| panic!("acknowledged key {k} lost after preallocated WAL crash"));
        assert_eq!(row.values()[1], Value::text(&expected));
    }
    drop(ro);
    let report = reopened.verify(VerifyOptions::default()).unwrap();
    assert!(
        report.is_ok(),
        "verify after StdVfs preallocated WAL + sync_dir failure reported findings: {:?}",
        report.findings
    );
    reopened.close().unwrap();
}
