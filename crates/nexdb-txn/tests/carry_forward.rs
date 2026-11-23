//! Phase 13a item 5a: the engine checkpoint v2. Per-table components with carry-forward
//! (exit criterion 2), new tables written at the next checkpoint, carried files whose
//! `written_at` stays below the raised `replay_from`, the columnar test authority as a
//! full-state component, a failed checkpoint leaving the previous manifest in force, and the
//! system file from the incremental catalog history.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Row, RowId, TableDef, TableDefInput, TableId, Timestamp, Value,
};
use nexdb_log::checkpoint::manifest_name;
use nexdb_log::components::{TableFileReader, read_system_file};
use nexdb_log::files::FileId;
use nexdb_log::manifest::{FullStateEntry, ManifestV2, TableComponent};
use nexdb_log::testing::manifest_state;
use nexdb_log::{DurableConfig, DurableState, SimVfs, Vfs};
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, EngineConfig, EngineInner, TestHooks};

fn table(name: &str) -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: name.to_owned(),
        columns: vec![col("k"), col("v")],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn config(columnar: &[&str]) -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        // 13a's full-state component: files, entries and carry-forward (Phase 13b item 7:
        // pinned to the reference authority).
        row_storage: nexdb_txn::RowStorage::Reference,
        test: TestHooks {
            work_batch: 3,
            columnar_tables: columnar.iter().map(|s| (*s).to_owned()).collect(),
            ..TestHooks::default()
        },
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn full_state(m: &ManifestV2, t: TableId) -> FullStateEntry {
    match &m.tables[&t] {
        TableComponent::FullState(e) => *e,
        TableComponent::Lsm(_) => panic!("full-state entry expected"),
    }
}

fn file_id(m: &ManifestV2, t: TableId) -> FileId {
    full_state(m, t).file.unwrap().id
}

/// Inserts `n` rows starting at key `from` into `t` in one commit.
fn insert(e: &EngineInner, t: TableId, from: i64, n: i64) {
    let mut tx = e.begin();
    for k in from..from + n {
        tx.insert(t, row(k, k)).unwrap();
    }
    tx.commit().unwrap();
}

/// The `written_at` of a table's file (its body header).
fn written_at(vfs: &SimVfs, m: &ManifestV2, def: &TableDef, created_at: Timestamp) -> Timestamp {
    let names = vfs.list().unwrap();
    TableFileReader::open(vfs, &names, &full_state(m, def.id), def, created_at)
        .unwrap()
        .header()
        .written_at
}

/// Exit criterion 2: two tables, one idle across 10 checkpoints: its file id never changes,
/// its `replay_from` follows the checkpoints, and the bytes written per checkpoint are those
/// of the changed table and the system file only; content equality holds at every checkpoint
/// and a reopen loads the carried file.
#[test]
fn an_idle_table_is_carried_forward() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let mut validator = ShadowValidator::attach(&e).unwrap();
    let (busy, _) = e.create_table(table("busy")).unwrap();
    let (idle, idle_created) = e.create_table(table("idle")).unwrap();
    insert(&e, busy, 0, 5);
    insert(&e, idle, 0, 7);
    e.checkpoint().unwrap();
    let first = e.current_manifest();
    let idle_file = file_id(&first, idle);
    let idle_def = TableDef {
        id: idle,
        name: "idle".to_owned(),
        columns: table("idle").columns,
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
    };
    let first_written = written_at(&vfs, &first, &idle_def, idle_created);
    assert_eq!(first_written, first.checkpoint_ts);
    let mut busy_file = file_id(&first, busy);
    for i in 0..10 {
        insert(&e, busy, 100 + 10 * i, 3);
        let before = e.checkpoint_stats();
        e.checkpoint().unwrap();
        let after = e.checkpoint_stats();
        let m = e.current_manifest();
        assert_eq!(m.checkpoint_ts, e.visible_ts());
        assert_eq!(
            file_id(&m, idle),
            idle_file,
            "checkpoint {i}: idle file kept"
        );
        assert_eq!(full_state(&m, idle).replay_from, m.checkpoint_ts, "raised");
        assert_eq!(full_state(&m, busy).replay_from, m.checkpoint_ts);
        assert_ne!(
            file_id(&m, busy),
            busy_file,
            "checkpoint {i}: busy table rewritten"
        );
        busy_file = file_id(&m, busy);
        // Bytes: the busy table's new file and the system file only.
        let busy_len = full_state(&m, busy).file.unwrap().len;
        let system_len = m.system.file.unwrap().len;
        assert_eq!(
            after.table_bytes - before.table_bytes,
            busy_len,
            "checkpoint {i}"
        );
        assert_eq!(after.system_bytes - before.system_bytes, system_len);
        assert_eq!(after.installs - before.installs, 1);
        // The carried file is older than its entry's point and still accepted.
        assert_eq!(written_at(&vfs, &m, &idle_def, idle_created), first_written);
        assert!(first_written < full_state(&m, idle).replay_from);
        validator.drain();
        let (_, state) = manifest_state(&shared(&vfs)).unwrap();
        assert_eq!(
            &state,
            validator.state(),
            "content equality at checkpoint {i}"
        );
    }
    // A clean engine at the current manifest's point: no-op.
    let before = e.checkpoint_stats();
    e.checkpoint().unwrap();
    assert_eq!(e.checkpoint_stats(), before, "no-op");
    validator.drain();
    let state = validator.state().clone();
    drop(validator);
    drop(e);
    let e = Engine::open(shared(&vfs.crash(2)), config(&[])).unwrap();
    assert_eq!(ShadowValidator::attach(&e).unwrap().state(), &state);
    assert_eq!(file_id(&e.current_manifest(), idle), idle_file);
}

/// A table created after the last checkpoint (dirty by construction: no entry) is written at
/// the next one, also when it is empty; a carried table's entry keeps its `next_sequence`.
#[test]
fn a_new_table_is_written_at_the_next_checkpoint() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let (a, _) = e.create_table(table("a")).unwrap();
    insert(&e, a, 0, 4);
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    let (empty, _) = e.create_table(table("empty")).unwrap();
    let (late, _) = e.create_table(table("late")).unwrap();
    insert(&e, late, 0, 2);
    e.checkpoint().unwrap();
    let m1 = e.current_manifest();
    assert_eq!(file_id(&m1, a), file_id(&m0, a), "carried");
    assert_eq!(full_state(&m1, a).next_sequence, 4);
    assert_eq!(full_state(&m1, empty).replay_from, m1.checkpoint_ts);
    assert_eq!(full_state(&m1, late).next_sequence, 2);
    let (_, state) = manifest_state(&shared(&vfs)).unwrap();
    assert!(state.tables[&empty].rows.is_empty());
    assert_eq!(state.tables[&late].rows.len(), 2);
    assert_eq!(state.tables[&a].rows.len(), 4);
}

/// Updates and deletes only (no new `RowId`) make a table dirty too; the system file holds the
/// catalog history and `next_txn_id` at the checkpoint (incremental history, review 13a-10).
#[test]
fn updates_and_deletes_dirty_a_table_and_the_system_file_holds_the_history() {
    let vfs = SimVfs::new(3);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0, 3);
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap();
    tx.update(t, rid, row(1, 50)).unwrap();
    tx.commit().unwrap();
    e.checkpoint().unwrap();
    let m1 = e.current_manifest();
    assert_ne!(
        file_id(&m1, t),
        file_id(&m0, t),
        "an update dirties the table"
    );
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(t, &[Value::Int64(2)]).unwrap().unwrap();
    tx.delete(t, rid).unwrap();
    tx.commit().unwrap();
    e.create_index("j", t, ColumnId::ZERO).unwrap();
    e.checkpoint().unwrap();
    let m2 = e.current_manifest();
    assert_ne!(
        file_id(&m2, t),
        file_id(&m1, t),
        "a delete dirties the table"
    );
    assert_eq!(m2.derived.len(), 2, "rebuild-required entries");
    let names = vfs.list().unwrap();
    let sys = read_system_file(&vfs, &names, &m2.system.file.unwrap(), m2.checkpoint_ts).unwrap();
    assert_eq!(sys.history.records().len(), 3, "table and two indexes");
    let (_, state) = manifest_state(&shared(&vfs)).unwrap();
    assert_eq!(sys.next_txn_id, state.next_txn_id);
    let rows: BTreeMap<RowId, (Timestamp, Row)> = e
        .latest_versions(t)
        .unwrap()
        .into_iter()
        .map(|(id, ts, r)| (id, (ts, r)))
        .collect();
    assert_eq!(state.tables[&t].rows, rows);
}

/// The columnar test authority is a full-state component too (carried when idle) and its
/// file reloads.
#[test]
fn the_columnar_test_authority_writes_full_state_files() {
    let vfs = SimVfs::new(4);
    let e = Engine::create(shared(&vfs), config(&["c"])).unwrap();
    let (c, _) = e.create_table(table("c")).unwrap();
    let (r, _) = e.create_table(table("r")).unwrap();
    insert(&e, c, 0, 8);
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    insert(&e, r, 0, 1);
    e.checkpoint().unwrap();
    assert_eq!(
        file_id(&e.current_manifest(), c),
        file_id(&m0, c),
        "carried"
    );
    let expected = e.latest_versions(c).unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs.crash(1)), config(&["c"])).unwrap();
    assert_eq!(e.latest_versions(c).unwrap(), expected);
}

/// A checkpoint that fails while writing a table file returns the error, keeps the previous
/// manifest and leaves the engine usable; the next checkpoint succeeds, and the failed
/// attempt's files are deleted by its cleanup (retired).
#[test]
fn a_failed_checkpoint_keeps_the_previous_manifest() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0, 10);
    e.checkpoint().unwrap();
    let m0 = e.current_manifest();
    insert(&e, t, 10, 10);
    let fault = vfs.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |_: &EngineInner| {
        fault.fail_writes(1.0);
    })));
    assert!(e.checkpoint().is_err());
    vfs.clear_faults();
    e.set_checkpoint_hook(None);
    assert_eq!(e.current_manifest(), m0, "previous manifest in force");
    let failed: Vec<String> = vfs
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".tbl") || n.ends_with(".sys"))
        .filter(|n| {
            !m0.files()
                .any(|(k, f)| nexdb_log::files::file_name(f.id, k) == *n)
        })
        .collect();
    assert!(!failed.is_empty(), "the attempt created files");
    // A retry without a new commit: the table is still dirty (its entry was not raised) and
    // is rewritten; the failed attempt's retired files are deleted by its cleanup.
    e.checkpoint().unwrap();
    let m1 = e.current_manifest();
    assert_ne!(file_id(&m1, t), file_id(&m0, t), "rewritten by the retry");
    let names = vfs.list().unwrap();
    assert!(
        failed.iter().all(|n| !names.contains(n)),
        "retired files deleted"
    );
    let (_, state): (_, DurableState) = manifest_state(&shared(&vfs)).unwrap();
    assert_eq!(state.tables[&t].rows.len(), 20);
    insert(&e, t, 20, 1);
    e.checkpoint().unwrap();
    let (_, state): (_, DurableState) = manifest_state(&shared(&vfs)).unwrap();
    assert_eq!(state.tables[&t].rows.len(), 21);
}

// ---------------------------------------------------------------------------------------------
// Code review of item 5a: commits into a carried table during a checkpoint; install faults
// ---------------------------------------------------------------------------------------------

/// Code review of item 5a (finding 1): a commit into an idle (clean at the capture) table lands
/// between the checkpoint's capture and its install (the hook runs before the dirty table's
/// chunk reads). The idle table is carried (its file kept, its entry raised to `C`), the commit
/// is above `C` and survives a crash and reopen (replayed), a checkpoint and a second crash.
#[test]
fn a_commit_into_a_carried_table_during_its_checkpoint_survives() {
    let vfs = SimVfs::new(6);
    let e = Engine::create(shared(&vfs), config(&[])).unwrap();
    let (busy, _) = e.create_table(table("busy")).unwrap();
    let (idle, _) = e.create_table(table("idle")).unwrap();
    insert(&e, busy, 0, 5);
    insert(&e, idle, 0, 7);
    e.checkpoint().unwrap();
    let idle_file = file_id(&e.current_manifest(), idle);
    insert(&e, busy, 100, 5);
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = fired.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |e: &EngineInner| {
        if !f.swap(true, std::sync::atomic::Ordering::AcqRel) {
            insert(e, idle, 100, 3);
        }
    })));
    let before = e.visible_ts();
    e.checkpoint().unwrap();
    e.set_checkpoint_hook(None);
    assert!(fired.load(std::sync::atomic::Ordering::Acquire), "hook ran");
    let m = e.current_manifest();
    assert_eq!(m.checkpoint_ts, before, "the checkpoint is at its capture");
    assert!(
        e.visible_ts() > before,
        "the hook committed after the capture"
    );
    assert_eq!(
        file_id(&m, idle),
        idle_file,
        "carried: the file id is unchanged"
    );
    assert_eq!(full_state(&m, idle).replay_from, before);
    let expected = ShadowValidator::attach(&e).unwrap().state().clone();
    assert_eq!(expected.tables[&idle].rows.len(), 10);
    drop(e);

    let crashed = vfs.crash(1);
    let e = Engine::open(shared(&crashed), config(&[])).unwrap();
    assert_eq!(ShadowValidator::attach(&e).unwrap().state(), &expected);
    assert_eq!(
        e.recovery_report().replayed,
        1,
        "the hook's commit is replayed"
    );
    e.checkpoint().unwrap();
    drop(e);
    let e = Engine::open(shared(&crashed.crash(2)), config(&[])).unwrap();
    assert_eq!(ShadowValidator::attach(&e).unwrap().state(), &expected);
    assert_eq!(manifest_state(&shared(&crashed)).unwrap().1, expected);
}

/// A `Vfs` over a `SimVfs` with targeted faults: `remove` of names with a prefix fails, the
/// next `sync_dir` calls fail, and creating a name with a prefix halts the `SimVfs` (a crash
/// point between a checkpoint's file writes and its install).
#[derive(Clone)]
struct FaultVfs {
    sim: SimVfs,
    faults: Arc<std::sync::Mutex<Faults>>,
}

#[derive(Default)]
struct Faults {
    remove_prefix: Option<String>,
    sync_dir_failures: u32,
    halt_on_create: Option<String>,
    /// `sync_dir` calls so far, and the index of the one call that fails (code review of item
    /// 5b, finding 5).
    sync_dir_calls: u32,
    fail_sync_dir_call: Option<u32>,
}

impl FaultVfs {
    fn new(sim: &SimVfs) -> Self {
        Self {
            sim: sim.clone(),
            faults: Arc::default(),
        }
    }

    fn faults(&self) -> std::sync::MutexGuard<'_, Faults> {
        self.faults.lock().unwrap()
    }
}

fn injected(op: &'static str, file: &str) -> nexdb_core::Error {
    nexdb_core::Error::Io {
        op,
        file: file.to_owned(),
        message: "injected".to_owned(),
    }
}

impl Vfs for FaultVfs {
    fn create(&self, name: &str) -> nexdb_core::Result<Box<dyn nexdb_log::VfsFile>> {
        if self
            .faults()
            .halt_on_create
            .as_ref()
            .is_some_and(|p| name.starts_with(p.as_str()))
        {
            self.sim.halt_after(0);
        }
        self.sim.create(name)
    }
    fn open(&self, name: &str) -> nexdb_core::Result<Box<dyn nexdb_log::VfsFile>> {
        self.sim.open(name)
    }
    fn list(&self) -> nexdb_core::Result<Vec<String>> {
        self.sim.list()
    }
    fn rename(&self, from: &str, to: &str) -> nexdb_core::Result<()> {
        self.sim.rename(from, to)
    }
    fn remove(&self, name: &str) -> nexdb_core::Result<()> {
        if self
            .faults()
            .remove_prefix
            .as_ref()
            .is_some_and(|p| name.starts_with(p.as_str()))
        {
            return Err(injected("remove", name));
        }
        self.sim.remove(name)
    }
    fn sync_dir(&self) -> nexdb_core::Result<()> {
        let mut f = self.faults();
        let call = f.sync_dir_calls;
        f.sync_dir_calls += 1;
        if f.fail_sync_dir_call == Some(call) {
            return Err(injected("sync_dir", ""));
        }
        if f.sync_dir_failures > 0 {
            f.sync_dir_failures -= 1;
            return Err(injected("sync_dir", ""));
        }
        drop(f);
        self.sim.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.sim.random_u64()
    }
    fn lock(&self) -> nexdb_core::Result<Box<dyn nexdb_log::VfsLock>> {
        self.sim.lock()
    }
    fn exists(&self, name: &str) -> nexdb_core::Result<bool> {
        self.sim.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn nexdb_log::Vfs,
        to: &str,
        mode: nexdb_log::ExportMode,
    ) -> nexdb_core::Result<nexdb_log::Exported> {
        self.sim.export(name, len, dest, to, mode)
    }
    fn local_dir(&self) -> Option<&std::path::Path> {
        self.sim.local_dir()
    }
}

/// Names of the id-named files of the directory that `m` does not reference.
fn unreferenced(vfs: &SimVfs, m: &ManifestV2) -> Vec<String> {
    let referenced: Vec<String> = m
        .files()
        .map(|(k, f)| nexdb_log::files::file_name(f.id, k))
        .collect();
    vfs.list()
        .unwrap()
        .into_iter()
        .filter(|n| nexdb_log::files::parse_file_name(n).is_some() && !referenced.contains(n))
        .collect()
}

/// An engine with one table of 10 rows checkpointed, plus 10 more rows committed (dirty).
fn faulted_engine(sim: &SimVfs) -> (FaultVfs, Engine, TableId) {
    let vfs = FaultVfs::new(sim);
    let e = Engine::create(Arc::new(vfs.clone()), config(&[])).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0, 10);
    e.checkpoint().unwrap();
    insert(&e, t, 10, 10);
    (vfs, e, t)
}

/// Code review of item 5a (finding 2): a failed install whose manifest sync fails and whose
/// removal succeeds: the error is returned, the previous manifest stays current and is the
/// only one on disk, the engine stays usable, the retry succeeds and deletes the attempt's
/// files, and a reopen equals the engine.
#[test]
fn a_failed_manifest_sync_is_removed_and_retried() {
    let sim = SimVfs::new(7);
    let (_vfs, e, t) = faulted_engine(&sim);
    let m0 = e.current_manifest();
    // Phase 26: a roll (an append's failure is `a_failed_manifest_append_strands_its_files`).
    e.close_manifest_log();
    sim.fail_syncs_matching("MANIFEST-");
    assert!(e.checkpoint().is_err());
    sim.clear_faults();
    assert_eq!(e.current_manifest(), m0);
    assert!(!sim.list().unwrap().contains(&manifest_name(m0.n + 1)));
    let stray = unreferenced(&sim, &m0);
    assert!(!stray.is_empty(), "the attempt's files exist until cleanup");
    insert(&e, t, 20, 1);
    e.checkpoint().unwrap();
    let m1 = e.current_manifest();
    // Phase 26: numbered above the failed attempt (the counter counts attempts).
    assert_eq!(m1.n, m0.n + 2);
    assert!(unreferenced(&sim, &m1).is_empty(), "retired files deleted");
    let expected = ShadowValidator::attach(&e).unwrap().state().clone();
    drop(e);
    let e = Engine::open(shared(&sim.crash(3)), config(&[])).unwrap();
    assert_eq!(ShadowValidator::attach(&e).unwrap().state(), &expected);
}

/// Code review of item 5a (finding 2): the manifest's sync fails and so does its removal (the
/// manifest is stranded). A restart may choose either manifest and opens the committed state;
/// in the running engine nothing is deleted until a later install succeeds (numbered above the
/// stranded one); the next recovery's orphan scan deletes the stranded files.
#[test]
fn a_stranded_manifest_opens_consistently_and_its_files_become_orphans() {
    let sim = SimVfs::new(8);
    let (vfs, e, t) = faulted_engine(&sim);
    let m0 = e.current_manifest();
    e.close_manifest_log(); // Phase 26: a roll
    vfs.faults().remove_prefix = Some("MANIFEST-".to_owned());
    sim.fail_syncs_matching("MANIFEST-");
    assert!(e.checkpoint().is_err());
    sim.clear_faults();
    vfs.faults().remove_prefix = None;
    assert_eq!(e.current_manifest(), m0);
    let stranded = manifest_name(m0.n + 1);
    assert!(sim.list().unwrap().contains(&stranded), "removal failed");
    let expected = ShadowValidator::attach(&e).unwrap().state().clone();
    for seed in 0..8 {
        let r = Engine::open(shared(&sim.crash(seed)), config(&[])).unwrap();
        assert_eq!(
            ShadowValidator::attach(&r).unwrap().state(),
            &expected,
            "seed {seed}"
        );
    }
    insert(&e, t, 20, 1);
    e.checkpoint().unwrap();
    let m2 = e.current_manifest();
    assert_eq!(m2.n, m0.n + 2, "numbered above the stranded manifest");
    let expected = ShadowValidator::attach(&e).unwrap().state().clone();
    drop(e);
    let crashed = sim.crash(9);
    let r = Engine::open(shared(&crashed), config(&[])).unwrap();
    assert_eq!(ShadowValidator::attach(&r).unwrap().state(), &expected);
    // The next recovery that writes a manifest deletes the orphans (P0 rule).
    insert(&r, t, 30, 1);
    drop(r);
    let r = Engine::open(shared(&crashed), config(&[])).unwrap();
    assert!(r.recovery_report().checkpointed);
    let m = r.current_manifest();
    assert!(unreferenced(&crashed, &m).is_empty(), "orphans deleted");
    assert!(!crashed.list().unwrap().contains(&stranded));
}

/// Code review of item 5a (finding 2): the directory sync after the file writes fails: the
/// checkpoint fails before any manifest is written, the previous manifest stays, the retry
/// succeeds and deletes the attempt's files.
#[test]
fn a_failed_directory_sync_fails_the_checkpoint_before_the_manifest() {
    let sim = SimVfs::new(10);
    let (vfs, e, _t) = faulted_engine(&sim);
    let m0 = e.current_manifest();
    vfs.faults().sync_dir_failures = 1;
    assert!(e.checkpoint().is_err());
    assert_eq!(e.current_manifest(), m0);
    assert!(!sim.list().unwrap().contains(&manifest_name(m0.n + 1)));
    e.checkpoint().unwrap();
    let m1 = e.current_manifest();
    assert!(unreferenced(&sim, &m1).is_empty(), "retired files deleted");
    let (_, state) = manifest_state(&shared(&sim)).unwrap();
    assert_eq!(state.tables[&TableId::ZERO].rows.len(), 20);
}

/// Code review of item 5a (finding 2): a crash between a checkpoint's file writes and its
/// install (at the creation of the manifest): the reopen recovers the committed state from the
/// previous manifest and the WAL, re-persists, and its orphan scan deletes the uninstalled
/// files; the directory then holds exactly the manifest's files, the manifest and the fresh
/// segment.
#[test]
fn a_crash_before_the_install_leaves_orphans_for_the_reopen() {
    let sim = SimVfs::new(11);
    let (vfs, e, _t) = faulted_engine(&sim);
    let m0 = e.current_manifest();
    let expected = ShadowValidator::attach(&e).unwrap().state().clone();
    e.close_manifest_log(); // Phase 26: a roll
    vfs.faults().halt_on_create = Some("MANIFEST-".to_owned());
    assert!(e.checkpoint().is_err());
    drop(e);
    let crashed = sim.crash(4);
    let orphans = unreferenced(&crashed, &m0);
    assert!(
        !orphans.is_empty(),
        "the uninstalled files survived the crash"
    );
    let r = Engine::open(shared(&crashed), config(&[])).unwrap();
    assert_eq!(ShadowValidator::attach(&r).unwrap().state(), &expected);
    let report = r.recovery_report().clone();
    assert!(report.checkpointed);
    assert!(
        orphans.iter().all(|o| report.orphans_deleted.contains(o)),
        "{orphans:?} in {:?}",
        report.orphans_deleted
    );
    let m = r.current_manifest();
    let mut left: Vec<String> = m
        .files()
        .map(|(k, f)| nexdb_log::files::file_name(f.id, k))
        .collect();
    left.push(manifest_name(m.n));
    left.push(nexdb_log::wal::segment_name(r.visible_ts().next()));
    left.sort();
    assert_eq!(crashed.list().unwrap(), left, "exact directory");
}

/// Code review of item 5b (finding 5): one failing `sync_dir` at each point of a recovery
/// (the pre-replay lease, the re-persist's file and manifest syncs, the quarantine-free
/// finish), and a failing manifest sync: the failed open leaves a directory whose newest valid
/// manifest decodes with every file it names (the chosen one, the lease extension or the
/// re-persist's);
/// reopening the same directory without faults opens the committed state, and the next
/// recovery that writes a manifest leaves exactly the needed files.
#[test]
fn a_failed_sync_during_recovery_leaves_a_reopenable_directory() {
    let fixture = || {
        let sim = SimVfs::new(12);
        let (_vfs, e, _t) = faulted_engine(&sim);
        let expected = ShadowValidator::attach(&e).unwrap().state().clone();
        let m0 = e.current_manifest().n;
        drop(e);
        (sim, expected, m0)
    };
    let (sim, _, _) = fixture();
    let vfs = FaultVfs::new(&sim);
    drop(Engine::open(Arc::new(vfs.clone()), config(&[])).unwrap());
    let calls = vfs.faults().sync_dir_calls;
    assert!(calls >= 3, "{calls} sync_dir calls");
    let mut failed = 0;
    for k in 0..=calls {
        let (sim, expected, m0) = fixture();
        let vfs = FaultVfs::new(&sim);
        if k < calls {
            vfs.faults().fail_sync_dir_call = Some(k);
        } else {
            sim.fail_syncs_matching("MANIFEST-");
        }
        let result = Engine::open(Arc::new(vfs.clone()), config(&[]));
        sim.clear_faults();
        vfs.faults().fail_sync_dir_call = None;
        if let Ok(e) = result {
            // A failure in finish's cleanup is ignored.
            assert_eq!(ShadowValidator::attach(&e).unwrap().state(), &expected);
            continue;
        }
        failed += 1;
        let (m, _) = manifest_state(&shared(&sim)).unwrap();
        assert!(m.n <= m0 + 2, "fault {k}: manifest {}", m.n);
        let e = Engine::open(shared(&sim), config(&[])).unwrap();
        assert_eq!(
            ShadowValidator::attach(&e).unwrap().state(),
            &expected,
            "fault {k}"
        );
        insert(&e, TableId::ZERO, 100, 1);
        drop(e);
        let e = Engine::open(shared(&sim), config(&[])).unwrap();
        assert!(e.recovery_report().checkpointed);
        let m = e.current_manifest();
        assert!(
            unreferenced(&sim, &m).is_empty(),
            "fault {k}: orphans deleted"
        );
        let mut left: Vec<String> = m
            .files()
            .map(|(k, f)| nexdb_log::files::file_name(f.id, k))
            .collect();
        left.push(manifest_name(m.n));
        left.push(nexdb_log::wal::segment_name(e.visible_ts().next()));
        left.sort();
        assert_eq!(sim.list().unwrap(), left, "fault {k}: exact directory");
    }
    assert!(
        failed >= 3,
        "{failed} of {} faults failed the open",
        calls + 1
    );
}
