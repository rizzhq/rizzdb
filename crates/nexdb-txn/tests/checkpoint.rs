//! Phase 10 item 6b: checkpoints from a maintenance pin (exit criterion 6). Content equality
//! (Phase 13a: decoding the manifest's component files gives the validated state; it replaced
//! byte equality with the P0 encoding), commits interleaved with a checkpoint's chunk reads
//! and file operations (with a crash at every operation of that interleaving), the commit
//! section's share of a checkpoint, and the shadow validator.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

mod common;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, Result, Row, RowId, TableDefInput, TableId,
    Timestamp, Value,
};
use nexdb_log::checkpoint::{manifest_name, newest_valid_manifest, parse_manifest_name};
use nexdb_log::files::file_name;
use nexdb_log::manifest::AnyManifest;
use nexdb_log::manifest::RepKey;
use nexdb_log::testing::manifest_state;
use nexdb_log::wal::segment_name;
use nexdb_log::{DurableConfig, DurableState, SimVfs, Vfs, VfsFile};
use nexdb_model::seed::for_each_seed;
use nexdb_txn::testing::{ShadowValidator, check_derived_files, check_derived_files_with};
use nexdb_txn::{Engine, EngineConfig, EngineInner, LockClass, RowStorage, TestHooks};

/// The full-state checkpoint's tests (13a: table files, chunked reads, content equality)
/// pin the reference authority (Phase 13b item 7); the LSM checkpoint is tested in
/// `lsm.rs`, `lsm_storage.rs` and the crash loop.
fn reference() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Reference,
        ..Default::default()
    }
}

/// The interleaving scenario's storage: the reference, or LSM tables with memtables small
/// enough that the interleaved checkpoint flushes them (agent code review of 13b item 7).
/// The scenario's commits run on the checkpointing thread inside its file operations (some
/// under the manifest or `flush` mutex), so they must never stall and help: `max_frozen` and
/// `l0_stop` are out of reach (frozen memtables wait for the checkpoint's flushes).
fn storage_config(storage: RowStorage) -> EngineConfig {
    match storage {
        RowStorage::Reference => reference(),
        RowStorage::Lsm | RowStorage::Column => {
            let mut cfg = EngineConfig {
                row_storage: storage,
                lsm: nexdb_txn::LsmConfig {
                    memtable_bytes: Some(1 << 10),
                    l0_trigger: 2,
                    l0_stop: 1_000,
                    max_frozen: 1_000,
                    ..nexdb_txn::LsmConfig::standard()
                },
                ..Default::default()
            };
            if storage == RowStorage::Column {
                common::small_column_blocks(&mut cfg);
            }
            cfg
        }
    }
}
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

fn table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

/// The state the newest manifest's component files hold (content equality, Phase 13a); its
/// `checkpoint_ts` must be `ts`.
fn checkpoint_state(vfs: &SimVfs, ts: Timestamp) -> DurableState {
    let (m, state) = manifest_state(&(Arc::new(vfs.clone()) as Arc<dyn Vfs>)).unwrap();
    assert_eq!(
        m.checkpoint_ts, ts,
        "manifest at the checkpoint's visible_ts"
    );
    state
}

/// Every table's rows in the engine equal the state's (contents and commit timestamps).
fn assert_rows_equal(engine: &Engine, state: &DurableState) {
    for (id, t) in &state.tables {
        let rows: BTreeMap<RowId, (Timestamp, Row)> = engine
            .latest_versions(*id)
            .unwrap()
            .into_iter()
            .map(|(rid, ts, row)| (rid, (ts, row)))
            .collect();
        assert_eq!(rows, t.rows, "table {id}");
    }
}

/// One random write transaction on a random table: inserts, updates and deletes.
fn random_txn(engine: &Engine, rng: &mut ChaCha8Rng, tables: u32, next_key: &mut i64) {
    let t = TableId::new(rng.random_range(0..tables));
    let mut tx = engine.begin();
    for _ in 0..rng.random_range(1..=4) {
        let key = rng.random_range(0..(*next_key).max(1));
        let result = match rng.random_range(0..10) {
            0..=3 => {
                *next_key += 1;
                tx.insert(t, row(*next_key, rng.random_range(0..100)))
                    .map(|_| ())
            }
            4..=7 => match tx.get_by_pk(t, &[Value::Int64(key)]).unwrap() {
                Some((rid, _)) => tx.update(t, rid, row(key, rng.random_range(0..100))),
                None => Ok(()),
            },
            _ => match tx.get_by_pk(t, &[Value::Int64(key)]).unwrap() {
                Some((rid, _)) => tx.delete(t, rid),
                None => Ok(()),
            },
        };
        result.unwrap();
    }
    tx.commit().unwrap();
}

/// Exit criterion 6: on random histories (DDL, updates, deletes, GC with pins, reopen after a
/// crash), every checkpoint file equals the P0 encoding of the state the shadow validator
/// built from the commit stream at the checkpoint's timestamp, for every chunk size; after
/// recovery the engine holds exactly that state.
#[test]
fn checkpoint_files_equal_the_validated_state() {
    let totals = Mutex::new(Checked::default());
    for_each_seed(16, |seed| {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let config = EngineConfig {
            durable: DurableConfig {
                segment_size: 2_048,
                phase_probe: None,
                ..DurableConfig::default()
            },
            test: TestHooks {
                work_batch: rng.random_range(1..=5),
                ..reference().test
            },
            ..reference()
        };
        let mut vfs = SimVfs::new(seed);
        let mut engine = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
        let mut validator = ShadowValidator::attach_with_history(&engine).unwrap();
        engine.create_table(table("t0")).unwrap();
        let mut tables = 1;
        let mut next_key = 0;
        let (mut second, mut index, mut checkpoints, mut reopens) = (false, false, 0, 0);
        let mut derived = Checked::default();
        // Validators of earlier opens: since Phase 14 item 6 a reopen loads the
        // representations and keeps their entries, so a kept or raised file may have been
        // written before the current open (its state is in an earlier validator's history).
        let mut earlier: Vec<ShadowValidator> = Vec::new();
        for _ in 0..300 {
            match rng.random_range(0..100) {
                0..=59 => random_txn(&engine, &mut rng, tables, &mut next_key),
                60..=62 if tables < 3 => {
                    engine.create_table(table(&format!("t{tables}"))).unwrap();
                    tables += 1;
                }
                // Phase 25b: a second index (on the key) in place of the projection.
                63 if !second => {
                    engine
                        .create_index("j", TableId::ZERO, ColumnId::ZERO)
                        .unwrap();
                    second = true;
                }
                64 if !index => {
                    engine
                        .create_index("i", TableId::ZERO, ColumnId::new(1))
                        .unwrap();
                    index = true;
                }
                65..=74 => {
                    // GC while an older read-only snapshot is pinned, commits after it.
                    let pin = engine.begin_read_only();
                    random_txn(&engine, &mut rng, tables, &mut next_key);
                    engine.gc();
                    if rng.random_bool(0.5) {
                        engine.checkpoint().unwrap();
                        validator.drain();
                        derived.check(&vfs, &config, &validator, &earlier);
                        assert_eq!(engine.checkpoint_stats().derived_mismatches, 0);
                    }
                    drop(pin);
                    engine.gc();
                }
                75..=89 => {
                    // Maintenance (no executor) attaches the representations, so checkpoints
                    // write, raise and keep their files (Phase 14 content equality).
                    for _ in 0..rng.random_range(0..4) {
                        engine.maintain();
                    }
                    if rng.random_bool(0.3) {
                        engine.checkpoint_flushing().unwrap();
                    } else {
                        engine.checkpoint().unwrap();
                    }
                    validator.drain();
                    let ts = engine.visible_ts();
                    assert_eq!(validator.state().visible_ts, ts);
                    assert_eq!(
                        &checkpoint_state(&vfs, ts),
                        validator.state(),
                        "checkpoint at {ts}"
                    );
                    derived.check(&vfs, &config, &validator, &earlier);
                    assert_eq!(engine.checkpoint_stats().derived_mismatches, 0);
                    checkpoints += 1;
                }
                90..=93 => {
                    validator.drain();
                    let state = validator.state().clone();
                    earlier.push(validator);
                    drop(engine);
                    vfs = vfs.crash(rng.random());
                    engine = Engine::open(Arc::new(vfs.clone()), config.clone()).unwrap();
                    assert_rows_equal(&engine, &state);
                    validator = ShadowValidator::attach_with_history(&engine).unwrap();
                    assert_eq!(validator.state(), &state, "recovered state");
                    reopens += 1;
                }
                _ => {}
            }
        }
        assert!(checkpoints > 0 && reopens > 0);
        totals.lock().unwrap().add(&derived);
    });
    let totals = totals.lock().unwrap();
    eprintln!("derived files checked: {totals:?}");
    assert!(
        totals.indexes > 20 && totals.raised > 0,
        "content equality is not vacuous: {totals:?}"
    );
}

/// Phase 14 content equality over a run: index files checked, and entries whose file was
/// written before their `replay_from` (raised or kept).
#[derive(Debug, Default)]
struct Checked {
    indexes: usize,
    raised: usize,
}

impl Checked {
    /// Checks every persisted derived file of the newest manifest against the validator's
    /// state at the file's `written_at` (exit criterion 2).
    fn check(
        &mut self,
        vfs: &SimVfs,
        config: &EngineConfig,
        validator: &ShadowValidator,
        earlier: &[ShadowValidator],
    ) {
        let vfs: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let rows_at = |ts| {
            validator
                .state_at(ts)
                .or_else(|| earlier.iter().rev().find_map(|v| v.state_at(ts)))
        };
        let mutated_in = |t, id, after, upto| {
            std::iter::once(validator)
                .chain(earlier.iter().rev())
                .find_map(|v| v.mutated_in(t, id, after, upto).filter(|m| *m))
                .or_else(|| validator.mutated_in(t, id, after, upto))
        };
        let _ = config;
        let checked = check_derived_files_with(&vfs, &rows_at, &mutated_in).unwrap();
        let m = nexdb_log::testing::manifest_state(&vfs).unwrap().0;
        for (key, written_at, _) in checked {
            let RepKey::Index(_) = key;
            self.indexes += 1;
            if m.derived[&key].replay_from() > Some(written_at) {
                self.raised += 1;
            }
        }
    }

    fn add(&mut self, other: &Checked) {
        self.indexes += other.indexes;
        self.raised += other.raised;
    }
}

/// Exit criterion 6: commits interleave between the chunks of a checkpoint (`work_batch = 3`),
/// each followed by a GC pass (only the checkpoint's maintenance pin keeps the versions at its
/// `visible_ts`), and one of them creates a table (the captured header must not contain it);
/// the file still equals the state at its `visible_ts`, and recovery after it equals the state
/// with every interleaved commit. Dropping the pin before the chunk reads makes this test fail
/// (checked by hand; review of items 6b–10, finding 1).
#[test]
fn commits_between_checkpoint_chunks() {
    let vfs = SimVfs::new(3);
    let config = EngineConfig {
        test: TestHooks {
            work_batch: 3,
            ..reference().test
        },
        ..reference()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
    let mut validator = ShadowValidator::attach(&engine).unwrap();
    let (t, _) = engine.create_table(table("kv")).unwrap();
    let mut tx = engine.begin();
    let ids: Vec<RowId> = (0..20)
        .map(|k| tx.insert(t, row(k, k % 3)).unwrap())
        .collect();
    tx.commit().unwrap();
    // Phase 14: two attached indexes, written by the checkpoint from the roots it
    // captured while the hook commits, collects garbage and runs their maintenance before each
    // file write (so the files are read outside the commit section: a commit from the hook
    // would deadlock otherwise).
    engine.create_index("p", t, ColumnId::ZERO).unwrap();
    engine.create_index("i", t, ColumnId::new(1)).unwrap();
    let wait = std::time::Duration::from_secs(10);
    assert!(engine.wait_for_index(IndexId::ZERO, engine.visible_ts(), wait));
    assert!(engine.wait_for_index(IndexId::new(1), engine.visible_ts(), wait));
    validator.drain();
    let before = validator.state().clone();
    let ts0 = engine.visible_ts();
    let n = Arc::new(AtomicUsize::new(0));
    let counter = n.clone();
    engine.set_checkpoint_hook(Some(Arc::new(move |e: &EngineInner| {
        let i = counter.fetch_add(1, Ordering::Relaxed);
        let mut tx = e.begin();
        // Rows ahead of and behind the chunk cursor change; a new row lands after it.
        let k = (i * 7 % 12) as i64; // rows 12.. are deleted from 19 down
        tx.update(t, ids[k as usize], row(k, i as i64 + 1)).unwrap();
        tx.insert(t, row(100 + i as i64, 0)).unwrap();
        if i % 3 == 2 {
            let gone = 19 - (i / 3) as i64;
            let (rid, _) = tx.get_by_pk(t, &[Value::Int64(gone)]).unwrap().unwrap();
            tx.delete(t, rid).unwrap();
        }
        tx.commit().unwrap();
        if i == 1 {
            // A table created after the header was captured is not in the checkpoint.
            e.create_table(table("late")).unwrap();
        }
        // Without the checkpoint's pin this GC would prune the versions visible at `ts0`.
        e.gc();
        e.maintain();
    })));
    engine.checkpoint().unwrap();
    engine.set_checkpoint_hook(None);
    assert!(
        n.load(Ordering::Relaxed) >= 9,
        "one commit per chunk and file"
    );
    assert!(engine.visible_ts() > ts0);
    assert_eq!(
        checkpoint_state(&vfs, ts0),
        before,
        "the state at the checkpoint's visible_ts"
    );
    // Content equality (Phase 14 exit criterion 2): both files hold the state at `ts0`.
    let rows = |ts: Timestamp| {
        (ts == ts0).then(|| {
            before
                .tables
                .iter()
                .map(|(id, t)| (*id, t.rows.clone()))
                .collect()
        })
    };
    let checked = check_derived_files(&(Arc::new(vfs.clone()) as Arc<dyn Vfs>), &rows).unwrap();
    assert_eq!(engine.checkpoint_stats().derived_mismatches, 0);
    assert_eq!(
        checked
            .iter()
            .map(|(k, at, _)| (*k, *at))
            .collect::<Vec<_>>(),
        [
            (RepKey::Index(IndexId::ZERO), ts0),
            (RepKey::Index(IndexId::new(1)), ts0)
        ],
        "both written at the checkpoint"
    );
    validator.drain();
    let after = validator.state().clone();
    drop(validator);
    drop(engine);
    let engine = Engine::open(Arc::new(vfs.crash(1)), config).unwrap();
    assert_rows_equal(&engine, &after);
    assert_eq!(ShadowValidator::attach(&engine).unwrap().state(), &after);
}

/// The commit section's share of a checkpoint is the header (no row work); the rows are read
/// in authority holds of at most `work_batch` row chains.
#[test]
fn checkpoint_rows_are_read_outside_the_commit_section() {
    let engine = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            lock_stats: true,
            test: TestHooks {
                work_batch: 7,
                ..reference().test
            },
            ..reference()
        },
    )
    .unwrap();
    let (t, _) = engine.create_table(table("kv")).unwrap();
    let mut tx = engine.begin();
    for k in 0..100 {
        tx.insert(t, row(k, k)).unwrap();
    }
    tx.commit().unwrap();
    engine.checkpoint().unwrap();
    let stats: BTreeMap<LockClass, _> = engine.lock_stats().into_iter().collect();
    assert_eq!(stats[&LockClass::Commit].max_work, 0);
    assert_eq!(stats[&LockClass::Authority].max_work, 7, "full chunks of 7");
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

/// Review finding 1: a commit that breaks a row-level rule (here a duplicate key, committed
/// through a test hook that skips the uniqueness check) makes the shadow validator panic
/// naming the record, and recovery of such a WAL fails hard with `WalCorrupted` naming the
/// commit timestamp, record kind, table, `RowId` and key.
#[test]
fn shadow_validator_and_recovery_name_a_broken_commit() {
    let vfs = SimVfs::new(1);
    let config = EngineConfig {
        test: TestHooks {
            break_uniqueness: true,
            ..reference().test
        },
        ..reference()
    };
    let engine = Engine::create(Arc::new(vfs.clone()), config).unwrap();
    let mut validator = ShadowValidator::attach(&engine).unwrap();
    let (t, _) = engine.create_table(table("kv")).unwrap();
    for v in 0..2 {
        let mut tx = engine.begin();
        tx.insert(t, row(1, v)).unwrap();
        tx.commit().unwrap();
    }
    let panic = catch_unwind(AssertUnwindSafe(|| validator.drain())).unwrap_err();
    let message = panic_message(&*panic);
    eprintln!("{message}");
    assert!(
        message.contains("shadow validator: commit record at commit_ts 3"),
        "{message}"
    );
    assert!(message.contains("duplicate"), "{message}");
    drop(validator);
    drop(engine);
    match Engine::open(Arc::new(vfs.crash(1)), reference()) {
        Err(Error::WalCorrupted { reason, .. }) => {
            eprintln!("{reason}");
            for part in [
                "commit record at commit_ts 3",
                "table 0 \"kv\"",
                "RowId(",
                "key",
            ] {
                assert!(reason.contains(part), "{part:?} in {reason}");
            }
        }
        other => panic!("expected WalCorrupted, got {other:?}"),
    }
}

// ---- Checkpoint/WAL interleaving with a crash at every operation ----

type Hook = Arc<dyn Fn() + Send + Sync>;

/// What a [`HookVfs`] and its files share.
#[derive(Default)]
struct Shared {
    hook: Mutex<Option<Hook>>,
    armed: AtomicBool,
    busy: AtomicBool,
}

impl Shared {
    /// Runs the hook if armed and not already running (its own commits do I/O too), on
    /// another thread and waits for it: the operation it interrupts may hold the manifest
    /// mutex, which a committing thread never holds (Phase 13a lock order; ADR 0011: a real
    /// thread in a test).
    #[allow(clippy::disallowed_methods)]
    fn fire(&self) {
        if !self.armed.load(Ordering::Acquire) || self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let hook = self.hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            std::thread::scope(|scope| {
                if let Err(panic) = scope.spawn(|| hook()).join() {
                    std::panic::resume_unwind(panic);
                }
            });
        }
        self.busy.store(false, Ordering::Release);
    }
}

/// A `Vfs` that runs a hook before each operation while armed, so commits land between a
/// checkpoint's file operations and inside its cleanup (deterministic interleaving hook).
struct HookVfs {
    inner: SimVfs,
    shared: Arc<Shared>,
}

struct HookFile {
    inner: Box<dyn VfsFile>,
    shared: Arc<Shared>,
}

impl Vfs for HookVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.shared.fire();
        let inner = self.inner.create(name)?;
        Ok(Box::new(HookFile {
            inner,
            shared: self.shared.clone(),
        }))
    }
    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.shared.fire();
        let inner = self.inner.open(name)?;
        Ok(Box::new(HookFile {
            inner,
            shared: self.shared.clone(),
        }))
    }
    fn list(&self) -> Result<Vec<String>> {
        self.shared.fire();
        self.inner.list()
    }
    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.shared.fire();
        self.inner.rename(from, to)
    }
    fn remove(&self, name: &str) -> Result<()> {
        self.shared.fire();
        self.inner.remove(name)
    }
    fn sync_dir(&self) -> Result<()> {
        self.shared.fire();
        self.inner.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.inner.random_u64()
    }
    fn lock(&self) -> Result<Box<dyn nexdb_log::VfsLock>> {
        self.inner.lock()
    }
    fn exists(&self, name: &str) -> Result<bool> {
        self.inner.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn nexdb_log::Vfs,
        to: &str,
        mode: nexdb_log::ExportMode,
    ) -> nexdb_core::Result<nexdb_log::Exported> {
        self.inner.export(name, len, dest, to, mode)
    }
    fn local_dir(&self) -> Option<&std::path::Path> {
        self.inner.local_dir()
    }
}

impl VfsFile for HookFile {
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
        self.shared.fire();
        self.inner.append(data)
    }
    fn sync(&mut self) -> Result<()> {
        self.shared.fire();
        self.inner.sync()
    }
    fn sync_data(&mut self) -> Result<()> {
        self.shared.fire();
        self.inner.sync_data()
    }
    fn sync_handle(&self) -> Result<Box<dyn nexdb_log::SyncHandle>> {
        Ok(Box::new(HookSync {
            inner: self.inner.sync_handle()?,
            shared: self.shared.clone(),
        }))
    }
}

/// A sync handle that fires the hook like its file's own `sync_data`.
struct HookSync {
    inner: Box<dyn nexdb_log::SyncHandle>,
    shared: Arc<Shared>,
}

impl nexdb_log::SyncHandle for HookSync {
    fn sync_data(&self) -> Result<()> {
        self.shared.fire();
        self.inner.sync_data()
    }
}

const KEYS: i64 = 12;

/// Commits acknowledged during the interleaved phase, and one with an unknown outcome.
#[derive(Default)]
struct Log {
    acknowledged: Vec<(Timestamp, i64, i64)>,
    in_flight: Option<(Timestamp, i64, i64)>,
    stopped: bool,
}

/// Commits a single-row update (`key = commits so far % KEYS`, value = its commit timestamp)
/// unless an earlier commit failed. Only the halt of `sim` fails a read or a commit.
fn commit_one(engine: &EngineInner, t: TableId, log: &Mutex<Log>, sim: &SimVfs) {
    let mut log = log.lock().unwrap();
    if log.stopped {
        return;
    }
    let key = log.acknowledged.len() as i64 % KEYS;
    let ts = engine.visible_ts().next();
    let value = ts.get() as i64;
    let mut tx = engine.begin();
    // An LSM run read or write check after the halt fails with `Io`.
    let rid = match tx.get_by_pk(t, &[Value::Int64(key)]) {
        Ok(found) => found.unwrap().0,
        Err(Error::Io { .. }) if sim.halted() => {
            log.stopped = true;
            return;
        }
        Err(e) => panic!("read: {e:?}"),
    };
    match tx.update(t, rid, row(key, value)) {
        Ok(()) => {}
        Err(Error::Io { .. }) if sim.halted() => {
            log.stopped = true;
            return;
        }
        Err(e) => panic!("update: {e:?}"),
    }
    match tx.commit() {
        Ok(Some(done)) => {
            assert_eq!(done, ts);
            log.acknowledged.push((ts, key, value));
        }
        Err(Error::CommitOutcomeUnknown) => {
            log.in_flight = Some((ts, key, value));
            log.stopped = true;
        }
        Err(Error::Poisoned | Error::Io { .. }) if sim.halted() => log.stopped = true,
        // An LSM write stall whose help flushes failed after the halt.
        Err(Error::WriteStalled { .. }) if sim.halted() => log.stopped = true,
        other => panic!("commit: {other:?}"),
    }
}

/// The scenario: a loaded database with tiny WAL segments; then (from operation `halt`, if
/// given, every file operation fails) a checkpoint during which a commit runs before every
/// chunk read and every file operation (so rollovers land inside its cleanup), then three more
/// commits. Returns the file system, the contents and timestamp before the interleaved phase,
/// the log, and how many file operations the phase made.
fn interleaving(
    halt: Option<u64>,
    storage: RowStorage,
) -> (SimVfs, BTreeMap<i64, i64>, Timestamp, Log, u64) {
    let sim = SimVfs::new(5);
    let shared = Arc::new(Shared::default());
    let vfs = Arc::new(HookVfs {
        inner: sim.clone(),
        shared: shared.clone(),
    });
    let config = EngineConfig {
        durable: DurableConfig {
            segment_size: 256,
            phase_probe: None,
            ..DurableConfig::default()
        },
        test: TestHooks {
            work_batch: 2,
            ..storage_config(storage).test
        },
        ..storage_config(storage)
    };
    let engine = Arc::new(Engine::create(vfs, config).unwrap());
    // LSM content equality reads each table at its entry's replay point.
    let mut validator = storage
        .is_lsm()
        .then(|| ShadowValidator::attach_with_history(&engine).unwrap());
    let (t, _) = engine.create_table(table("kv")).unwrap();
    // Code review of item 5a: a second table, written by a first checkpoint and clean during
    // the interleaved one (carried forward at every crash point).
    let (idle, _) = engine.create_table(table("idle")).unwrap();
    // Phase 13a item 6 (test plan: 3 tables of which 1 idle, two representations): a third
    // table, dirty at the interleaved checkpoint but not written by the hook's commits.
    let (other, _) = engine.create_table(table("other")).unwrap();
    // Phase 25b: an index on the key in place of the projection.
    engine.create_index("p", t, ColumnId::ZERO).unwrap();
    engine.create_index("i", t, ColumnId::new(1)).unwrap();
    let mut tx = engine.begin();
    for k in 0..IDLE_KEYS {
        tx.insert(idle, row(k, k)).unwrap();
        tx.insert(other, row(k, 0)).unwrap();
    }
    tx.commit().unwrap();
    engine.checkpoint().unwrap();
    let mut model = BTreeMap::new();
    let mut tx = engine.begin();
    for k in 0..KEYS {
        tx.insert(t, row(k, 0)).unwrap();
        model.insert(k, 0);
    }
    for k in 0..IDLE_KEYS {
        let (rid, _) = tx.get_by_pk(other, &[Value::Int64(k)]).unwrap().unwrap();
        tx.update(other, rid, row(k, OTHER_VALUE)).unwrap();
    }
    tx.commit().unwrap();
    let before = engine.visible_ts();
    // The state the interleaved checkpoint must hold: its header is captured before the hook's
    // first commit, so at `before` (content equality, Phase 13a).
    let at_before = ShadowValidator::attach(&engine).unwrap().state().clone();

    let log = Arc::new(Mutex::new(Log::default()));
    let (weak, l, s) = (Arc::downgrade(&engine), log.clone(), sim.clone());
    let weak: Weak<Engine> = weak;
    *shared.hook.lock().unwrap() = Some(Arc::new(move || {
        if let Some(engine) = weak.upgrade() {
            commit_one(&engine, t, &l, &s);
            // GC does no I/O; only the checkpoint's pin keeps the versions it reads. (Recovery
            // cannot tell: a row the checkpoint lost is re-put by the replayed update; the
            // content comparisons above and in the crash loop can.)
            engine.gc();
        }
    }));
    // Chunk reads go through the same non-reentrant hook (a commit's own WAL operations must
    // not commit again).
    let s = shared.clone();
    engine.set_checkpoint_hook(Some(Arc::new(move |_: &EngineInner| s.fire())));
    // Phase 26: the interleaved checkpoint rolls (a new manifest file a crash may tear, the
    // torn-newer case); the LSM installs inside it append edits after the roll.
    engine.close_manifest_log();
    let ops0 = sim.ops();
    if let Some(n) = halt {
        sim.halt_after(n);
    }
    shared.armed.store(true, Ordering::Release);
    let checkpointed = engine.checkpoint();
    if halt.is_none() {
        // Without a crash the checkpoint must succeed (its chunk checks reject versions
        // newer than the header, which a GC past the pin would expose), and decoding the
        // manifest's files gives exactly the state at its `visible_ts`.
        checkpointed.unwrap();
        match validator.as_mut() {
            None => assert_eq!(
                checkpoint_state(&sim, before),
                at_before,
                "content equality"
            ),
            Some(v) => {
                v.drain();
                assert_eq!(lsm_durable_tables_equal(&sim, v), 3, "content equality");
                let s = engine.lsm_stats();
                eprintln!("{} flushes in the scenario", s.flushes);
                assert!(s.flushes >= 2, "the checkpoints flushed memtables: {s:?}");
            }
        }
    }
    shared.armed.store(false, Ordering::Release);
    engine.set_checkpoint_hook(None);
    for _ in 0..3 {
        commit_one(&engine, t, &log, &sim);
    }
    drop(validator);
    let ops = sim.ops() - ops0;
    *shared.hook.lock().unwrap() = None;
    drop(engine);
    let log = std::mem::take(&mut *log.lock().unwrap());
    (sim, model, before, log, ops)
}

/// Review finding 5: the WAL writer and the checkpointer run interleaved (commits between
/// every chunk read and every checkpoint file operation, rollovers inside cleanup), and a
/// crash at every operation index of that interleaving recovers every acknowledged commit and
/// nothing beyond the one in flight.
///
/// Phase 13a item 6 (exit criteria 3 and 7; three tables of which one idle, and two indexes,
/// one in place of the projection since Phase 25b): the re-persist's files decode to the recovered
/// state; when a manifest numbered above the chosen one survived the crash (torn or unsynced), the
/// first recovery deletes no orphan and keeps that manifest; the next recovery that writes a
/// manifest deletes the kept orphans and leaves exactly the referenced files, the current manifest
/// and the needed segment.
#[test]
fn crash_at_every_operation_of_a_checkpoint_wal_interleaving() {
    crash_at_every_operation_of_the_interleaving(RowStorage::Reference);
}

/// The same with LSM tables (agent code review of 13b item 7): the interleaved checkpoint also
/// flushes frozen memtables (commits between the flush's file operations, and stalls whose
/// help flushes); the durable content is checked per table at its entry's replay point.
#[test]
fn crash_at_every_operation_of_a_checkpoint_wal_interleaving_with_lsm() {
    crash_at_every_operation_of_the_interleaving(RowStorage::Lsm);
}

/// Phase 15 exit criterion 3: the checkpoint/WAL interleaving crashed at every operation with
/// column-primary tables.
#[test]
fn crash_at_every_operation_of_a_checkpoint_wal_interleaving_with_column_tables() {
    crash_at_every_operation_of_the_interleaving(RowStorage::Column);
}

/// The LSM tables of the newest durable manifest, each read from its runs alone at its
/// `replay_from`, equal the validator's state there. Returns how many were compared.
fn lsm_durable_tables_equal(sim: &SimVfs, validator: &ShadowValidator) -> usize {
    let shared: Arc<dyn Vfs> = Arc::new(sim.crash(0));
    let (m, _, tables) = nexdb_txn::testing::manifest_contents(&shared).unwrap();
    let mut compared = 0;
    for (t, (at, rows)) in &tables {
        let Some(expected) = validator.state_at(*at) else {
            continue; // below the validator's history
        };
        assert_eq!(
            rows,
            &expected.get(t).cloned().unwrap_or_default(),
            "manifest {}: table {t} at {at}",
            m.n
        );
        compared += 1;
    }
    compared
}

fn crash_at_every_operation_of_the_interleaving(storage: RowStorage) {
    let lsm = storage.is_lsm();
    let (_, _, _, log, total) = interleaving(None, storage);
    eprintln!(
        "{total} file operations, {} commits interleaved",
        log.acknowledged.len()
    );
    assert!(
        log.acknowledged.len() >= 15,
        "{} commits",
        log.acknowledged.len()
    );
    let (mut torn_newer, mut kept_orphans, mut repersist_compared) = (0, 0, 0);
    let mut in_flight_recovered = 0;
    for halt in 0..=total {
        let (sim, mut model, before, log, _) = interleaving(Some(halt), storage);
        let mut acknowledged = before;
        for (ts, k, v) in &log.acknowledged {
            assert_eq!(*ts, acknowledged.next());
            acknowledged = *ts;
            model.insert(*k, *v);
        }
        let crashed = sim.crash(halt);
        // A torn or unsynced manifest numbered above the one recovery chooses.
        let names = crashed.list().unwrap();
        let chosen = match newest_valid_manifest(&crashed, &names).unwrap().unwrap() {
            AnyManifest::V2(m) => m.n,
        };
        let newer: Vec<String> = names
            .iter()
            .filter(|n| parse_manifest_name(n).is_some_and(|x| x > chosen))
            .cloned()
            .collect();
        let engine = Engine::open(Arc::new(crashed.clone()), storage_config(storage))
            .unwrap_or_else(|e| panic!("halt {halt}: recovery failed: {e:?}"));
        let report = engine.recovery_report().clone();
        if !newer.is_empty() {
            // Exit criterion 7: with a newer manifest the first recovery deletes no orphan
            // (reported as kept) and keeps that manifest.
            torn_newer += 1;
            assert!(report.orphans_deleted.is_empty(), "halt {halt}: {report:?}");
            let names = crashed.list().unwrap();
            assert!(newer.iter().all(|n| names.contains(n)), "halt {halt}: kept");
            kept_orphans += usize::from(!report.orphans_kept.is_empty());
        }
        if report.checkpointed && lsm {
            // The re-persist's LSM entries hold the recovered state at their replay points
            // (those at the recovered timestamp; older ones replay the WAL).
            let v = ShadowValidator::attach_with_history(&engine).unwrap();
            repersist_compared += lsm_durable_tables_equal(&crashed, &v);
        } else if report.checkpointed {
            // The re-persist's component files hold exactly the recovered state.
            let shared: Arc<dyn Vfs> = Arc::new(crashed.clone());
            assert_eq!(
                &manifest_state(&shared).unwrap().1,
                ShadowValidator::attach(&engine).unwrap().state(),
                "halt {halt}: re-persist content"
            );
        }
        let recovered = engine.visible_ts();
        if recovered != acknowledged {
            let (ts, k, v) = log.in_flight.unwrap_or_else(|| {
                panic!("halt {halt}: recovered {recovered}, acked {acknowledged}")
            });
            assert_eq!(recovered, ts, "halt {halt}: beyond the in-flight commit");
            model.insert(k, v);
            in_flight_recovered += 1;
        }
        let tx = engine.begin();
        let contents: BTreeMap<i64, i64> = tx
            .scan(TableId::ZERO)
            .unwrap()
            .into_iter()
            .map(|(_, r)| match r.values() {
                [Value::Int64(k), Value::Int64(v)] => (*k, *v),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(contents, model, "halt {halt}: contents at {recovered}");
        let idle: BTreeMap<i64, i64> = tx
            .scan(TableId::new(1))
            .unwrap()
            .into_iter()
            .map(|(_, r)| match r.values() {
                [Value::Int64(k), Value::Int64(v)] => (*k, *v),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            idle,
            (0..IDLE_KEYS).map(|k| (k, k)).collect(),
            "halt {halt}: the carried table"
        );
        let other: BTreeMap<i64, i64> = tx
            .scan(TableId::new(2))
            .unwrap()
            .into_iter()
            .map(|(_, r)| match r.values() {
                [Value::Int64(k), Value::Int64(v)] => (*k, *v),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            other,
            (0..IDLE_KEYS).map(|k| (k, OTHER_VALUE)).collect(),
            "halt {halt}: the dirty table the hook does not write"
        );
        drop(tx);
        // Exit criterion 7: after one more commit, the next recovery (which writes a manifest,
        // Implementation notes, item 4, note 8) leaves exactly the files its manifest
        // references, that manifest and the fresh segment; a newer manifest kept by the first
        // recovery is gone.
        let mut tx = engine.begin();
        tx.insert(TableId::new(2), row(1_000, 0)).unwrap();
        tx.commit().unwrap();
        drop(engine);
        let engine = Engine::open(Arc::new(crashed.clone()), storage_config(storage)).unwrap();
        let r = engine.recovery_report();
        assert!(
            r.checkpointed && r.orphans_kept.is_empty(),
            "halt {halt}: {r:?}"
        );
        for kept in &report.orphans_kept {
            assert!(
                r.orphans_deleted.contains(kept),
                "halt {halt}: {kept} deleted"
            );
        }
        let m = engine.current_manifest();
        assert_eq!(m.min_replay_from(), engine.visible_ts());
        let mut needed: Vec<String> = m.files().map(|(k, f)| file_name(f.id, k)).collect();
        needed.push(manifest_name(m.n));
        needed.push(segment_name(engine.visible_ts().next()));
        needed.sort();
        assert_eq!(
            crashed.list().unwrap(),
            needed,
            "halt {halt}: exact directory"
        );
        if halt % 16 == 0 {
            let ts = engine.visible_ts();
            let wait = std::time::Duration::from_secs(10);
            assert!(engine.wait_for_index(IndexId::new(0), ts, wait));
            assert!(engine.wait_for_index(IndexId::new(1), ts, wait));
            let tx = engine.begin_read_only();
            for (i, v) in [(0, 0), (0, 3), (1, 0), (1, 1)] {
                let (i, v) = (IndexId::new(i), Value::Int64(v));
                assert_eq!(
                    tx.index_lookup(i, &v).unwrap(),
                    tx.lookup_by_scan(i, &v).unwrap(),
                    "halt {halt}: {i:?} lookup of {v:?}"
                );
            }
        }
    }
    eprintln!(
        "{torn_newer} crash points with a newer manifest, {kept_orphans} with kept orphans, \
         {repersist_compared} LSM re-persist entries compared, {in_flight_recovered} \
         recoveries at A + 1"
    );
    // The in-flight (`A + 1`) recovery path, deterministically (code review of Phase 13b item
    // 9, L4: the randomized crash loop reaches it only for some seeds; observed 2026-11-03:
    // 12 crash points with the reference authority, 14 with LSM tables).
    assert!(in_flight_recovered >= 1, "the A + 1 path ran");
    assert!(
        torn_newer > 0 && kept_orphans > 0,
        "the torn-newer case ran"
    );
}

/// The value the interleaved phase's load gives every row of table `other`.
const OTHER_VALUE: i64 = 7;

/// Rows of the always-clean table of [`interleaving`].
const IDLE_KEYS: i64 = 5;
