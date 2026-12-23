//! LSM tables at the engine level: created, checkpointed (the creating
//! `Replace`) and reopened (`plan`'s entry checks pass, runs opened from the manifest); the
//! lost-run scenario end to end (WAL truncated below the naming checkpoint, then a crash); the
//! `installed` race (a flush waiting for the manifest mutex while `installed` builds its
//! `Version`); replay spills named by the re-persist; mixed databases; the storage kind of a
//! table created in a replayed tail. Flushes and compactions are driven by the test hooks
//! (`lsm_freeze`, `lsm_flush`, `lsm_compact`); storage tasks are tested in `lsm_storage.rs`.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // real threads in the race test

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, RowId, TableDefInput, TableId, Value,
};
use rizzdb_log::manifest::{LsmEntry, TableComponent};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage, TestHooks};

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
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(&format!("value-{k}"))])
}

fn config(storage: RowStorage, memtable: usize) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 256,
            run_target_bytes: 2_048,
            level_base_bytes: 4_096,
            l0_trigger: 2,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(memtable),
        test: TestHooks {
            work_batch: 3,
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
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap();
}

fn keys_of(e: &EngineInner, t: TableId) -> Vec<i64> {
    let tx = e.begin_read_only();
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => k,
            _ => panic!("int keys"),
        })
        .collect()
}

fn lsm_entry(e: &EngineInner, t: TableId) -> LsmEntry {
    match &e.current_manifest().tables[&t] {
        TableComponent::Lsm(entry) => entry.clone(),
        TableComponent::FullState(_) => panic!("an LSM entry expected"),
    }
}

/// A table created after the current manifest: its flushes install in memory only; the next
/// checkpoint creates its entry with one `Replace(LsmEntry)` naming every uninstalled run;
/// `plan`'s entry checks pass at the reopen, which reads every row (and replays nothing).
#[test]
fn an_entry_less_table_is_checkpointed_and_reopened() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    for round in 0..4 {
        insert(&e, t, round * 10..round * 10 + 10);
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    let status = e.lsm_status(t).unwrap();
    assert!(!status.has_entry);
    assert_eq!((status.uninstalled, status.row_runs[0]), (4, 4));
    assert!(!e.current_manifest().tables.contains_key(&t));
    insert(&e, t, 40..45); // the active memtable: frozen and flushed by the checkpoint
    e.checkpoint().unwrap();
    let entry = lsm_entry(&e, t);
    assert_eq!(entry.rows.levels[0].len(), 5);
    assert_eq!(entry.indexes[0].tree.levels[0].len(), 5);
    assert_eq!(entry.replay_from, e.visible_ts());
    let status = e.lsm_status(t).unwrap();
    assert_eq!((status.uninstalled, status.frozen), (0, 0));
    assert!(status.has_entry);
    let expected: Vec<i64> = (0..45).collect();
    assert_eq!(keys_of(&e, t), expected);
    // Durable flushes from now on: a flush edits the entry.
    insert(&e, t, 45..50);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let after = lsm_entry(&e, t);
    assert_eq!(after.rows.levels[0].len(), 6);
    assert!(after.replay_from > entry.replay_from);
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    // The flush raised the table's replay point past the last commit: its mutations are not
    // applied again (the system component still replays the record's meta).
    assert_eq!(e.recovery_report().min_replay_from, entry.replay_from);
    assert_eq!(keys_of(&e, t), (0..50).collect::<Vec<_>>());
    let tx = e.begin_read_only();
    assert_eq!(
        tx.get_by_pk(t, &[Value::Int64(7)]).unwrap().map(|(_, r)| r),
        Some(row(7))
    );
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 6);
}

/// Exactly the files the manifest references (and the WAL) remain after a cleanup, besides
/// the orphans the reopen reported as kept: a recovery that writes no manifest (nothing
/// replayed) runs no orphan scan, so e.g. compaction inputs retired after the last cleanup
/// stay until the next recovery that writes one.
fn assert_only_referenced_runs(vfs: &SimVfs, e: &EngineInner) {
    let referenced: std::collections::BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
        .collect();
    // Orphans are kept only by a reopen that wrote no manifest
    // (no checkpoint at recovery and nothing replayed); any
    // other reopen deletes them.
    let report = e.recovery_report();
    if report.checkpointed || report.replayed > 0 {
        assert!(report.orphans_kept.is_empty(), "{report:?}");
    }
    let kept = &report.orphans_kept;
    for name in vfs.list().unwrap() {
        if name.ends_with(".run") {
            assert!(
                referenced.contains(&name) || kept.contains(&name),
                "unreferenced and unreported run {name}"
            );
        }
    }
}

/// After an install, no orphan a reopen froze (`orphans_kept`) survives (cleaned up by
/// the runtime orphan scan), besides `assert_only_referenced_runs`.
fn assert_no_kept_orphan_survives(vfs: &SimVfs, e: &EngineInner) {
    assert_only_referenced_runs(vfs, e);
    let names = vfs.list().unwrap();
    for kept in &e.recovery_report().orphans_kept {
        assert!(
            !names.contains(kept),
            "frozen orphan {kept} survived the install"
        );
    }
}

/// Three interleaved flushes of `t` (the trees' level-0 runs overlap: no trivial move), a
/// checkpoint naming them, then `compactions` compactions installed after it: their inputs
/// are retired but still on disk. Returns those runs' names.
fn retired_after_the_last_cleanup(
    e: &Engine,
    vfs: &SimVfs,
    t: TableId,
    compactions: usize,
) -> Vec<String> {
    for round in 0..3 {
        let mut tx = e.begin();
        for k in 0..10 {
            tx.insert(t, row(k * 3 + round)).unwrap();
        }
        tx.commit().unwrap();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    e.checkpoint().unwrap();
    let retired = || -> Vec<String> {
        let referenced: std::collections::BTreeSet<String> = e
            .current_manifest()
            .files()
            .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
            .collect();
        vfs.list()
            .unwrap()
            .into_iter()
            .filter(|n| n.ends_with(".run") && !referenced.contains(n))
            .collect()
    };
    // At least `compactions`, and on until one retired inputs (a trivial move retires none).
    let mut done = 0;
    while done < compactions || retired().is_empty() {
        assert!(e.lsm_compact(t).unwrap(), "a compaction to install");
        done += 1;
    }
    let retired = retired();
    assert!(
        !retired.is_empty(),
        "the compaction's inputs await a cleanup"
    );
    retired
}

/// A compaction installs after the last
/// checkpoint's cleanup (its inputs retired, still on disk) and nothing follows; the reopen
/// replays nothing, writes no manifest and reports the inputs as kept orphans, which it freezes;
/// the process's first install (a checkpoint) deletes them.
#[test]
fn retired_compaction_inputs_are_deleted_at_the_first_install_after_a_quiet_reopen() {
    let vfs = SimVfs::new(9);
    let cfg = config(RowStorage::Lsm, 1 << 20);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let retired = retired_after_the_last_cleanup(&e, &vfs, t, 1);
    while e.lsm_compact(t).unwrap() {}
    drop(e);
    let e = Engine::open(shared(&vfs), cfg.clone()).unwrap();
    let report = e.recovery_report().clone();
    assert!(!report.checkpointed && report.replayed == 0, "{report:?}");
    assert!(
        retired.iter().all(|r| report.orphans_kept.contains(r)),
        "{report:?}"
    );
    let names = vfs.list().unwrap();
    assert!(
        retired.iter().all(|r| names.contains(r)),
        "kept until an install"
    );
    insert(&e, t, 100..101);
    e.checkpoint().unwrap();
    let names = vfs.list().unwrap();
    assert!(
        retired.iter().all(|r| !names.contains(r)),
        "deleted at the first install"
    );
    assert!(e.checkpoint_stats().runtime_orphans_deleted >= retired.len() as u64);
    assert_no_kept_orphan_survives(&vfs, &e);
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let report = e.recovery_report().clone();
    assert!(
        report.orphans_kept.is_empty() && report.orphans_deleted.is_empty(),
        "{report:?}"
    );
    assert_eq!(keys_of(&e, t).len(), 31);
}

/// The frozen set never holds a run a live reader's root holds.
/// After a quiet reopen with frozen orphans, a stream holds the root across the process's first
/// install, a compaction that retires runs of the chosen manifest. The first install deletes
/// the frozen orphans and spares the retired inputs: their files survive while the stream
/// holds them, and the stream completes with every row. A fresh orphan scan at the install
/// would have listed (and deleted) those inputs.
#[test]
fn runtime_orphan_scan_spares_runs_a_reader_holds() {
    let vfs = SimVfs::new(10);
    let cfg = config(RowStorage::Lsm, 1 << 20);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    // Overlapping level-0 runs in both trees (the same rows updated, so the row tree's
    // ranges overlap too), named by a checkpoint: the chosen manifest's runs.
    insert(&e, t, 0..20);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    for round in 0..2 {
        let ids = ids_of(&e, t);
        let mut tx = e.begin();
        for k in 0..20 {
            let v = Value::text(&format!("u{round}"));
            tx.update(t, ids[&k], Row::new(vec![Value::Int64(k), v]))
                .unwrap();
        }
        tx.commit().unwrap();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    e.checkpoint().unwrap();
    let next = e.current_manifest().next_file_id;
    drop(e);
    // An orphan below the lease (a run a crash left unnamed).
    let highest = rizzdb_log::checkpoint::highest_file_id(&vfs.list().unwrap()).unwrap();
    let orphan_id = rizzdb_log::files::FileId(highest.0 + 1);
    assert!(orphan_id < next);
    let orphan = rizzdb_log::files::file_name(orphan_id, rizzdb_log::files::FileKind::Run);
    vfs.create(&orphan)
        .unwrap()
        .append(b"left by a crash")
        .unwrap();
    vfs.sync_dir().unwrap();
    let frozen = vec![orphan];
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let report = e.recovery_report().clone();
    assert!(!report.checkpointed && report.replayed == 0, "{report:?}");
    assert_eq!(report.orphans_kept, frozen);
    let chosen: std::collections::BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
        .filter(|n| n.ends_with(".run"))
        .collect();
    let tx = e.begin_read_only();
    let columns = [ColumnId::ZERO, ColumnId::new(1)];
    let mut stream = tx.table_columns(t, &columns, &[]).unwrap();
    // The first install of this process: a compaction retiring runs of the chosen manifest.
    assert!(e.lsm_compact(t).unwrap());
    let now: std::collections::BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
        .collect();
    let held: Vec<&String> = chosen.iter().filter(|n| !now.contains(*n)).collect();
    assert!(
        !held.is_empty(),
        "the compaction retired runs of the chosen manifest"
    );
    let names = vfs.list().unwrap();
    assert!(
        frozen.iter().all(|f| !names.contains(f)),
        "frozen orphans deleted"
    );
    assert!(held.iter().all(|h| names.contains(*h)), "held runs spared");
    insert(&e, t, 400..401);
    e.checkpoint().unwrap(); // an install and its cleanup while the stream holds them
    let names = vfs.list().unwrap();
    assert!(held.iter().all(|h| names.contains(*h)), "still held");
    let mut rows = 0;
    for b in stream.by_ref() {
        rows += b.unwrap().row_ids.len();
    }
    assert_eq!(rows, 20);
    drop(stream);
    drop(tx);
    insert(&e, t, 500..501);
    e.checkpoint().unwrap();
    let names = vfs.list().unwrap();
    assert!(
        held.iter().all(|h| !names.contains(*h)),
        "retired once released"
    );
}

/// A settled table `t` (20 rows, checkpointed) and one run file planted below the lease, as a
/// crash leaves an unnamed run: the orphan's name.
fn settled_with_a_planted_orphan(vfs: &SimVfs, cfg: &EngineConfig) -> (TableId, String) {
    let e = Engine::create(shared(vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..20);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    e.checkpoint().unwrap();
    let next = e.current_manifest().next_file_id;
    drop(e);
    let highest = rizzdb_log::checkpoint::highest_file_id(&vfs.list().unwrap()).unwrap();
    let id = rizzdb_log::files::FileId(highest.0 + 1);
    assert!(id < next);
    let orphan = rizzdb_log::files::file_name(id, rizzdb_log::files::FileKind::Run);
    vfs.create(&orphan)
        .unwrap()
        .append(b"left by a crash")
        .unwrap();
    vfs.sync_dir().unwrap();
    (t, orphan)
}

/// Review of A1–A2 (M2): after a quiet reopen, a checkpoint with no commit (nothing else to
/// install) installs a copy of the manifest, so the frozen orphans go at once.
#[test]
fn a_checkpoint_without_commits_deletes_the_frozen_orphans() {
    let vfs = SimVfs::new(12);
    let cfg = config(RowStorage::Lsm, 1 << 20);
    let (t, orphan) = settled_with_a_planted_orphan(&vfs, &cfg);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let report = e.recovery_report().clone();
    assert!(!report.checkpointed && report.replayed == 0, "{report:?}");
    assert_eq!(report.orphans_kept, vec![orphan.clone()]);
    let n = e.current_manifest().n;
    e.checkpoint().unwrap();
    assert!(!vfs.list().unwrap().contains(&orphan));
    assert_eq!(e.checkpoint_stats().runtime_orphans_deleted, 1);
    assert_eq!(e.current_manifest().n, n + 1);
    // Nothing frozen any more: the next checkpoint is a no-op again.
    e.checkpoint().unwrap();
    assert_eq!(e.current_manifest().n, n + 1);
    assert_eq!(keys_of(&e, t).len(), 20);
}

/// A `SimVfs` whose `remove` of one name always fails.
#[derive(Clone)]
struct FailRemove {
    sim: SimVfs,
    name: String,
}

impl Vfs for FailRemove {
    fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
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
        if name == self.name {
            return Err(Error::Io {
                op: "remove",
                file: name.to_owned(),
                message: "injected".to_owned(),
            });
        }
        self.sim.remove(name)
    }
    fn sync_dir(&self) -> rizzdb_core::Result<()> {
        self.sim.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.sim.random_u64()
    }
    fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
        self.sim.lock()
    }
    fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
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

/// Review of A1–A2 (M1, L2): a frozen name that cannot be removed. The first install, an LSM
/// flush (`install_edit`), returns `Ok` with the version swapped; the scan is attempted once
/// and the name dropped, and the general deletions are not suspended: later checkpoints delete
/// old manifests. The next recovery reports the name again.
#[test]
fn an_unremovable_frozen_orphan_does_not_stop_cleanup() {
    let sim = SimVfs::new(13);
    let cfg = config(RowStorage::Lsm, 1 << 20);
    let (t, orphan) = settled_with_a_planted_orphan(&sim, &cfg);
    let vfs = FailRemove {
        sim: sim.clone(),
        name: orphan.clone(),
    };
    let e = Engine::open(Arc::new(vfs), cfg.clone()).unwrap();
    assert_eq!(e.recovery_report().orphans_kept, vec![orphan.clone()]);
    let n = e.current_manifest().n;
    insert(&e, t, 20..25);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).expect("install_edit returns Ok"));
    assert!(e.current_manifest().n > n, "the version is swapped");
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 2);
    assert!(sim.list().unwrap().contains(&orphan));
    for k in 0..5 {
        insert(&e, t, 100 + k..101 + k);
        e.checkpoint().unwrap();
    }
    let manifests = sim
        .list()
        .unwrap()
        .iter()
        .filter(|n| rizzdb_log::checkpoint::parse_manifest_name(n).is_some())
        .count();
    assert_eq!(manifests, 1, "old manifests deleted");
    assert_eq!(e.checkpoint_stats().runtime_orphans_deleted, 0);
    drop(e);
    let e = Engine::open(shared(&sim), cfg).unwrap();
    let r = e.recovery_report();
    assert!(
        r.orphans_kept.contains(&orphan) || r.orphans_deleted.contains(&orphan),
        "{r:?}"
    );
}

/// An LSM install (`install_edit`, here a flush) is the first
/// install that runs the deferred scan.
#[test]
fn deferred_scan_runs_at_an_lsm_install() {
    let vfs = SimVfs::new(11);
    let cfg = config(RowStorage::Lsm, 1 << 20);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let frozen = retired_after_the_last_cleanup(&e, &vfs, t, 1);
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert!(!e.recovery_report().checkpointed);
    let installs = e.checkpoint_stats().installs;
    insert(&e, t, 200..205);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    assert!(
        e.checkpoint_stats().installs > installs,
        "the flush installed"
    );
    let names = vfs.list().unwrap();
    assert!(frozen.iter().all(|f| !names.contains(f)));
    assert_eq!(
        e.checkpoint_stats().runtime_orphans_deleted,
        e.recovery_report().orphans_kept.len() as u64
    );
}

/// The lost-run scenario end to end (review of 13b item 1, finding 1): an entry-less table T;
/// the checkpoint at C captures T; between the capture and the install T's next memtable
/// (frozen at f2 > C) is flushed in memory as R2; the creating `Replace` at C cannot name R2.
/// A later checkpoint at C2 with T otherwise clean must name R2 (`AddL0Runs { [R2], C2 }`);
/// its cleanup truncates the WAL below C2; after a crash the reopen reads R2's rows from the
/// manifest. The reopen is asserted first (review of 13b item 5; hand-checked: with
/// uninstalled runs not making the ticket dirty, the rows committed at f2 are lost there).
#[test]
fn the_lost_run_scenario_end_to_end() {
    let vfs = SimVfs::new(2);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..5);
    let fired = Arc::new(AtomicBool::new(false));
    let f = fired.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
        if f.swap(true, Ordering::SeqCst) {
            return;
        }
        // Between the capture at C and the install: R2, frozen at f2 > C, flushed in memory
        // (after the capture's own memtable, oldest first).
        insert(inner, t, 100..110);
        assert!(inner.lsm_freeze(t).unwrap());
        assert!(inner.lsm_flush(t).unwrap());
        assert!(inner.lsm_flush(t).unwrap());
    })));
    e.checkpoint().unwrap();
    assert!(fired.load(Ordering::SeqCst));
    e.set_checkpoint_hook(None);
    let entry = lsm_entry(&e, t);
    assert_eq!(entry.rows.levels[0].len(), 1, "R2 is not named at C");
    assert_eq!(e.lsm_status(t).unwrap().uninstalled, 1);
    // Other commits (another table) move the WAL on; T stays otherwise clean.
    let (u, _) = e.create_table(table("u")).unwrap();
    for k in 0..30 {
        insert(&e, u, k * 4..k * 4 + 4);
    }
    let status = e.lsm_status(t).unwrap();
    assert_eq!((status.frozen, status.active_since), (0, None));
    e.checkpoint().unwrap();
    let entry = lsm_entry(&e, t);
    let uninstalled = e.lsm_status(t).unwrap().uninstalled;
    // The WAL holding R2's commit is gone (checked whatever C2 named: the reopen below is
    // the end-to-end assertion, review of 13b item 5).
    let segments = rizzdb_log::wal::list_segments(&vfs).unwrap();
    drop(e);
    let crashed = vfs.crash(0);
    let e = Engine::open(shared(&crashed), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let mut expected: Vec<i64> = (0..5).collect();
    expected.extend(100..110);
    assert_eq!(keys_of(&e, t), expected, "R2's rows survive the reopen");
    assert_eq!(entry.rows.levels[0].len(), 2, "C2 names R2");
    assert_eq!(uninstalled, 0);
    assert!(
        segments[0].0 > entry.rows.levels[0][0].max_ts,
        "the WAL below C2 is gone: {segments:?}"
    );
    assert_only_referenced_runs(&crashed, &e);
}

/// The `installed` race (review of 13b item 1, finding 2): while the creating checkpoint's
/// `installed` sits between its `Version` build and its swap (deterministic hook, manifest
/// mutex held), another thread's flush of the same table's newer frozen memtable, whose job
/// already finished (runs written, parked by the flush hook before its install), is released:
/// it must wait for the manifest mutex at its install, so the final root holds its runs, they
/// are named by the manifest (a durable install after the entry exists) and the rows survive
/// a reopen. A full-state table written after the LSM table gives the checkpoint hook a point
/// between the LSM table's write and the install. (Hand-checked, review of 13b item 5: with
/// the step-0 decision and in-memory install taken without the manifest mutex the flush
/// finishes inside the hook and the test fails.)
#[test]
fn a_flush_waits_for_installed_and_its_run_is_never_lost() {
    type Parked = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    let vfs = SimVfs::new(3);
    let cfg = config(RowStorage::Lsm, 1 << 20);
    let e = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    let (c, _) = e
        .create_table_with_storage(table("c"), Some(rizzdb_core::TableStorage::Reference))
        .unwrap();
    insert(&e, t, 0..5);
    insert(&e, c, 0..3);
    // The flush hook parks a flush once armed: it reports, then waits for the release.
    let parked: Arc<std::sync::Mutex<Option<Parked>>> = Arc::default();
    let p = parked.clone();
    e.set_lsm_flush_hook(
        t,
        Some(Arc::new(move || {
            let armed = p.lock().unwrap().take();
            if let Some((report, release)) = armed {
                report.send(()).unwrap();
                release.recv().unwrap();
            }
        })),
    )
    .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release_tx: Arc<std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>> = Arc::default();
    let finished = Arc::new(AtomicBool::new(false));
    let handle = Arc::new(std::sync::Mutex::new(None));
    let (engine, n, rel, done, h) = (
        Arc::downgrade(&e),
        calls.clone(),
        release_tx.clone(),
        finished.clone(),
        handle.clone(),
    );
    e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
        match n.fetch_add(1, Ordering::SeqCst) {
            // Before t's write (and its flush mutex): a memtable frozen at f2 > C.
            0 => {
                insert(inner, t, 100..105);
                assert!(inner.lsm_freeze(t).unwrap());
            }
            // After t's write, before the install: a flush of f2 runs to its install.
            1 => {
                let (report_tx, report_rx) = std::sync::mpsc::channel();
                let (go_tx, go_rx) = std::sync::mpsc::channel();
                *parked.lock().unwrap() = Some((report_tx, go_rx));
                *rel.lock().unwrap() = Some(go_tx);
                let engine = engine.upgrade().unwrap();
                let thread_done = done.clone();
                *h.lock().unwrap() = Some(std::thread::spawn(move || {
                    let flushed = engine.lsm_flush(t);
                    thread_done.store(true, Ordering::SeqCst);
                    flushed
                }));
                report_rx.recv().unwrap();
            }
            _ => {}
        }
    })));
    let hooked = Arc::new(AtomicBool::new(false));
    let (hk, rel, done) = (hooked.clone(), release_tx.clone(), finished.clone());
    e.set_lsm_install_hook(
        t,
        Some(Arc::new(move || {
            if hk.swap(true, Ordering::SeqCst) {
                return;
            }
            rel.lock().unwrap().take().unwrap().send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(
                !done.load(Ordering::SeqCst),
                "the flush must wait for the manifest mutex"
            );
        })),
    )
    .unwrap();
    e.checkpoint().unwrap();
    assert!(hooked.load(Ordering::SeqCst));
    assert!(calls.load(Ordering::SeqCst) >= 2);
    let thread = handle.lock().unwrap().take().unwrap();
    assert!(thread.join().unwrap().unwrap(), "the flush ran");
    e.set_lsm_install_hook(t, None).unwrap();
    e.set_lsm_flush_hook(t, None).unwrap();
    e.set_checkpoint_hook(None);
    let status = e.lsm_status(t).unwrap();
    assert_eq!(status.frozen, 0);
    assert_eq!(status.row_runs[0], 2, "the final root holds both runs");
    let entry = lsm_entry(&e, t);
    assert_eq!(
        (entry.rows.levels[0].len(), status.uninstalled),
        (2, 0),
        "R2 is named by its durable install"
    );
    let mut expected: Vec<i64> = (0..5).collect();
    expected.extend(100..105);
    assert_eq!(keys_of(&e, t), expected);
    let e = Arc::into_inner(e).unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs.crash(5)), cfg).unwrap();
    assert_eq!(keys_of(&e, t), expected);
}

/// Rows of `t` by key with their `RowId`s.
fn ids_of(e: &EngineInner, t: TableId) -> std::collections::BTreeMap<i64, RowId> {
    let tx = e.begin_read_only();
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(id, r)| match r.values()[0] {
            Value::Int64(k) => (k, id),
            _ => panic!("int keys"),
        })
        .collect()
}

/// An entry-less table's creating checkpoint, with a run R2 flushed in memory between its
/// capture and its install (so the table has an entry and `uninstalled = [R2]`).
fn table_with_an_uninstalled_run(e: &EngineInner, t: TableId) {
    insert(e, t, 0..5);
    let fired = Arc::new(AtomicBool::new(false));
    let f = fired.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
        if !f.swap(true, Ordering::SeqCst) {
            insert(inner, t, 100..110);
            assert!(inner.lsm_freeze(t).unwrap());
            assert!(inner.lsm_flush(t).unwrap());
            assert!(inner.lsm_flush(t).unwrap());
        }
    })));
    e.checkpoint().unwrap();
    e.set_checkpoint_hook(None);
    let status = e.lsm_status(t).unwrap();
    assert!(status.has_entry);
    assert_eq!(status.uninstalled, 1);
}

/// Review of 13b item 5: a checkpoint returns `AddL0Runs { [R2], ts: C2 }` for a table whose
/// only pending state is the uninstalled R2; between that write and the install, a step-4
/// flush names R2 (raising `replay_from` above C2) and a compaction merges R2 away. The
/// install drops R2 as covered (it is at or below `replay_from`) instead of failing the
/// checkpoint or re-adding a compacted run; the rows survive a reopen.
#[test]
fn a_checkpoint_after_a_flush_and_a_compaction_of_its_runs_installs() {
    let vfs = SimVfs::new(6);
    let cfg = config(RowStorage::Lsm, 1 << 20);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (c, _) = e
        .create_table_with_storage(table("c"), Some(rizzdb_core::TableStorage::Reference))
        .unwrap();
    table_with_an_uninstalled_run(&e, t);
    insert(&e, c, 0..3);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = calls.clone();
    e.set_checkpoint_hook(Some(Arc::new(move |inner: &EngineInner| {
        if n.fetch_add(1, Ordering::SeqCst) != 1 {
            return;
        }
        // After t's write (AddL0Runs naming R2), before the install.
        let ids = ids_of(inner, t);
        let mut tx = inner.begin();
        for k in 100..104 {
            tx.update(
                t,
                ids[&k],
                Row::new(vec![Value::Int64(k), Value::text("updated")]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        assert!(inner.lsm_freeze(t).unwrap());
        assert!(inner.lsm_flush(t).unwrap(), "a step-4 flush names R2");
        assert_eq!(inner.lsm_status(t).unwrap().uninstalled, 0);
        assert!(
            inner.lsm_compact(t).unwrap(),
            "a merge of level 0 removes R2"
        );
    })));
    e.checkpoint().unwrap();
    assert!(calls.load(Ordering::SeqCst) >= 2);
    e.set_checkpoint_hook(None);
    let entry = lsm_entry(&e, t);
    assert!(entry.rows.levels[0].is_empty(), "{entry:?}");
    let expected = |e: &EngineInner| {
        let tx = e.begin_read_only();
        tx.scan(t).unwrap()
    };
    let before = expected(&e);
    assert_eq!(before.len(), 15);
    drop(e);
    let e = Engine::open(shared(&vfs.crash(6)), cfg).unwrap();
    assert_eq!(expected(&e), before);
}

/// Review of 13b item 5: checkpoints, flushes and compactions of one table run concurrently
/// with commits (real threads); every acknowledged commit survives a crash and reopen, and
/// exactly the referenced runs remain after the reopen's cleanup.
#[test]
fn checkpoints_flushes_and_compactions_run_concurrently() {
    let vfs = SimVfs::new(7);
    let cfg = config(RowStorage::Lsm, 4_096);
    let e = Arc::new(Engine::create(shared(&vfs), cfg.clone()).unwrap());
    let (t, _) = e.create_table(table("t")).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for kind in 0..3 {
        let (e, stop) = (e.clone(), stop.clone());
        workers.push(std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match kind {
                    0 => {
                        let _ = e.lsm_freeze(t).unwrap();
                        while e.lsm_flush(t).unwrap() {}
                    }
                    1 => {
                        e.lsm_compact(t).unwrap();
                    }
                    _ => e.checkpoint().unwrap(),
                }
                std::thread::yield_now();
            }
        }));
    }
    for round in 0..150 {
        insert(&e, t, round * 4..round * 4 + 4);
        if round % 3 == 2 {
            let ids = ids_of(&e, t);
            let mut tx = e.begin();
            let k = round * 4 - 3;
            tx.update(
                t,
                ids[&k],
                Row::new(vec![Value::Int64(k), Value::text("u")]),
            )
            .unwrap();
            tx.delete(t, ids[&(k - 1)]).unwrap();
            tx.commit().unwrap();
        }
    }
    stop.store(true, Ordering::SeqCst);
    for w in workers {
        w.join().unwrap();
    }
    let status = e.lsm_status(t).unwrap();
    assert!(status.flushes > 0, "{status:?}");
    let before = e.begin_read_only().scan(t).unwrap();
    let e = Arc::into_inner(e).unwrap();
    drop(e);
    let crashed = vfs.crash(7);
    let e = Engine::open(shared(&crashed), cfg).unwrap();
    assert_eq!(e.begin_read_only().scan(t).unwrap(), before);
    e.checkpoint().unwrap();
    // No orphan the reopen froze survives the checkpoint.
    assert_no_kept_orphan_survives(&crashed, &e);
}

/// Spec "Replay": a WAL tail longer than several memtables spills during replay (runs
/// installed in memory, no manifest mid-replay); the re-persist names every spilled run
/// (`AddL0Runs` for a table with an entry, the creating `Replace` for one created in the
/// tail); a second reopen replays nothing and reads the same rows.
#[test]
fn replay_spills_are_named_by_the_re_persist() {
    let vfs = SimVfs::new(4);
    // No helper checkpoint (at `l0_stop` uninstalled runs of u): the WAL tail stays long.
    let mut cfg = config(RowStorage::Lsm, 2_048);
    cfg.lsm.l0_stop = 1_000;
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap(); // t has an entry
    for k in 0..40 {
        insert(&e, t, k * 5..k * 5 + 5);
    }
    let (u, _) = e.create_table(table("u")).unwrap(); // created in the tail
    for k in 0..40 {
        insert(&e, u, k * 5..k * 5 + 5);
    }
    let frozen = e.lsm_status(t).unwrap().frozen;
    assert!(frozen >= 2, "tiny memtables froze at runtime: {frozen}");
    let manifests_before = e.current_manifest().n;
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 2_048)).unwrap();
    let report = e.recovery_report().clone();
    assert!(report.replayed > 0 && report.checkpointed);
    let expected: Vec<i64> = (0..200).collect();
    for x in [t, u] {
        assert_eq!(keys_of(&e, x), expected);
        let status = e.lsm_status(x).unwrap();
        assert_eq!(status.uninstalled, 0, "the re-persist named every spill");
        assert_eq!(status.spills_skipped, 0);
        assert!(status.row_runs[0] >= 2, "{status:?}");
        let entry = lsm_entry(&e, x);
        assert_eq!(entry.rows.levels[0].len(), status.row_runs[0]);
    }
    // The pre-replay lease extension and the re-persist: no manifest mid-replay.
    assert!(e.current_manifest().n <= manifests_before + 2);
    assert_only_referenced_runs(&vfs, &e);
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 2_048)).unwrap();
    assert_eq!(e.recovery_report().replayed, 0);
    for x in [t, u] {
        assert_eq!(keys_of(&e, x), expected);
    }
    // Compaction runs on the reopened tables (entries, no uninstalled runs).
    assert!(e.lsm_compact(t).unwrap());
    assert_eq!(keys_of(&e, t), expected);
}

/// Mixed databases (spec "Mixed databases"): a reference database opened with
/// `RowStorage::Lsm` keeps its full-state table and creates LSM tables beside it; both
/// survive checkpoints and reopens; opening it with `RowStorage::Reference` fails with
/// `Unsupported` naming the LSM table, also for an LSM table created in a replayed tail.
#[test]
fn mixed_databases_keep_each_tables_kind() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(shared(&vfs), config(RowStorage::Reference, 4_096)).unwrap();
    let (r, _) = e.create_table(table("r")).unwrap();
    insert(&e, r, 0..10);
    e.checkpoint().unwrap();
    assert!(e.lsm_status(r).is_none());
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 4_096)).unwrap();
    assert!(
        e.lsm_status(r).is_none(),
        "the existing table stays full-state"
    );
    let (l, _) = e.create_table(table("l")).unwrap();
    assert!(e.lsm_status(l).is_some());
    insert(&e, l, 0..20);
    insert(&e, r, 10..20);
    drop(e); // `l` was created in the WAL tail
    let unsupported = |vfs: &SimVfs| {
        let Err(Error::Unsupported { message }) =
            Engine::open(shared(vfs), config(RowStorage::Reference, 4_096))
        else {
            panic!("an LSM table under RowStorage::Reference")
        };
        assert!(
            message.contains("table l is stored as an LSM tree"),
            "{message}"
        );
    };
    unsupported(&vfs.crash(0));
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm, 4_096)).unwrap();
    let expected: Vec<i64> = (0..20).collect();
    assert_eq!(keys_of(&e, r), expected);
    assert_eq!(keys_of(&e, l), expected);
    let m = e.current_manifest();
    assert!(matches!(m.tables[&r], TableComponent::FullState(_)));
    assert!(matches!(m.tables[&l], TableComponent::Lsm(_)));
    drop(e);
    unsupported(&vfs);
}

/// An LSM table's rows read by key and by `RowId` through transactions, with updates and
/// deletes across flushes and a compaction (the authority's paths through `Txn`).
#[test]
fn transactions_read_through_flushes_and_compactions() {
    let vfs = SimVfs::new(6);
    let e = Engine::create(shared(&vfs), config(RowStorage::Lsm, 1 << 20)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let mut ids: Vec<RowId> = Vec::new();
    {
        let mut tx = e.begin();
        for k in 0..20 {
            ids.push(tx.insert(t, row(k)).unwrap());
        }
        tx.commit().unwrap();
    }
    for round in 0..3 {
        let mut tx = e.begin();
        for (k, id) in ids.iter().enumerate().skip(round).step_by(3) {
            let k = i64::try_from(k).unwrap();
            tx.update(t, *id, Row::new(vec![Value::Int64(k), Value::Null]))
                .unwrap();
        }
        tx.commit().unwrap();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    {
        let mut tx = e.begin();
        tx.delete(t, ids[0]).unwrap();
        tx.commit().unwrap();
    }
    e.gc();
    while e.lsm_compact(t).unwrap() {}
    assert!(e.lsm_status(t).unwrap().compactions > 0);
    let tx = e.begin_read_only();
    assert_eq!(tx.get(t, ids[0]).unwrap(), None);
    assert_eq!(tx.get_by_pk(t, &[Value::Int64(0)]).unwrap(), None);
    assert_eq!(
        tx.get_by_pk(t, &[Value::Int64(5)]).unwrap(),
        Some((ids[5], Row::new(vec![Value::Int64(5), Value::Null])))
    );
    assert_eq!(tx.scan(t).unwrap().len(), 19);
    let range = rizzdb_model::history::value_range(
        &tx.table_def(t).unwrap(),
        std::ops::Bound::Included(Value::Int64(3)),
        std::ops::Bound::Excluded(Value::Int64(8)),
    );
    assert_eq!(tx.scan_range(t, &range).unwrap().len(), 5);
    drop(tx);
    // A key re-inserted after its delete.
    let mut tx = e.begin();
    let again = tx.insert(t, row(0)).unwrap();
    tx.commit().unwrap();
    let tx = e.begin_read_only();
    assert_eq!(
        tx.get_by_pk(t, &[Value::Int64(0)]).unwrap(),
        Some((again, row(0)))
    );
}

/// `LockClass::Lsm` (the `install` mutex and the root cell) records holds with lock statistics
/// on; the install work per hold stays within `WORK_BOUND`.
#[test]
fn lsm_holds_are_recorded() {
    let vfs = SimVfs::new(7);
    let e = Engine::create(
        shared(&vfs),
        EngineConfig {
            lock_stats: true,
            ..config(RowStorage::Lsm, 1 << 20)
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    insert(&e, t, 0..10);
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap());
    let _ = keys_of(&e, t);
    let stats: std::collections::BTreeMap<_, _> = e.lock_stats().into_iter().collect();
    let lsm = &stats[&rizzdb_txn::LockClass::Lsm];
    assert!(lsm.count > 0);
    assert!(lsm.max_work <= 1_024);
}

/// Fast push-CI smoke for direct-L0 chunked publish followed by L0->L1 and intra-L0 merge
/// compactions (`ADR-0081`), catching compaction-assumption breaks before `nightly.yml`.
#[test]
fn direct_l0_and_intra_l0_compaction_smoke() {
    let vfs = SimVfs::new(34);
    let mut cfg = config(RowStorage::Lsm, 1 << 20);
    cfg.lsm.l0_trigger = 3;
    cfg.lsm.level_base_bytes = 1 << 30;
    cfg.write_set_spill_bytes = 2_048;
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    insert(&e, t, 0..600);
    if e.lsm_freeze(t).unwrap() {
        assert!(e.lsm_flush(t).unwrap());
    }
    assert!(e.lsm_status(t).unwrap().row_runs[0] >= 1);
    assert!(e.lsm_compact(t).unwrap(), "compact L0 into level 1");
    for round in 0..3i64 {
        let mut tx = e.begin();
        for k in round * 10..round * 10 + 6 {
            let (id, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
            tx.update(
                t,
                id,
                Row::new(vec![
                    Value::Int64(k),
                    Value::text(&format!("v{}", round + 1)),
                ]),
            )
            .unwrap();
        }
        for k in round * 10 + 6..round * 10 + 9 {
            let (id, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
            tx.delete(t, id).unwrap();
        }
        tx.commit().unwrap();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    }
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 3);
    assert!(e.lsm_compact(t).unwrap(), "intra-L0 merge");
    assert_eq!(e.lsm_stats().compactions_by_kind[4], 1);
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 1);
    let expected = keys_of(&e, t);
    e.close().unwrap();
    let reopened = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&reopened, t), expected);
}
