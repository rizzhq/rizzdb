//! Online backup (ADR-0040), local tests: a restore equals the source's
//! snapshot at `T` under concurrent writers with flushes, compactions and checkpoints forced
//! between exports (row and column-primary tables, a bitmap and an ordered index, the catalog);
//! the hold defers deletions; `T` without frames; a prepared spare; an interrupted backup is
//! named; non-empty destinations are refused; a backup during an index build and after DDL.

#![allow(clippy::unwrap_used)]
// Writers are real threads with owned transactions; the tests own their temporary directories.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, KeyRange, Row, RowId, TableDefInput, TableId,
    Value,
};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_model::seed;
use rizzdb_txn::{
    BackupOptions, BackupPoint, BackupReport, Engine, EngineConfig, EngineInner, LsmConfig,
    OwnedTxn, RowStorage, TestHooks, WalPreallocation, WorkerPool,
};

const COLUMN_TABLE: &str = "col";

fn table(name: &str) -> TableDefInput {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            col("k", DataType::Int64),
            col("g", DataType::Int64),
            col("v", DataType::Text),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, round: u64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::Int64(k % 7),
        Value::text(&format!("v-{k}-{round}")),
    ])
}

/// Small LSM settings (many runs and compactions), a row table and a column-primary one.
fn config() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        column_primary_tables: vec![COLUMN_TABLE.to_owned()],
        durable: DurableConfig {
            segment_size: 8 << 10,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            l0_trigger: 2,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(4 << 10),
        test: TestHooks {
            work_batch: 16,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k, 0)).unwrap();
    }
    tx.commit().unwrap();
}

fn rows_of(tx: &rizzdb_txn::Txn<'_>, t: TableId) -> Vec<(RowId, Row)> {
    tx.scan(t).unwrap()
}

/// The restored database equals the source's snapshot at `T` table by table, each index
/// answers as a fresh build of the rows would, and the catalog is the same.
fn assert_restore_equals(
    source_at_t: &rizzdb_txn::Txn<'_>,
    restored: &Engine,
    report: &BackupReport,
    tables: &[TableId],
    bitmap: IndexId,
    ordered: IndexId,
) {
    assert_eq!(restored.visible_ts(), report.backup_ts, "recovered to T");
    // The indexes as the restore leaves them, covered by maintenance (no executor).
    let ts = restored.visible_ts();
    assert!(restored.wait_for_index(bitmap, ts, Duration::from_secs(60)));
    restored
        .wait_index_ready(ordered, Duration::from_secs(60))
        .unwrap();
    let now = restored.begin_read_only();
    for &t in tables {
        assert_eq!(
            now.table_def(t).unwrap(),
            source_at_t.table_def(t).unwrap(),
            "{t}"
        );
        assert_eq!(rows_of(&now, t), rows_of(source_at_t, t), "table {t}");
    }
    let rows = rows_of(&now, tables[0]);
    for g in 0..7 {
        let want: Vec<(RowId, Row)> = rows
            .iter()
            .filter(|(_, r)| r.values()[1] == Value::Int64(g))
            .cloned()
            .collect();
        assert_eq!(
            now.index_lookup(bitmap, &Value::Int64(g)).unwrap(),
            want,
            "bitmap {g}"
        );
    }
    let mut want: Vec<(Vec<Value>, RowId)> = rows
        .iter()
        .map(|(id, r)| (vec![r.values()[2].clone()], *id))
        .collect();
    want.sort();
    let got = now.index_entries(ordered, &KeyRange::all(), None).unwrap();
    assert_eq!(got, want, "ordered index");
}

/// One iteration of `backup_equals_snapshot`.
fn equals_snapshot(executor: &Arc<WorkerPool>, seed: u64) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let vfs = SimVfs::new(seed);
    let mut cfg = config();
    cfg.maintenance = rizzdb_txn::Maintenance::Executor(executor.clone());
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (rows_t, _) = e.create_table(table("rows")).unwrap();
    let (col_t, _) = e.create_table(table(COLUMN_TABLE)).unwrap();
    let tables = [rows_t, col_t];
    let (bitmap, _) = e.create_index("by_g", rows_t, ColumnId::new(1)).unwrap();
    let (ordered, _) = e
        .create_ordered_index("by_v", rows_t, vec![ColumnId::new(2)], false)
        .unwrap();
    e.wait_index_ready(ordered, Duration::from_secs(60))
        .unwrap();
    for &t in &tables {
        insert(&e, t, 0..200);
    }
    // Forced storage work between exports: flushes, compactions and checkpoints.
    let forced = Arc::new(AtomicU64::new(0));
    {
        let (forced, choice) = (forced.clone(), rng.random::<u64>());
        e.set_backup_hook(Some(Arc::new(
            move |e: &EngineInner, point: &BackupPoint| {
                if *point == BackupPoint::Held {
                    // Between the hold and the seal: flushes and a checkpoint of commits at or
                    // below the coming `T` (a hold taken after the seal would see them above
                    // it, without their WAL records in the backup).
                    for t in tables {
                        let _ = e.lsm_freeze(t);
                        let _ = e.lsm_flush(t);
                    }
                    e.checkpoint().expect("the hold's checkpoint");
                    return;
                }
                if !matches!(point, BackupPoint::Export(_)) {
                    return;
                }
                let n = forced.fetch_add(1, SeqCst);
                let t = tables[usize::try_from((n ^ choice) % 2).unwrap()];
                match (n ^ choice) % 3 {
                    0 => {
                        let _ = e.lsm_freeze(t);
                        let _ = e.lsm_flush(t);
                    }
                    1 => {
                        let _ = e.lsm_compact(t);
                    }
                    _ => {
                        let _ = e.checkpoint();
                    }
                }
            },
        )));
    }
    // Four writers on owned transactions: inserts, updates and deletes until the backup ends.
    let stop = Arc::new(AtomicBool::new(false));
    let s = e.session();
    let writers: Vec<_> = (0..4u64)
        .map(|w| {
            let (s, stop) = (s.clone(), stop.clone());
            let mut rng = ChaCha8Rng::seed_from_u64(seed ^ (w + 1));
            std::thread::spawn(move || {
                let mut round = 0;
                while !stop.load(SeqCst) {
                    round += 1;
                    let t = tables[usize::try_from(w % 2).unwrap()];
                    let mut tx: OwnedTxn = s.begin().unwrap();
                    let k = rng.random_range(0..400i64);
                    let _ = match tx.get_by_pk(t, &[Value::Int64(k)]) {
                        Ok(Some((id, _))) if rng.random_bool(0.3) => tx.delete(t, id),
                        Ok(Some((id, _))) => tx.update(t, id, row(k, round)),
                        Ok(None) => tx.insert(t, row(k, round)).map(|_| ()),
                        Err(e) => Err(e),
                    };
                    match tx.commit() {
                        Ok(_) | Err(Error::WriteConflict { .. }) => {}
                        Err(e) => panic!("writer {w}: {e:?}"),
                    }
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(rng.random_range(0..5)));
    let pin = e.begin_read_only(); // keeps `read_at(T)` above the version horizon
    let dest = SimVfs::new(seed ^ 0xDE57);
    let report = e.backup(shared(&dest), BackupOptions::default()).unwrap();
    stop.store(true, SeqCst);
    for w in writers {
        w.join().unwrap();
    }
    e.set_backup_hook(None);
    assert!(
        forced.load(SeqCst) > 0,
        "storage work forced between exports"
    );
    assert!(e.horizon() <= report.backup_ts && pin.snapshot().read_ts <= report.backup_ts);
    assert!(report.files > 0 && report.wal_segments > 0, "{report:?}");
    let at_t = e.read_at(report.backup_ts).unwrap();
    let restored = Engine::open(shared(&dest), config()).unwrap();
    assert_restore_equals(&at_t, &restored, &report, &tables, bitmap, ordered);
    drop((at_t, pin));
}

/// Exit 8's equivalence: 50 seeds (`RIZZDB_SEED` reruns one).
#[test]
fn slow_backup_equals_snapshot() {
    let executor = WorkerPool::new(2);
    seed::for_each_seed(50, |s| equals_snapshot(&executor, s));
    assert!(executor.panics().is_empty(), "{:?}", executor.panics());
}

/// An engine without an executor with one LSM table holding `rows` rows in several runs.
fn quiet(seed: u64, rows: i64) -> (SimVfs, Engine, TableId) {
    let vfs = SimVfs::new(seed);
    let e = Engine::create(shared(&vfs), config()).unwrap();
    let (t, _) = e.create_table(table("rows")).unwrap();
    e.checkpoint().unwrap();
    for k in (0..rows).step_by(50) {
        insert(&e, t, k..(k + 50).min(rows));
        e.checkpoint_flushing().unwrap();
    }
    (vfs, e, t)
}

fn keys(e: &EngineInner, t: TableId) -> Vec<i64> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => k,
            _ => panic!("int keys"),
        })
        .collect()
}

/// README invariant 6: files a compaction retires while a backup holds them stay until it
/// ends (a checkpoint's cleanup during the backup keeps them), are reported as held, and are
/// deleted by the first cleanup after it.
#[test]
fn backup_hold_defers_deletion() {
    let (vfs, e, t) = quiet(11, 300);
    let held: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    {
        let held = held.clone();
        let src = vfs.clone();
        e.set_backup_hook(Some(Arc::new(
            move |e: &EngineInner, point: &BackupPoint| {
                match point {
                    BackupPoint::Held => {
                        *held.lock().unwrap() = e
                            .current_manifest()
                            .files()
                            .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
                            .collect();
                        // Every level-0 run is merged away, and a checkpoint's cleanup runs.
                        e.lsm_drain_level0(t).unwrap();
                        insert(e, t, 10_000..10_001);
                        e.checkpoint_flushing().unwrap();
                    }
                    BackupPoint::Sealed => {
                        for name in held.lock().unwrap().iter() {
                            assert!(src.exists(name).unwrap(), "{name} kept by the hold");
                        }
                    }
                    BackupPoint::Export(_) => {}
                }
            },
        )));
    }
    let dest = SimVfs::new(12);
    let report = e.backup(shared(&dest), BackupOptions::default()).unwrap();
    e.set_backup_hook(None);
    assert!(report.held_retired_bytes > 0, "{report:?}");
    let retired: Vec<String> = {
        let now: std::collections::BTreeSet<String> = e
            .current_manifest()
            .files()
            .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
            .collect();
        held.lock()
            .unwrap()
            .iter()
            .filter(|n| !now.contains(*n))
            .cloned()
            .collect()
    };
    assert!(!retired.is_empty());
    for name in &retired {
        assert!(
            vfs.exists(name).unwrap(),
            "{name} still there right after the backup"
        );
    }
    // The next install's cleanup deletes them.
    insert(&e, t, 10_001..10_002);
    e.checkpoint_flushing().unwrap();
    for name in &retired {
        assert!(!vfs.exists(name).unwrap(), "{name} deleted after the hold");
    }
    let restored = Engine::open(shared(&dest), config()).unwrap();
    assert_eq!(restored.visible_ts(), report.backup_ts);
    assert_eq!(keys(&restored, t).len(), 301);
}

/// `T` when the current segment has no frames: the seal starts no segment, `T` is the WAL's
/// `appended_through`, and every frame lies in the already sealed segments.
#[test]
fn backup_seal_without_frames() {
    let (vfs, e, t) = quiet(13, 120);
    let segments = || rizzdb_log::wal::list_segments(&vfs).unwrap().len();
    let before = segments();
    let (d1, d2) = (SimVfs::new(14), SimVfs::new(15));
    let first = e.backup(shared(&d1), BackupOptions::default()).unwrap();
    assert_eq!(first.backup_ts, e.assigned_ts());
    assert_eq!(segments(), before + 1, "the first seal starts a segment");
    let second = e.backup(shared(&d2), BackupOptions::default()).unwrap();
    assert_eq!(second.backup_ts, first.backup_ts, "T without frames");
    assert_eq!(segments(), before + 1, "no frames: no new segment");
    assert_eq!(second.wal_segments, first.wal_segments);
    for d in [d1, d2] {
        let restored = Engine::open(shared(&d), config()).unwrap();
        assert_eq!(restored.visible_ts(), first.backup_ts);
        assert_eq!(keys(&restored, t), (0..120).collect::<Vec<_>>());
    }
}

/// A temporary directory removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rizzdb-backup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Round 2 L7: on `StdVfs` with preallocation on and no concurrent rollover, the seal's
/// rollover renames the spare the backup prepared first: no segment is created or zero-filled
/// inside the commit section (the engine's `CheckedVfs` sees the whole backup).
#[cfg(unix)]
#[test]
fn backup_prepares_a_spare() {
    let (src_dir, dest_dir) = (TempDir::new("spare-src"), TempDir::new("spare-dest"));
    let src: Arc<dyn Vfs> = Arc::new(rizzdb_log::StdVfs::new(&src_dir.0).unwrap());
    let cfg = EngineConfig {
        wal_preallocation: WalPreallocation::On,
        ..config()
    };
    let e = Engine::create(src, cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("rows")).unwrap();
    insert(&e, t, 0..50);
    let used = e.wal_spares_used().unwrap();
    let dest: Arc<dyn Vfs> = Arc::new(rizzdb_log::StdVfs::new(&dest_dir.0).unwrap());
    let report = e.backup(dest.clone(), BackupOptions::default()).unwrap();
    assert_eq!(
        e.wal_spares_used().unwrap(),
        used + 1,
        "the seal used the prepared spare"
    );
    assert_eq!(
        e.lsm_stats().section_io,
        0,
        "no other file operation in the section"
    );
    // The exported segments end at their last frame, without the
    // preallocated zeros (`segment_size` 8 KiB of each).
    let wal: Vec<(u64, u64)> = dest
        .list()
        .unwrap()
        .iter()
        .filter(|n| n.starts_with("wal-"))
        .map(|n| {
            let len = dest.open_read(n).unwrap().len().unwrap();
            (len, rizzdb_log::wal::frames_end(&*dest, n).unwrap())
        })
        .collect();
    assert!(!wal.is_empty());
    for &(len, end) in &wal {
        assert_eq!(len, end, "{wal:?}");
        assert!(len < 8 << 10, "{wal:?}");
    }
    drop(e);
    let restored = Engine::open(dest, cfg).unwrap();
    assert_eq!(restored.visible_ts(), report.backup_ts);
    assert_eq!(keys(&restored, t), (0..50).collect::<Vec<_>>());
}

/// Finding L9: a backup halted before its manifest's write and crashed leaves a directory
/// `open` refuses with `ManifestMissing` and a new backup refuses with `DatabaseExists`; a
/// backup that fails without a crash removes its own files, and the directory takes a new one.
#[test]
fn interrupted_backup_is_named() {
    let (_vfs, e, t) = quiet(16, 120);
    // The operations a complete backup makes in `dest`; the manifest's are the last four
    // (create, append, sync, `sync_dir`).
    let probe = SimVfs::new(17);
    e.backup(shared(&probe), BackupOptions::default()).unwrap();
    let total = probe.ops();
    let dest = SimVfs::new(18);
    let before = dest.ops();
    dest.halt_after(total - before - 4);
    assert!(e.backup(shared(&dest), BackupOptions::default()).is_err());
    let crashed = dest.crash(19);
    assert!(!crashed.list().unwrap().is_empty(), "the exports survive");
    assert!(matches!(
        Engine::open(shared(&crashed), config()),
        Err(Error::ManifestMissing)
    ));
    assert!(matches!(
        e.backup(shared(&crashed), BackupOptions::default()),
        Err(Error::DatabaseExists)
    ));
    // Without a crash: the manifest's sync fails, and the backup removes what it created.
    let failing = SimVfs::new(20);
    failing.fail_syncs_matching("MANIFEST-");
    assert!(
        e.backup(shared(&failing), BackupOptions::default())
            .is_err()
    );
    assert!(failing.list().unwrap().is_empty(), "{:?}", failing.list());
    failing.clear_faults();
    let report = e
        .backup(shared(&failing), BackupOptions::default())
        .unwrap();
    let restored = Engine::open(shared(&failing), config()).unwrap();
    assert_eq!(restored.visible_ts(), report.backup_ts);
    assert_eq!(keys(&restored, t).len(), 120);
}

/// A `dest` over a `SimVfs`: once the backup has created its manifest,
/// `dest.sync_dir` fails (the first call only, or every later one), and with `fail_remove` the
/// manifest's `remove` fails. With `fail_create` the manifest's `create` fails (nothing is
/// created); with `remove_then_fail` the manifest's `remove` takes effect and then fails; with
/// `fail_exists` every `exists` fails once the manifest's `create` was called.
struct FailingDest {
    sim: SimVfs,
    fail_remove: bool,
    fail_every_sync: bool,
    fail_create: bool,
    remove_then_fail: bool,
    fail_exists: bool,
    manifest_created: AtomicBool,
    failed_syncs: AtomicU64,
}

impl FailingDest {
    fn new(sim: &SimVfs, fail_remove: bool, fail_every_sync: bool) -> Self {
        Self {
            sim: sim.clone(),
            fail_remove,
            fail_every_sync,
            fail_create: false,
            remove_then_fail: false,
            fail_exists: false,
            manifest_created: AtomicBool::new(false),
            failed_syncs: AtomicU64::new(0),
        }
    }
}

fn injected(op: &'static str, name: &str) -> Error {
    Error::Io {
        op,
        file: name.to_owned(),
        message: "injected".to_owned(),
    }
}

impl Vfs for FailingDest {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        if name.starts_with("MANIFEST-") {
            self.manifest_created.store(true, SeqCst);
            if self.fail_create {
                return Err(injected("create", name));
            }
        }
        self.sim.create(name)
    }
    fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
        self.sim.open(name)
    }
    fn list(&self) -> rizzdb_core::Result<Vec<String>> {
        self.sim.list()
    }
    fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
        self.sim.rename(from, to)
    }
    fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
        if self.fail_remove && name.starts_with("MANIFEST-") {
            return Err(injected("remove", name));
        }
        if self.remove_then_fail && name.starts_with("MANIFEST-") {
            self.sim.remove(name)?;
            return Err(injected("remove", name));
        }
        self.sim.remove(name)
    }
    fn sync_dir(&self) -> rizzdb_core::Result<()> {
        if self.manifest_created.load(SeqCst)
            && (self.fail_every_sync || self.failed_syncs.load(SeqCst) == 0)
        {
            self.failed_syncs.fetch_add(1, SeqCst);
            return Err(injected("sync_dir", ""));
        }
        self.sim.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.sim.random_u64()
    }
    fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
        self.sim.lock()
    }
    fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
        if self.fail_exists && self.manifest_created.load(SeqCst) {
            return Err(injected("exists", name));
        }
        self.sim.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn rizzdb_log::Vfs,
        to: &str,
    ) -> rizzdb_core::Result<u64> {
        self.sim.export(name, len, dest, to)
    }
}

/// Whether `vfs` holds a valid manifest.
fn holds_manifest(vfs: &SimVfs) -> bool {
    rizzdb_log::checkpoint::newest_valid_manifest(vfs, &vfs.list().unwrap())
        .unwrap()
        .is_some()
}

/// The manifest's `sync_dir` fails and so does its removal in the cleanup.
/// The cleanup then removes nothing else: the destination still holds the manifest, and it
/// opens to the source's state (a complete backup left behind).
#[test]
fn a_backup_whose_manifest_cannot_be_removed_leaves_its_files() {
    let (_vfs, e, t) = quiet(24, 120);
    let sim = SimVfs::new(25);
    let dest = FailingDest::new(&sim, true, false);
    assert!(e.backup(Arc::new(dest), BackupOptions::default()).is_err());
    assert!(holds_manifest(&sim), "the manifest stays");
    let restored = Engine::open(shared(&sim), config()).unwrap();
    assert_eq!(restored.visible_ts(), e.visible_ts());
    assert_eq!(keys(&restored, t).len(), 120);
}

/// The manifest is removed but every `sync_dir` from the manifest's on fails,
/// then a crash: whichever directory operations survive, a destination that holds a manifest
/// opens to the source's state (200 seeds).
#[test]
fn a_backup_cleanup_whose_barrier_fails_never_leaves_a_manifest_without_its_files() {
    let (_vfs, e, t) = quiet(26, 120);
    let sim = SimVfs::new(27);
    let dest = FailingDest::new(&sim, false, true);
    assert!(e.backup(Arc::new(dest), BackupOptions::default()).is_err());
    let mut with_manifest = 0;
    for seed in 0..200 {
        let crashed = sim.crash(seed);
        if !holds_manifest(&crashed) {
            continue;
        }
        with_manifest += 1;
        let restored = Engine::open(shared(&crashed), config())
            .unwrap_or_else(|err| panic!("seed {seed}: a manifest without its files: {err:?}"));
        assert_eq!(restored.visible_ts(), e.visible_ts(), "seed {seed}");
        assert_eq!(keys(&restored, t).len(), 120, "seed {seed}");
    }
    assert!(with_manifest > 0, "some crash keeps the manifest");
}

/// Batch A review, finding 3: the manifest's `create` fails, so no manifest can exist; a
/// failing `sync_dir` (`fail_every_sync`) or `exists` (`fail_exists`) in the cleanup must not
/// keep the data files: the destination ends empty, and holds no manifest after any crash.
#[test]
fn a_backup_whose_manifest_was_never_created_removes_its_files() {
    let (_vfs, e, _t) = quiet(28, 120);
    for (fail_every_sync, fail_exists) in [(true, false), (false, true), (true, true)] {
        let sim = SimVfs::new(29);
        let dest = FailingDest {
            fail_create: true,
            fail_exists,
            ..FailingDest::new(&sim, false, fail_every_sync)
        };
        assert!(e.backup(Arc::new(dest), BackupOptions::default()).is_err());
        let left = sim.list().unwrap();
        assert!(
            left.iter().all(|n| n == rizzdb_log::LOCK_FILE),
            "sync {fail_every_sync}, exists {fail_exists}: left {left:?}"
        );
        for seed in 0..50 {
            assert!(!holds_manifest(&sim.crash(seed)), "seed {seed}");
        }
    }
}

/// Batch A review, finding 3: the manifest's `remove` takes effect and then reports an error;
/// the manifest is gone (`exists` says so) and the barrier's `sync_dir` succeeds, so the cleanup
/// removes the data files too.
#[test]
fn a_manifest_removal_that_took_effect_counts_as_removed() {
    let (_vfs, e, _t) = quiet(30, 120);
    let sim = SimVfs::new(31);
    let dest = FailingDest {
        remove_then_fail: true,
        ..FailingDest::new(&sim, false, false)
    };
    assert!(e.backup(Arc::new(dest), BackupOptions::default()).is_err());
    let left = sim.list().unwrap();
    assert!(
        left.iter().all(|n| n == rizzdb_log::LOCK_FILE),
        "left {left:?}"
    );
}

/// A destination with any file, one holding a database (open or not), and the source's own
/// directory are refused; nothing in them changes.
#[test]
fn backup_refuses_nonempty_dest() {
    let (vfs, e, _) = quiet(21, 60);
    let stray = SimVfs::new(22);
    let mut f = stray.create("notes.txt").unwrap();
    f.append(b"keep").unwrap();
    drop(f);
    assert!(matches!(
        e.backup(shared(&stray), BackupOptions::default()),
        Err(Error::DatabaseExists)
    ));
    assert_eq!(stray.list().unwrap(), vec!["notes.txt".to_owned()]);
    let other = SimVfs::new(23);
    let open = Engine::create(shared(&other), config()).unwrap();
    assert!(matches!(
        e.backup(shared(&other), BackupOptions::default()),
        Err(Error::DatabaseLocked { .. })
    ));
    drop(open);
    assert!(matches!(
        e.backup(shared(&other), BackupOptions::default()),
        Err(Error::DatabaseExists)
    ));
    assert!(matches!(
        e.backup(shared(&vfs), BackupOptions::default()),
        Err(Error::DatabaseLocked { .. })
    ));
}

/// A backup taken while an ordered index is still being built (no executor steps it): the
/// restore resumes the build, and the ready index answers as the rows do.
#[test]
fn backup_during_index_build() {
    let (_vfs, e, t) = quiet(24, 150);
    let (ordered, _) = e
        .create_ordered_index("by_v", t, vec![ColumnId::new(2)], false)
        .unwrap();
    assert!(e.index_build_state(ordered).is_some(), "building");
    let dest = SimVfs::new(25);
    let report = e.backup(shared(&dest), BackupOptions::default()).unwrap();
    let restored = Engine::open(shared(&dest), config()).unwrap();
    assert_eq!(restored.visible_ts(), report.backup_ts);
    restored
        .wait_index_ready(ordered, Duration::from_secs(60))
        .unwrap();
    let now = restored.begin_read_only();
    let mut want: Vec<(Vec<Value>, RowId)> = now
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(id, r)| (vec![r.values()[2].clone()], id))
        .collect();
    want.sort();
    assert_eq!(
        now.index_entries(ordered, &KeyRange::all(), None).unwrap(),
        want
    );
}

/// DDL between the hold and the seal (a table created and written, an index dropped, a column
/// added): the held manifest predates it, the WAL up to `T` carries it, and the restore has
/// the catalog and rows of the source at `T`. (Tables cannot be dropped; an index drop is the
/// drop.)
#[test]
fn backup_after_ddl() {
    let (_vfs, e, t) = quiet(26, 80);
    let (bitmap, _) = e.create_index("by_g", t, ColumnId::new(1)).unwrap();
    let late: Arc<std::sync::Mutex<Option<TableId>>> = Arc::default();
    {
        let late = late.clone();
        e.set_backup_hook(Some(Arc::new(
            move |e: &EngineInner, point: &BackupPoint| {
                if *point == BackupPoint::Held {
                    let (n, _) = e.create_table(table("late")).unwrap();
                    insert(e, n, 0..5);
                    e.drop_index(bitmap).unwrap();
                    let column = ColumnDef {
                        name: "extra".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    };
                    e.add_column(t, column, Value::Int64(9)).unwrap();
                    *late.lock().unwrap() = Some(n);
                }
            },
        )));
    }
    let dest = SimVfs::new(27);
    let report = e.backup(shared(&dest), BackupOptions::default()).unwrap();
    e.set_backup_hook(None);
    let n = late.lock().unwrap().unwrap();
    let at_t = e.read_at(report.backup_ts).unwrap();
    let restored = Engine::open(shared(&dest), config()).unwrap();
    assert_eq!(restored.visible_ts(), report.backup_ts);
    let now = restored.begin_read_only();
    for table in [t, n] {
        assert_eq!(
            now.table_def(table).unwrap(),
            at_t.table_def(table).unwrap()
        );
        assert_eq!(now.scan(table).unwrap(), at_t.scan(table).unwrap());
    }
    assert_eq!(now.scan(n).unwrap().len(), 5);
    assert!(
        now.index_lookup(bitmap, &Value::Int64(1)).is_err(),
        "the dropped index"
    );
    drop(at_t);
}

/// A `bulk_load` onto an empty unindexed column-primary table that starts while an online
/// backup holds an older manifest (`BackupPoint::Held`) must fall back to WAL-logged commits so
/// the backup never straddles a WAL-less checkpoint (ADR-0040, ADR-0051).
#[test]
fn backup_with_bulk_load_between_hold_and_seal() {
    let mut cfg = config();
    cfg.column_primary_tables.push("bulk_col".to_owned());
    let vfs = SimVfs::new(28);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (bulk_col, _) = e.create_table(table("bulk_col")).unwrap();
    insert(&e, t, 0..20);
    e.checkpoint().unwrap();

    e.set_backup_hook(Some(Arc::new(
        move |e: &EngineInner, point: &BackupPoint| {
            if *point == BackupPoint::Held {
                let loaded = e.bulk_load(bulk_col, (0..200).map(|k| row(k, 1))).unwrap();
                assert_eq!(loaded, 200);
                insert(e, t, 20..25);
            }
        },
    )));
    let dest = SimVfs::new(29);
    let report = e.backup(shared(&dest), BackupOptions::default()).unwrap();
    e.set_backup_hook(None);

    let at_t = e.read_at(report.backup_ts).unwrap();
    let restored = Engine::open(shared(&dest), cfg).unwrap();
    assert_eq!(restored.visible_ts(), report.backup_ts);
    let now = restored.begin_read_only();
    for tbl in [t, bulk_col] {
        assert_eq!(now.scan(tbl).unwrap(), at_t.scan(tbl).unwrap());
    }
    assert_eq!(now.scan(bulk_col).unwrap().len(), 200);
    assert_eq!(now.scan(t).unwrap().len(), 25);
    drop(at_t);
}

/// Concurrent `Engine::backup` and `Engine::bulk_load` threads always yield a consistent,
/// recoverable backup matching the source snapshot at `report.backup_ts` (ADR-0040, ADR-0051).
#[test]
fn backup_concurrent_with_bulk_load_recovers_exact_snapshot() {
    let mut cfg = config();
    for i in 0..8 {
        cfg.column_primary_tables.push(format!("bulk_{i}"));
    }
    let vfs = SimVfs::new(30);
    let e = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
    let (base, _) = e.create_table(table("base")).unwrap();
    insert(&e, base, 0..10);

    for i in 0..8u64 {
        let (bulk_tbl, _) = e.create_table(table(&format!("bulk_{i}"))).unwrap();
        let pin = e.begin_read_only(); // keeps `read_at(report.backup_ts)` above the horizon
        let dest = SimVfs::new(100 + i);
        let e_bulk = Arc::clone(&e);
        let h = std::thread::spawn(move || {
            match e_bulk.bulk_load(bulk_tbl, (0..1_000).map(|k| row(k, i))) {
                Ok(n) => assert_eq!(n, 1_000),
                Err(Error::WriteConflict { .. }) => {}
                Err(other) => panic!("unexpected bulk_load error: {other:?}"),
            }
        });
        let report = e.backup(shared(&dest), BackupOptions::default()).unwrap();
        h.join().unwrap();

        let at_t = e.read_at(report.backup_ts).unwrap();
        let restored = Engine::open(shared(&dest), cfg.clone()).unwrap();
        assert_eq!(restored.visible_ts(), report.backup_ts);
        let now = restored.begin_read_only();
        for tbl in [base, bulk_tbl] {
            assert_eq!(
                now.scan(tbl).unwrap(),
                at_t.scan(tbl).unwrap(),
                "round {i} table {tbl}"
            );
        }
        drop((at_t, pin));
    }
}

/// Online backup verifies header, frame lengths, CRCs, and zero tails of sealed WAL segments
/// before exporting (rejecting corrupt payloads and corrupt zeroed frame lengths with
/// `WalCorrupted`), and writes an empty WAL tail segment when backing up a brand-new database.
#[test]
fn backup_verifies_sealed_wal_crcs_and_writes_empty_tail_segment() {
    // 1. Fresh empty database backup writes a valid empty WAL tail segment and restores cleanly.
    let empty_vfs = SimVfs::new(0xB001);
    let empty_e = Engine::create(shared(&empty_vfs), config()).unwrap();
    let empty_dest = SimVfs::new(0xB002);
    let empty_report = empty_e
        .backup(shared(&empty_dest), BackupOptions::default())
        .unwrap();
    assert_eq!(empty_report.wal_segments, 1);
    let restored_empty = Engine::open(shared(&empty_dest), config()).unwrap();
    assert_eq!(restored_empty.visible_ts(), rizzdb_core::Timestamp::ZERO);

    // 2. Corrupting either a frame payload byte (CRC mismatch) or a frame length word (zeroed
    // before remaining frames) in a sealed WAL segment causes `backup` to return `WalCorrupted`.
    for corrupt_len_to_zero in [false, true] {
        let vfs = SimVfs::new(0xB010 + u64::from(corrupt_len_to_zero));
        let mut cfg = config();
        cfg.durable.segment_size = 512;
        let e = Engine::create(shared(&vfs), cfg).unwrap();
        let (t, _) = e.create_table(table("b")).unwrap();
        insert(&e, t, 0..30);
        let segs = rizzdb_log::wal::list_segments(&vfs).unwrap();
        assert!(segs.len() >= 2, "expected sealed segment plus active tail");
        let sealed = &segs[0].1;
        // Header is 28 bytes; frame header is 16 bytes (`len` at 28..32, payload from 44..).
        if corrupt_len_to_zero {
            let cur = vfs.durable_content(sealed).unwrap();
            for (idx, &byte) in cur[28..32].iter().enumerate() {
                let off = 28 + idx;
                for bit in 0..8u8 {
                    if (byte & (1u8 << bit)) != 0 {
                        assert!(vfs.corrupt_synced_bit(sealed, off, bit));
                    }
                }
            }
        } else {
            assert!(vfs.corrupt_synced_bit(sealed, 46, 0));
        }

        let dest = SimVfs::new(0xB020 + u64::from(corrupt_len_to_zero));
        let err = e
            .backup(shared(&dest), BackupOptions::default())
            .unwrap_err();
        assert!(
            matches!(err, Error::WalCorrupted { .. }),
            "corrupt_len_to_zero={corrupt_len_to_zero}: expected WalCorrupted, got {err:?}"
        );
    }
}
