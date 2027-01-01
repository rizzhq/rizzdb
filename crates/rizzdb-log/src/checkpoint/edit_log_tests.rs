//! The edit log's install, roll and cleanup rules (including `cleanup_removes_manifests_first`),
//! on the checkpointer with synthetic files.

use std::sync::atomic::{AtomicU64, Ordering};

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::*;
use crate::manifest::{ComponentEdit, LsmEntry, LsmTree, LsmTreeKind, RunRef};
use crate::sim::SimVfs;
use crate::wal::WalWriter;

/// A `SimVfs` that counts listings and injects `remove` and `sync_dir` failures.
#[derive(Clone)]
struct TestVfs {
    sim: SimVfs,
    lists: Arc<AtomicU64>,
    faults: Arc<Mutex<(Option<String>, u32)>>,
}

impl TestVfs {
    fn new(seed: u64) -> Self {
        Self {
            sim: SimVfs::new(seed),
            lists: Arc::default(),
            faults: Arc::default(),
        }
    }

    fn fail_removes(&self, prefix: Option<&str>) {
        self.faults.lock().unwrap().0 = prefix.map(str::to_owned);
    }

    fn fail_sync_dirs(&self, n: u32) {
        self.faults.lock().unwrap().1 = n;
    }

    fn lists(&self) -> u64 {
        self.lists.load(Ordering::Relaxed)
    }
}

fn injected(op: &'static str, file: &str) -> Error {
    Error::io(op, file.to_owned(), "injected".to_owned())
}

impl Vfs for TestVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.sim.create(name)
    }
    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.sim.open(name)
    }
    fn open_read(&self, name: &str) -> Result<Box<dyn crate::vfs::VfsReadFile>> {
        self.sim.open_read(name)
    }
    fn list(&self) -> Result<Vec<String>> {
        self.lists.fetch_add(1, Ordering::Relaxed);
        self.sim.list()
    }
    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.sim.rename(from, to)
    }
    fn remove(&self, name: &str) -> Result<()> {
        let failing = self.faults.lock().unwrap().0.clone();
        if failing.is_some_and(|p| name.starts_with(&p)) {
            return Err(injected("remove", name));
        }
        self.sim.remove(name)
    }
    fn sync_dir(&self) -> Result<()> {
        let mut f = self.faults.lock().unwrap();
        if f.1 > 0 {
            f.1 -= 1;
            return Err(injected("sync_dir", ""));
        }
        drop(f);
        self.sim.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.sim.random_u64()
    }
    fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
        self.sim.lock()
    }
    fn exists(&self, name: &str) -> Result<bool> {
        self.sim.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn crate::vfs::Vfs,
        to: &str,
    ) -> rizzdb_core::Result<u64> {
        self.sim.export(name, len, dest, to)
    }
}

fn ts(t: u64) -> Timestamp {
    Timestamp::new(t)
}

fn try_synth(vfs: &dyn Vfs, kind: FileKind, id: FileId) -> Result<FileRef> {
    let mut w = SmallFileWriter::create(vfs, kind, id)?;
    w.append(&id.0.to_le_bytes())?;
    let f = w.finish(1)?;
    vfs.sync_dir()?;
    Ok(f)
}

fn synth(vfs: &dyn Vfs, kind: FileKind, id: FileId) -> FileRef {
    try_synth(vfs, kind, id).unwrap()
}

/// An edit giving table `t` a new full-state file at `at`.
fn replace(c: &mut Checkpointer, t: u32, at: u64) -> ManifestEdit {
    try_replace(c, t, at).unwrap()
}

/// [`replace`], failing on an I/O error (a halt).
fn try_replace(c: &mut Checkpointer, t: u32, at: u64) -> Result<ManifestEdit> {
    let id = c.allocate()?;
    let file = try_synth(c.vfs.as_ref(), FileKind::Table, id)?;
    let entry = TableComponent::FullState(FullStateEntry {
        table: TableId::new(t),
        replay_from: ts(at),
        next_sequence: at,
        file: Some(file),
    });
    Ok(ManifestEdit::new(vec![EditOp::Table {
        table: TableId::new(t),
        edit: ComponentEdit::Replace(entry),
    }]))
}

fn lease(c: &Checkpointer, by: u64) -> ManifestEdit {
    ManifestEdit::new(vec![EditOp::NextFileId {
        next: FileId(c.current().next_file_id.0 + by),
    }])
}

fn chosen(vfs: &dyn Vfs) -> ManifestV2 {
    match newest_valid_manifest(vfs, &vfs.list().unwrap()).unwrap() {
        Some(m) => m,
        None => panic!("no manifest"),
    }
}

/// Every file `m` references exists.
fn files_present(vfs: &dyn Vfs, m: &ManifestV2) -> bool {
    m.files()
        .all(|(k, f)| vfs.exists(&file_name(f.id, k)).unwrap())
}

/// An edit appends one frame to the open log and syncs it: no listing, no new file, no
/// directory sync; the frame is the edit's encoding, and the manifest bytes grow by it alone.
#[test]
fn an_install_appends_one_synced_frame() {
    let vfs = TestVfs::new(1);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let edit = replace(&mut c, 0, 3);
    let (lists, ops, bytes) = (vfs.lists(), vfs.sim.ops(), c.stats().manifest_bytes);
    let outcome = c.install_edit(&edit).unwrap();
    assert!(!outcome.rolled);
    let frame = edit_frame(0, 1, &edit).unwrap().len() as u64;
    assert_eq!(c.stats().manifest_bytes - bytes, frame);
    assert_eq!(c.stats().edit_bytes, frame);
    assert_eq!(
        vfs.sim.ops() - ops,
        5,
        "exists, open_read, len, append, sync_data"
    );
    assert_eq!(vfs.lists(), lists, "no listing");
    assert_eq!(c.current().n, 1);
    assert_eq!(&chosen(&vfs.sim.crash(0)), c.current(), "durable");
}

/// `rolls_at_volume` (exit 1c): a file rolls at the first install whose file already holds
/// `max(roll_min, snapshot bytes)` of edits, not one edit earlier; after open; after a failure.
#[test]
fn rolls_at_volume() {
    let vfs = TestVfs::new(2);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let snapshot = c.stats().manifest_bytes;
    let frame = edit_frame(0, 1, &lease(&c, 1)).unwrap().len() as u64;
    // The snapshot rule: roll_min below the snapshot.
    c.set_roll_min(1);
    let mut appended = 0;
    while appended < snapshot {
        let e = lease(&c, 1);
        assert!(
            !c.install_edit(&e).unwrap().rolled,
            "{appended} of {snapshot}"
        );
        appended += frame;
    }
    let e = lease(&c, 1);
    assert!(
        c.install_edit(&e).unwrap().rolled,
        "at {appended} edit bytes"
    );
    assert_eq!(c.current().n, 2);
    // The roll_min rule: above the snapshot.
    let snapshot = c.stats().manifest_bytes - c.stats().edit_bytes - snapshot;
    let min = 10 * snapshot;
    c.set_roll_min(min);
    let mut appended = 0;
    while appended < min {
        let e = lease(&c, 1);
        assert!(!c.install_edit(&e).unwrap().rolled);
        appended += frame;
    }
    let e = lease(&c, 1);
    assert!(c.install_edit(&e).unwrap().rolled);
    assert_eq!(c.current().n, 3);
    // After open: the first install rolls, above every listed manifest.
    let names = vfs.list().unwrap();
    let mut r = Checkpointer::recovered(Arc::new(vfs.clone()), chosen(&vfs), &names);
    assert!(!r.log_open());
    let e = lease(&r, 1);
    assert!(r.install_edit(&e).unwrap().rolled);
    assert_eq!(r.current().n, 4);
    let e = lease(&r, 1);
    assert!(!r.install_edit(&e).unwrap().rolled);
    // After a failed append: the next install rolls.
    vfs.sim.fail_syncs_matching("MANIFEST-");
    let e = lease(&r, 1);
    assert!(r.install_edit(&e).is_err());
    vfs.sim.clear_faults();
    assert!(!r.log_open());
    let e = lease(&r, 1);
    assert!(r.install_edit(&e).unwrap().rolled);
    assert_eq!(r.current().n, 5);
}

/// The size cap (finding L11): a frame that would take the file above 64 MiB rolls first.
#[test]
fn a_frame_past_the_size_cap_rolls() {
    let vfs = TestVfs::new(3);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    c.set_roll_min(u64::MAX);
    // Pretend the file is just below the cap.
    let log = c.log.as_mut().unwrap();
    log.len = MAX_MANIFEST_LEN as u64 - 10;
    let e = lease(&c, 1);
    assert!(c.install_edit(&e).unwrap().rolled);
}

/// `failed_append_closes_the_log` (exit 1): the frame's sync fails. The edit's new file is
/// stranded, deletions are suspended, the manifest is unchanged, the next install rolls, and a
/// crash recovers either state with every file present.
#[test]
fn failed_append_closes_the_log() {
    let vfs = TestVfs::new(4);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let first = replace(&mut c, 0, 2);
    c.install_edit(&first).unwrap();
    let before = c.current().clone();
    let edit = replace(&mut c, 0, 3);
    let EditOp::Table {
        edit: ComponentEdit::Replace(TableComponent::FullState(e)),
        ..
    } = &edit.ops[0]
    else {
        unreachable!()
    };
    let new_file = e.file.unwrap().id;
    vfs.sim.fail_syncs_matching("MANIFEST-");
    assert!(c.install_edit(&edit).is_err());
    vfs.sim.clear_faults();
    assert_eq!(c.current(), &before);
    assert!(!c.log_open());
    assert!(c.deletions_suspended());
    assert!(c.stranded().contains(&new_file));
    let lists = vfs.lists();
    // Nothing is deleted meanwhile: the retired file of the failed edit is stranded.
    c.retire_queue().retire(new_file, FileKind::Table);
    c.cleanup();
    assert!(vfs.exists(&file_name(new_file, FileKind::Table)).unwrap());
    let with_edit = {
        let mut m = before.clone();
        edit.apply_to(&mut m).unwrap();
        m
    };
    for seed in 0..16 {
        let m = chosen(&vfs.sim.crash(seed));
        assert!(m == before || m == with_edit, "seed {seed}: {m:?}");
        assert!(files_present(&vfs.sim.crash(seed), &m));
    }
    // The next install rolls; the stranded file is never deleted by this process.
    let next = replace(&mut c, 1, 4);
    assert!(c.install_edit(&next).unwrap().rolled);
    assert!(!c.deletions_suspended());
    c.cleanup();
    assert!(vfs.exists(&file_name(new_file, FileKind::Table)).unwrap());
    assert_eq!(vfs.lists(), lists, "no listing on the error path");
}

/// `failed_roll_then_install` (round 2 M4, round 3 L4): a roll fails and its file's removal
/// fails too, so `MANIFEST-<n+1>` may survive CRC-valid. The log is closed, the next install
/// rolls above every attempted number, and its cleanup removes the stale file as a known
/// manifest. A crash at every operation from the failed roll on recovers the highest valid
/// file with all its files present, and its state is at least the last acknowledged one: that
/// state or a later attempted one.
#[test]
fn failed_roll_then_install() {
    // The states in order (acknowledged and attempted), and the index of the last acknowledged.
    let scenario = |halt: Option<u64>| -> (TestVfs, Vec<ManifestV2>, usize) {
        let vfs = TestVfs::new(5);
        let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
        let lists = vfs.lists();
        let mut states = vec![c.current().clone()];
        let e = replace(&mut c, 0, 2);
        c.install_edit(&e).unwrap();
        states.push(c.current().clone());
        c.close_log();
        let attempt = replace(&mut c, 0, 3);
        let mut attempted = c.current().clone();
        attempt.apply_to(&mut attempted).unwrap();
        attempted.n = 2;
        states.push(attempted);
        if let Some(k) = halt {
            vfs.sim.halt_after(k);
        }
        // The roll's directory sync fails, and so does the removal of its file.
        vfs.fail_sync_dirs(1);
        vfs.fail_removes(Some("MANIFEST-"));
        let failed = c.install_edit(&attempt);
        vfs.fail_removes(None);
        if halt.is_none() {
            assert!(failed.is_err());
            assert!(c.deletions_suspended() && !c.log_open());
            assert!(c.known_manifests().contains(&2));
        }
        let mut acked = 1;
        // Installs `t`'s new file at `at`; records the attempt, and the state if acknowledged.
        let mut install = |c: &mut Checkpointer, states: &mut Vec<ManifestV2>, t, at| {
            let acked_before = c.stats().installs;
            let edit = try_replace(c, t, at);
            // The edit's allocation may install a lease extension first.
            if c.stats().installs != acked_before {
                states.push(c.current().clone());
                acked = states.len() - 1;
            }
            let edit = edit?;
            let mut attempted = c.current().clone();
            edit.apply_to(&mut attempted).unwrap();
            let ok = c.install_edit(&edit);
            if ok.is_ok() {
                states.push(c.current().clone());
                acked = states.len() - 1;
            } else {
                states.push(attempted);
            }
            ok
        };
        let ok = install(&mut c, &mut states, 1, 4);
        if halt.is_none() {
            let ok = ok.as_ref().unwrap();
            assert!(ok.rolled);
            assert_eq!(c.current().n, 3, "above every attempted number");
            assert!(!c.deletions_suspended());
        }
        c.cleanup();
        let _ = install(&mut c, &mut states, 1, 5);
        c.cleanup();
        if halt.is_none() {
            let names = vfs.sim.list().unwrap();
            assert!(!names.contains(&manifest_name(2)), "the stale file removed");
            assert!(!names.contains(&manifest_name(1)));
            // The failed removes asked `exists` (finding L3), never a listing.
            assert_eq!(vfs.lists(), lists, "no listing on the error path");
        }
        (vfs, states, acked)
    };
    let start = {
        let vfs = TestVfs::new(5);
        let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
        let e = replace(&mut c, 0, 2);
        c.install_edit(&e).unwrap();
        c.close_log();
        let _ = replace(&mut c, 0, 3);
        vfs.sim.ops()
    };
    let (full, _, _) = scenario(None);
    let total = full.sim.ops() - start;
    assert!(total > 20, "{total} operations");
    for k in 0..=total {
        for seed in [k, k + 1_000] {
            let (vfs, states, acked) = scenario(Some(k));
            let crashed = vfs.sim.crash(seed);
            let m = chosen(&crashed);
            assert!(
                states[acked..]
                    .iter()
                    .any(|r| r.tables == m.tables && r.checkpoint_ts == m.checkpoint_ts),
                "op {k} seed {seed}: not at least the last acknowledged state {acked}: {m:?}"
            );
            assert!(
                files_present(&crashed, &m),
                "op {k} seed {seed}: files of {}",
                m.n
            );
        }
    }
}

/// Review of 26a/2–3: a failed roll whose file was removed (and the directory synced) neither
/// strands nor suspends, and its name is forgotten: the next cleanup counts only the manifests
/// it actually removes.
#[test]
fn a_removed_failed_roll_is_forgotten() {
    let vfs = TestVfs::new(6);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let e = replace(&mut c, 0, 2);
    c.install_edit(&e).unwrap();
    c.close_log();
    let attempt = replace(&mut c, 0, 3);
    vfs.fail_sync_dirs(1);
    assert!(c.install_edit(&attempt).is_err());
    assert!(!c.deletions_suspended() && !c.log_open());
    assert!(!c.known_manifests().contains(&2), "removed, so forgotten");
    assert!(!vfs.sim.list().unwrap().contains(&manifest_name(2)));
    let ok = replace(&mut c, 1, 4);
    assert!(c.install_edit(&ok).unwrap().rolled);
    assert_eq!(c.current().n, 3);
    let deleted = c.stats().deleted;
    c.cleanup();
    // `MANIFEST-1` only: the failed attempt's file is gone already.
    assert_eq!(c.stats().deleted - deleted, 1);
    assert_eq!(c.known_manifests().iter().copied().collect::<Vec<_>>(), [3]);
}

/// `cleanup_removes_manifests_first` (finding M9): a crash at every operation of a cleanup
/// that removes superseded manifests and retired files never leaves a CRC-valid manifest
/// whose files are gone: the manifests and their directory sync come first.
#[test]
fn cleanup_removes_manifests_first() {
    let setup = || {
        let vfs = TestVfs::new(6);
        let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
        // Three manifests, each a roll replacing table 0's file: the older ones reference the
        // files the newer ones retired.
        for at in 2..5 {
            c.close_log();
            let e = replace(&mut c, 0, at);
            let outcome = c.install_edit(&e).unwrap();
            c.retire_queue().retire_all(outcome.unreferenced);
        }
        assert_eq!(c.current().n, 4);
        (vfs, c)
    };
    let (vfs, mut c) = setup();
    let start = vfs.sim.ops();
    c.cleanup();
    let total = vfs.sim.ops() - start;
    assert_eq!(
        c.stats().deleted,
        3 + 2,
        "manifests 1-3 and two replaced table files"
    );
    for k in 0..=total {
        for seed in [k, k + 500] {
            let (vfs, mut c) = setup();
            vfs.sim.halt_after(k);
            c.cleanup();
            let crashed = vfs.sim.crash(seed);
            for name in crashed.list().unwrap() {
                let Some(n) = parse_manifest_name(&name) else {
                    continue;
                };
                let data = crashed.open(&name).unwrap().read_all().unwrap();
                if let Some(m) = ManifestV2::decode(&name, &data) {
                    assert!(
                        files_present(&crashed, &m),
                        "op {k} seed {seed}: MANIFEST-{n} lost a file"
                    );
                }
            }
        }
    }
}

/// `retire_by_edit` (exit 1): an install's outcome names exactly the files the edit stopped
/// referencing (a compaction's inputs), with their kinds.
#[test]
fn retire_by_edit() {
    let vfs = TestVfs::new(7);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let run = |c: &mut Checkpointer, lo: u64, hi: u64, key: &str| {
        let id = c.allocate().unwrap();
        let mut w = c.vfs.create(&file_name(id, FileKind::Run)).unwrap();
        w.append(&[7; 40]).unwrap();
        w.sync().unwrap();
        c.vfs.sync_dir().unwrap();
        let f = FileRef {
            id,
            len: 40,
            footer_crc: 0,
        };
        RunRef {
            file: f,
            entries: 1,
            data_bytes: 1,
            min_ts: ts(lo),
            max_ts: ts(hi),
            min_key: key.as_bytes().into(),
            max_key: key.as_bytes().into(),
        }
    };
    let (a, b) = (run(&mut c, 1, 2, "a"), run(&mut c, 3, 4, "b"));
    let entry = LsmEntry {
        rows: LsmTree {
            levels: vec![vec![b.clone(), a.clone()]],
        },
        ..LsmEntry::empty(TableId::new(3), ts(4), 5, 6)
    };
    c.install_edit(&ManifestEdit::new(vec![EditOp::Table {
        table: TableId::new(3),
        edit: ComponentEdit::Replace(TableComponent::Lsm(entry)),
    }]))
    .unwrap();
    let merged = run(&mut c, 1, 4, "a");
    let outcome = c
        .install_edit(&ManifestEdit::new(vec![EditOp::Table {
            table: TableId::new(3),
            edit: ComponentEdit::ApplyLevelEdit {
                tree: LsmTreeKind::Rows,
                removed: vec![(0, a.file.id), (0, b.file.id)],
                level: 1,
                added: vec![merged],
            },
        }]))
        .unwrap();
    let mut gone = outcome.unreferenced.clone();
    gone.sort();
    assert_eq!(
        gone,
        vec![(a.file.id, FileKind::Run), (b.file.id, FileKind::Run)]
    );
    c.retire_queue().retire_all(outcome.unreferenced);
    c.cleanup();
    assert!(!vfs.exists(&file_name(a.file.id, FileKind::Run)).unwrap());
    assert!(files_present(&vfs, c.current()));
}

/// The install's checks (O(edit), release builds too): a new file must exist with its length,
/// lie in the lease and be this checkpointer's; a referenced file keeps its reference and is
/// referenced once; nothing is written and the manifest is unchanged on a violation.
#[test]
fn install_edit_checks_its_files() {
    let vfs = TestVfs::new(8);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let ok = replace(&mut c, 0, 2);
    c.install_edit(&ok).unwrap();
    let before = (
        c.current().clone(),
        vfs.sim.list().unwrap(),
        c.stats().manifest_bytes,
    );
    let refused =
        |c: &mut Checkpointer, edit: ManifestEdit, reason: &str| match c.install_edit(&edit) {
            Err(Error::CheckpointCorrupted(c)) => {
                assert!(
                    c.reason.contains(reason),
                    "{:?}, expected {reason:?}",
                    c.reason
                );
            }
            other => panic!("expected CheckpointCorrupted ({reason}), got {other:?}"),
        };
    let full = |t: u32, f: FileRef| {
        ManifestEdit::new(vec![EditOp::Table {
            table: TableId::new(t),
            edit: ComponentEdit::Replace(TableComponent::FullState(FullStateEntry {
                table: TableId::new(t),
                replay_from: ts(3),
                next_sequence: 3,
                file: Some(f),
            })),
        }])
    };
    // Missing, wrong length, not allocated here.
    let id = c.allocate().unwrap();
    let missing = FileRef {
        id,
        len: 10,
        footer_crc: 0,
    };
    refused(&mut c, full(1, missing), "missing");
    let mut wrong = synth(&vfs, FileKind::Table, id);
    wrong.len += 1;
    refused(&mut c, full(1, wrong), "bytes, the reference");
    refused(
        &mut c,
        full(
            1,
            FileRef {
                id: FileId(1_000_000),
                len: 1,
                footer_crc: 0,
            },
        ),
        "not allocated by this checkpointer",
    );
    // Table 0's file named again by table 1 (referenced twice), or with another length.
    let f0 = c.current().tables[&TableId::new(0)]
        .files()
        .next()
        .unwrap()
        .1;
    refused(&mut c, full(1, f0), "referenced twice");
    let mut other = f0;
    other.len += 1;
    refused(&mut c, full(0, other), "differs");
    // A checkpoint going back.
    refused(
        &mut c,
        ManifestEdit::new(vec![EditOp::Checkpoint {
            checkpoint_ts: ts(0),
            system: f0,
        }]),
        "referenced",
    );
    vfs.sim.remove(&file_name(id, FileKind::Table)).unwrap();
    assert_eq!(c.current(), &before.0);
    assert_eq!(c.stats().manifest_bytes, before.2, "nothing written");
    assert_eq!(vfs.sim.list().unwrap(), before.1);
}

/// `manifest_bytes_are_amortized` (exit 1; property over random install sequences, seeds via
/// `RIZZDB_SEED`): the manifest bytes written are at most `2 × Σ edit-frame bytes + S₀ + f × S`
/// (`S₀` the bootstrap's snapshot, `f` the rolls forced by failures, `S` the largest
/// snapshot).
#[test]
fn manifest_bytes_are_amortized() {
    rizzdb_seed::for_each_seed(24, |seed| {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let vfs = TestVfs::new(seed);
        let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
        let lists = vfs.lists();
        c.set_roll_min(rng.random_range(64..4_096));
        let s0 = c.stats().manifest_bytes;
        let (mut edits, mut forced, mut largest) = (0u64, 0u64, s0);
        let mut derived: Vec<u32> = Vec::new();
        for i in 0..400 {
            let edit =
                match rng.random_range(0..4) {
                    0 => lease(&c, 1),
                    1 | 2 => {
                        let id = rng.random_range(0..10_000);
                        derived.push(id);
                        ManifestEdit::new(vec![EditOp::Derived {
                            key: crate::manifest::RepKey::Index(rizzdb_core::IndexId::new(id)),
                            state: Some(DerivedState::RebuildRequired),
                        }])
                    }
                    _ => match derived.pop() {
                        Some(id)
                            if c.current().derived.contains_key(
                                &crate::manifest::RepKey::Index(rizzdb_core::IndexId::new(id)),
                            ) =>
                        {
                            ManifestEdit::new(vec![EditOp::Derived {
                                key: crate::manifest::RepKey::Index(rizzdb_core::IndexId::new(id)),
                                state: None,
                            }])
                        }
                        _ => lease(&c, 2),
                    },
                };
            let fail = rng.random_bool(0.02);
            if fail {
                vfs.sim.fail_syncs_matching("MANIFEST-");
            }
            let was_open = c.log_open();
            let result = c.install_edit(&edit);
            vfs.sim.clear_faults();
            if fail {
                assert!(result.is_err(), "seed {seed} step {i}");
                continue;
            }
            let outcome = result.unwrap();
            edits += edit_frame(0, 1, &edit).unwrap().len() as u64;
            if outcome.rolled {
                let snapshot = c.log.as_ref().unwrap().snapshot;
                largest = largest.max(snapshot);
                if !was_open {
                    forced += 1;
                }
            }
        }
        let written = c.stats().manifest_bytes;
        assert!(
            written <= 2 * edits + s0 + forced * largest,
            "seed {seed}: {written} > 2 × {edits} + {s0} + {forced} × {largest}"
        );
        assert_eq!(vfs.lists(), lists, "seed {seed}: no listing");
    });
}

/// A `FileHold` keeps the held manifest's files and the WAL it needs from cleanup until it
/// drops (docs/internals/storage-and-wal.md; the data structure item 26b/3 uses).
#[test]
fn a_hold_defers_deletion_until_dropped() {
    let vfs = TestVfs::new(9);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    for t in [1, 4, 7] {
        WalWriter::create(Arc::new(vfs.clone()), ts(t), 1 << 20).unwrap();
    }
    vfs.sim.sync_dir().unwrap();
    c.set_segments(SegmentList::new(
        crate::wal::list_segments(&vfs.sim).unwrap(),
    ));
    let e = replace(&mut c, 0, 2);
    c.install_edit(&e).unwrap();
    let hold = c.hold();
    let held = hold.manifest().tables[&TableId::new(0)]
        .files()
        .next()
        .unwrap()
        .1;
    assert_eq!(hold.min_replay_from(), ts(0));
    let e = replace(&mut c, 0, 9);
    let outcome = c.install_edit(&e).unwrap();
    c.retire_queue().retire_all(outcome.unreferenced);
    let checkpoint = synth(&vfs, FileKind::System, c.allocate().unwrap());
    c.install_edit(&ManifestEdit::new(vec![EditOp::Checkpoint {
        checkpoint_ts: ts(9),
        system: checkpoint,
    }]))
    .unwrap();
    c.cleanup();
    let name = file_name(held.id, FileKind::Table);
    assert!(vfs.exists(&name).unwrap(), "held");
    assert_eq!(
        crate::wal::list_segments(&vfs.sim).unwrap().len(),
        3,
        "WAL held"
    );
    drop(hold);
    c.cleanup();
    assert!(!vfs.exists(&name).unwrap(), "released");
    assert_eq!(c.current().min_replay_from(), ts(9));
    assert_eq!(
        crate::wal::list_segments(&vfs.sim).unwrap().len(),
        1,
        "segments 1 and 4 covered at 9"
    );
}

/// Enforcing `max_manifest_len` before writing prevents an edit from making a manifest state
/// durable whose snapshot can no longer roll (`ADR-0036`): an overflowing edit returns
/// `Error::Unsupported` without closing or corrupting the log, and a subsequent shrinking edit
/// still applies and rolls cleanly.
#[test]
fn snapshot_cap_refuses_overflowing_edit_without_bricking_later_rolls() {
    let vfs = TestVfs::new(17);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let e0 = replace(&mut c, 0, 1);
    let e1 = replace(&mut c, 1, 2);
    c.install_edit(&e0).unwrap();
    c.install_edit(&e1).unwrap();

    let two_tables_len = c.current().encoded_len();
    assert_eq!(
        two_tables_len,
        c.current().encode(0).unwrap().len(),
        "encoded_len matches serialized snapshot length"
    );
    // Allow at most 20 bytes above the current 2-table snapshot (a 3rd FullState entry needs 46).
    c.max_manifest_len = two_tables_len + 20;

    let before = c.current().clone();
    let failed_before = c.stats().failed_installs;
    let e2 = replace(&mut c, 2, 3);
    let err = c.install_edit(&e2).unwrap_err();
    assert!(
        matches!(err, Error::Unsupported { .. }),
        "expected Unsupported at snapshot cap, got {err:?}"
    );
    assert_eq!(c.current(), &before, "in-memory manifest restored");
    assert!(c.log_open(), "manifest log remains open and healthy");
    assert!(!c.deletions_suspended());
    assert_eq!(c.stats().failed_installs, failed_before, "nothing written");

    // Full-manifest `install` also refuses an oversized snapshot before touching disk.
    let mut oversized = before.clone();
    let extra_file = synth(&vfs, FileKind::Table, c.allocate().unwrap());
    oversized.tables.insert(
        TableId::new(9),
        TableComponent::FullState(FullStateEntry {
            table: TableId::new(9),
            replay_from: ts(3),
            next_sequence: 1,
            file: Some(extra_file),
        }),
    );
    assert!(matches!(
        c.install(oversized),
        Err(Error::Unsupported { .. })
    ));
    assert_eq!(c.current(), &before);

    // A shrinking edit (removing table 1) fits within the cap and rolls cleanly.
    let shrink = ManifestEdit::new(vec![EditOp::RemoveTable {
        table: TableId::new(1),
    }]);
    let out = c.install_edit(&shrink).unwrap();
    assert_eq!(out.unreferenced.len(), 1);
    c.close_log();
    c.extend_lease(1).unwrap();
    let names = vfs.sim.list().unwrap();
    let recovered = newest_valid_manifest(&vfs.sim, &names).unwrap().unwrap();
    assert_eq!(&recovered, c.current());
}

#[test]
fn wal_hold_separation_and_file_hold_chunk_floor() {
    let vfs = TestVfs::new(41);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    for t in [1, 4, 8] {
        WalWriter::create(Arc::new(vfs.clone()), ts(t), 1 << 20).unwrap();
    }
    vfs.sim.sync_dir().unwrap();
    let segs = SegmentList::new(crate::wal::list_segments(&vfs.sim).unwrap());
    // Pin a chunk span from segment 1 through commit_ts 9.
    segs.pin_chunk_span(ts(1), ts(9));
    c.set_segments(segs);

    // Advance manifest min_replay_from to 6 (above segment 4, below commit_ts 9).
    let e = replace(&mut c, 0, 6);
    c.install_edit(&e).unwrap();
    let ckpt = synth(&vfs, FileKind::System, c.allocate().unwrap());
    c.install_edit(&ManifestEdit::new(vec![EditOp::Checkpoint {
        checkpoint_ts: ts(6),
        system: ckpt,
    }]))
    .unwrap();
    assert_eq!(c.current().min_replay_from(), ts(6));

    // A WalHold does NOT trigger `has_active_holds()` (does not block direct bulk_load).
    let wal_pool = c.wal_hold_pool();
    let wal_hold = wal_pool.hold_wal(ts(3));
    assert!(!c.has_active_holds());

    // A FileHold DOES trigger `has_active_holds()` and captures the chunk-span WAL floor (ts(0))
    // while keeping `hold.min_replay_from() == ts(6)`.
    let file_hold = c.hold();
    assert!(c.has_active_holds());
    assert_eq!(file_hold.min_replay_from(), ts(6));
    assert_eq!(file_hold.wal_min_replay_from(), ts(0));

    // Even after WalHold drops and a checkpoint advances min_replay_from past 9, FileHold keeps
    // segment 1 alive until FileHold drops.
    drop(wal_hold);
    let e2 = replace(&mut c, 0, 12);
    c.install_edit(&e2).unwrap();
    let ckpt2 = synth(&vfs, FileKind::System, c.allocate().unwrap());
    c.install_edit(&ManifestEdit::new(vec![EditOp::Checkpoint {
        checkpoint_ts: ts(12),
        system: ckpt2,
    }]))
    .unwrap();
    c.cleanup();
    assert_eq!(crate::wal::list_segments(&vfs.sim).unwrap().len(), 3);

    drop(file_hold);
    assert!(!c.has_active_holds());
    c.cleanup();
    assert_eq!(crate::wal::list_segments(&vfs.sim).unwrap().len(), 1);
}

mod crash_points;
