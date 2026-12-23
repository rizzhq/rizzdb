//! Checkpointer v2 tests: bootstrap, lease, install checks, retire and
//! suspension rules, retention, the full-state test-support wrappers, and
//! crashes at every operation with synthetic components.

use super::*;
use crate::files::{open_small_file, parse_file_name};
use crate::manifest::{ComponentEdit, DerivedState, RepKey};
use crate::meta::DurableMeta;
use crate::sim::SimVfs;
use crate::state::DurableState;
use crate::state::TableState;
use crate::testing::{FullStateFiles, STATE_CHUNK_ROWS, checkpoint_name};
use crate::vfs::VfsFile;
use crate::wal::WalWriter;
use rizzdb_core::{ColumnDef, ColumnId, DataType, IndexDef, IndexId, Row, TableDef, Value};

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn ts(t: u64) -> Timestamp {
    Timestamp::new(t)
}

fn tid(t: u32) -> TableId {
    TableId::new(t)
}

/// A synthetic component file: the tag (a timestamp) as its body, `count = 1`.
fn synth_file(vfs: &dyn Vfs, kind: FileKind, id: FileId, tag: u64) -> Result<FileRef> {
    let mut w = SmallFileWriter::create(vfs, kind, id)?;
    w.append(&tag.to_le_bytes())?;
    w.finish(1)
}

/// The tag of a verified synthetic file.
fn read_tag(vfs: &dyn Vfs, names: &[String], kind: FileKind, f: &FileRef) -> u64 {
    let file = open_small_file(vfs, names, kind, f).unwrap();
    let body = file.read_body().unwrap();
    u64::from_le_bytes(body[..8].try_into().unwrap())
}

fn v2(vfs: &dyn Vfs) -> ManifestV2 {
    match newest_valid_manifest(vfs, &vfs.list().unwrap()).unwrap() {
        Some(m) => m,
        other => panic!("expected a format 2 manifest, got {other:?}"),
    }
}

fn full_state(table: u32, at: u64, file: FileRef) -> TableComponent {
    TableComponent::FullState(FullStateEntry {
        table: tid(table),
        replay_from: ts(at),
        next_sequence: at,
        file: Some(file),
    })
}

/// A checkpoint of synthetic components at `at`: a new system file, a new file for every
/// table of `dirty`; other tables keep their entries (as a component whose replay point lags,
/// like 13b's LSM tables; `raise` raises them instead, as the engine's carry-forward). On
/// success the replaced files are retired and cleanup runs; on an error the created files are
/// retired. `log` receives every manifest that becomes current.
fn checkpoint(
    c: &mut Checkpointer,
    at: u64,
    dirty: &[u32],
    raise: bool,
    log: &mut Vec<ManifestV2>,
) -> Result<()> {
    let previous = c.current().clone();
    let mut created = Vec::new();
    let result =
        write_synthetic(c, at, dirty, raise, &mut created, log).and_then(|next| c.install(next));
    log_current(c, log);
    if let Err(e) = result {
        c.retire_queue().retire_all(created);
        return Err(e);
    }
    c.retire_replaced(&previous);
    c.cleanup();
    Ok(())
}

/// The queued ids, in queue order.
fn queued_ids(c: &Checkpointer) -> Vec<FileId> {
    c.retire_queue()
        .queued()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

impl Checkpointer {
    /// After a successful install: retires the files `previous` referenced that the current
    /// manifest does not (the tests' stand-in for retiring an install's outcome).
    fn retire_replaced(&self, previous: &ManifestV2) {
        let now: BTreeSet<FileId> = self.current().files().map(|(_, f)| f.id).collect();
        self.retire_queue().retire_all(
            previous
                .files()
                .filter(|(_, f)| !now.contains(&f.id))
                .map(|(kind, f)| (f.id, kind)),
        );
    }
}

fn log_current(c: &Checkpointer, log: &mut Vec<ManifestV2>) {
    if log.last().is_none_or(|m| m != c.current()) {
        log.push(c.current().clone());
    }
}

fn allocate(c: &mut Checkpointer, log: &mut Vec<ManifestV2>) -> Result<FileId> {
    let id = c.allocate();
    log_current(c, log);
    id
}

fn write_synthetic(
    c: &mut Checkpointer,
    at: u64,
    dirty: &[u32],
    raise: bool,
    created: &mut Vec<(FileId, FileKind)>,
    log: &mut Vec<ManifestV2>,
) -> Result<ManifestV2> {
    let vfs = c.vfs.clone();
    let mut next = c.current().clone();
    let id = allocate(c, log)?;
    created.push((id, FileKind::System));
    let system = synth_file(vfs.as_ref(), FileKind::System, id, at)?;
    next.checkpoint_ts = ts(at);
    next.system = SystemEntry {
        replay_from: ts(at),
        file: Some(system),
    };
    for &t in dirty {
        let id = allocate(c, log)?;
        created.push((id, FileKind::Table));
        let file = synth_file(vfs.as_ref(), FileKind::Table, id, at)?;
        let edit = ComponentEdit::Replace(full_state(t, at, file));
        let entry = edit.apply(tid(t), next.tables.get(&tid(t))).unwrap();
        next.tables.insert(tid(t), entry);
    }
    if raise {
        for (t, entry) in &mut next.tables {
            if !dirty.contains(&t.get()) {
                let edit = ComponentEdit::RaiseReplayFrom {
                    ts: ts(at),
                    next_sequence: 0,
                };
                *entry = edit.apply(*t, Some(entry)).unwrap();
            }
        }
    }
    vfs.sync_dir()?;
    Ok(next)
}

/// Every referenced file of `m` opens and verifies, and its tag is at most its replay point.
fn assert_files_verify(vfs: &dyn Vfs, m: &ManifestV2) {
    let names = vfs.list().unwrap();
    assert!(
        read_tag(vfs, &names, FileKind::System, &m.system.file.unwrap()) == m.checkpoint_ts.get()
    );
    for c in m.tables.values() {
        for (kind, f) in c.files() {
            assert!(read_tag(vfs, &names, kind, &f) <= c.replay_from().get());
        }
    }
}

/// A segment on disk is covered when its successor starts at or below `min_replay_from + 1`.
fn covered_segments(vfs: &dyn Vfs, m: &ManifestV2) -> Vec<String> {
    let segments = list_segments(vfs).unwrap();
    segments
        .windows(2)
        .filter(|w| w[1].0 <= m.min_replay_from().next())
        .map(|w| w[0].1.clone())
        .collect()
}

/// The directory holds exactly the files `m` references, its manifest and the WAL segments it
/// still needs.
fn assert_exact(vfs: &dyn Vfs, m: &ManifestV2) {
    let mut expected: Vec<String> = m.files().map(|(k, f)| file_name(f.id, k)).collect();
    expected.push(manifest_name(m.n));
    expected.extend(list_segments(vfs).unwrap().into_iter().map(|(_, n)| n));
    expected.sort();
    assert_eq!(vfs.list().unwrap(), expected);
    assert!(
        covered_segments(vfs, m).is_empty(),
        "covered segments remain"
    );
}

/// WAL segments at `at`, and the segment list of every segment of `vfs` (cleanup deletes
/// segments from the writer's list, never listing).
fn segments(vfs: &SimVfs, at: &[u64]) -> SegmentList {
    for &t in at {
        WalWriter::create(shared(vfs), ts(t), 1 << 20).unwrap();
    }
    vfs.sync_dir().unwrap();
    SegmentList::new(list_segments(vfs).unwrap())
}

/// A `SimVfs` with injectable `remove` and `sync_dir` failures (the review 13a-2.2 and 13a-5
/// cases).
#[derive(Clone)]
struct FaultVfs {
    sim: SimVfs,
    faults: Arc<Mutex<Faults>>,
}

#[derive(Default)]
struct Faults {
    /// `remove` of a name with this prefix fails without removing.
    remove_prefix: Option<String>,
    /// The next `sync_dir` calls that fail.
    sync_dir_failures: u32,
}

impl FaultVfs {
    fn new(sim: &SimVfs) -> Self {
        Self {
            sim: sim.clone(),
            faults: Arc::default(),
        }
    }

    fn faults(&self) -> MutexGuard<'_, Faults> {
        self.faults.lock().unwrap()
    }
}

fn injected(op: &'static str, file: &str) -> Error {
    Error::Io {
        op,
        file: file.to_owned(),
        message: "injected".to_owned(),
    }
}

impl Vfs for FaultVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.sim.create(name)
    }
    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.sim.open(name)
    }
    fn list(&self) -> Result<Vec<String>> {
        self.sim.list()
    }
    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.sim.rename(from, to)
    }
    fn remove(&self, name: &str) -> Result<()> {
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
    fn sync_dir(&self) -> Result<()> {
        let mut f = self.faults();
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

// ---------------------------------------------------------------------------------------------
// Bootstrap and holds_data
// ---------------------------------------------------------------------------------------------

#[test]
fn bootstrap_writes_an_empty_system_file_and_manifest_1() {
    let vfs = SimVfs::new(1);
    let c = bootstrap(shared(&vfs)).unwrap();
    let sys = file_name(FileId(1), FileKind::System);
    assert_eq!(vfs.list().unwrap(), vec![sys.clone(), manifest_name(1)]);
    let m = v2(&vfs);
    assert_eq!(&m, c.current());
    assert_eq!(m.n, 1);
    assert_eq!(m.checkpoint_ts, Timestamp::ZERO);
    assert_eq!(m.next_file_id, FileId(1 + FILE_ID_LEASE));
    assert!(m.tables.is_empty() && m.derived.is_empty());
    let f = open_small_file(
        &vfs,
        &vfs.list().unwrap(),
        FileKind::System,
        &m.system.file.unwrap(),
    )
    .unwrap();
    assert_eq!(f.footer.count, 0);
    assert_eq!(
        f.read_body().unwrap(),
        vec![0; 16],
        "replay_from 0, next_txn_id 0"
    );
    assert_eq!(c.next_id(), FileId(2));
    assert!(
        vfs.list()
            .unwrap()
            .iter()
            .all(|n| vfs.durable_content(n).is_some())
    );
    assert!(matches!(
        bootstrap(shared(&vfs)),
        Err(Error::DatabaseExists)
    ));
}

#[test]
fn bootstrap_removes_leftovers_but_not_data() {
    // A completed `<1>.sys`, a torn `MANIFEST-1` and a P0 empty checkpoint are leftovers.
    let vfs = SimVfs::new(1);
    synth_file(&vfs, FileKind::System, FileId(1), 0).unwrap();
    vfs.create(&manifest_name(1))
        .unwrap()
        .append(b"torn")
        .unwrap();
    vfs.create(&checkpoint_name(Timestamp::ZERO)).unwrap();
    assert!(!holds_data(&vfs, &vfs.list().unwrap()).unwrap());
    bootstrap(shared(&vfs)).unwrap();
    assert_eq!(
        vfs.list().unwrap(),
        vec![file_name(FileId(1), FileKind::System), manifest_name(1)]
    );

    // An id-named file above 1 is data (only a checkpoint after a bootstrap writes one).
    for kind in FileKind::ALL {
        let vfs = SimVfs::new(1);
        vfs.create(&file_name(FileId(2), kind)).unwrap();
        assert!(holds_data(&vfs, &vfs.list().unwrap()).unwrap(), "{kind:?}");
        assert!(matches!(
            bootstrap(shared(&vfs)),
            Err(Error::DatabaseExists)
        ));
    }
}

/// A name no interrupted `create` writes is not a leftover. Bootstrap refuses
/// the directory with `DirectoryNotEmpty` naming it, before anything is removed: the foreign
/// file and the leftovers beside it remain, byte for byte.
#[test]
fn bootstrap_refuses_a_foreign_file_and_deletes_nothing() {
    let foreign = [
        "notes.txt",
        // Near misses of the allow-list's shapes.
        "00000000000000000001.tbl",
        "00000000000000000002.sys.tmp",
        "MANIFEST-1",
        "wal-spare-1.spare",
        "wal-00000000000000000001.log.tmp",
    ];
    for name in foreign {
        let vfs = SimVfs::new(1);
        vfs.create(crate::LOCK_FILE).unwrap();
        synth_file(&vfs, FileKind::System, FileId(1), 0).unwrap();
        let mut file = vfs.create(name).unwrap();
        file.append(b"the user's notes").unwrap();
        file.sync().unwrap();
        vfs.sync_dir().unwrap();
        let before: Vec<(String, Vec<u8>)> = vfs
            .list()
            .unwrap()
            .into_iter()
            .map(|n| {
                let data = vfs.open(&n).unwrap().read_all().unwrap();
                (n, data)
            })
            .collect();
        match bootstrap(shared(&vfs)) {
            Err(Error::DirectoryNotEmpty { name: found }) => assert_eq!(found, name),
            Err(e) => panic!("{name}: expected DirectoryNotEmpty, got {e:?}"),
            Ok(_) => panic!("{name}: bootstrap succeeded"),
        }
        let after: Vec<(String, Vec<u8>)> = vfs
            .list()
            .unwrap()
            .into_iter()
            .map(|n| {
                let data = vfs.open(&n).unwrap().read_all().unwrap();
                (n, data)
            })
            .collect();
        assert_eq!(after, before, "{name}: a file changed");
    }
}

/// Every name an interrupted `create` can leave is a leftover, one case per
/// shape of the writers on the create path (none of them writes a temporary name): `LOCK`
/// (kept), `<0>.sys` and `<1>.sys`, a torn manifest, a P0 checkpoint at timestamp 0, a WAL
/// segment without data (torn header, header only), and a spare.
#[test]
fn bootstrap_removes_each_leftover_shape_of_an_interrupted_create() {
    let empty_segment = {
        let vfs = SimVfs::new(1);
        drop(WalWriter::create(shared(&vfs), ts(1), 4096).unwrap());
        vfs.open(&crate::wal::segment_name(ts(1)))
            .unwrap()
            .read_all()
            .unwrap()
    };
    let spare = format!("{}{:020}.spare", crate::wal::SPARE_PREFIX, 3);
    let cases: Vec<(&str, String, Vec<u8>)> = vec![
        ("the lock file", crate::LOCK_FILE.to_owned(), Vec::new()),
        (
            "system file 0",
            file_name(FileId(0), FileKind::System),
            b"torn".to_vec(),
        ),
        (
            "system file 1",
            file_name(FileId(1), FileKind::System),
            b"torn".to_vec(),
        ),
        ("a torn manifest", manifest_name(1), b"torn".to_vec()),
        ("a torn later manifest", manifest_name(7), b"torn".to_vec()),
        (
            "a P0 checkpoint at 0",
            checkpoint_name(Timestamp::ZERO),
            Vec::new(),
        ),
        (
            "a torn segment header",
            crate::wal::segment_name(ts(1)),
            empty_segment[..20].to_vec(),
        ),
        (
            "a header-only segment",
            crate::wal::segment_name(ts(1)),
            empty_segment.clone(),
        ),
        ("a spare", spare, vec![0; 4096]),
    ];
    for (case, name, bytes) in cases {
        let vfs = SimVfs::new(1);
        let mut file = vfs.create(&name).unwrap();
        file.append(&bytes).unwrap();
        file.sync().unwrap();
        vfs.sync_dir().unwrap();
        assert!(!holds_data(&vfs, &vfs.list().unwrap()).unwrap(), "{case}");
        bootstrap(shared(&vfs)).unwrap_or_else(|e| panic!("{case}: {e:?}"));
        let mut expected = vec![file_name(FileId(1), FileKind::System), manifest_name(1)];
        if name == crate::LOCK_FILE {
            expected.insert(1, name.clone());
        }
        assert_eq!(vfs.list().unwrap(), expected, "{case}");
        if name == manifest_name(1) || name == file_name(FileId(1), FileKind::System) {
            assert_ne!(
                vfs.open(&name).unwrap().read_all().unwrap(),
                bytes,
                "{case}: rewritten"
            );
        }
    }
}

/// The lock file is not data (ADR-0038), and neither the bootstrap's leftover
/// removal nor a cleanup deletes it.
#[test]
fn holds_data_ignores_lock() {
    let vfs = SimVfs::new(1);
    vfs.create(crate::LOCK_FILE).unwrap().append(b"").unwrap();
    // With leftovers of an interrupted bootstrap beside it.
    synth_file(&vfs, FileKind::System, FileId(1), 0).unwrap();
    vfs.create(&checkpoint_name(Timestamp::ZERO)).unwrap();
    assert!(!holds_data(&vfs, &vfs.list().unwrap()).unwrap());
    let mut c = bootstrap(shared(&vfs)).unwrap();
    assert_eq!(
        vfs.list().unwrap(),
        vec![
            file_name(FileId(1), FileKind::System),
            crate::LOCK_FILE.to_owned(),
            manifest_name(1)
        ]
    );
    // A checkpoint retiring the system file, and its cleanup, leave the lock file.
    let mut log = Vec::new();
    checkpoint(&mut c, 1, &[], false, &mut log).unwrap();
    assert!(vfs.list().unwrap().contains(&crate::LOCK_FILE.to_owned()));
    assert!(
        !vfs.list().unwrap().contains(&manifest_name(1)),
        "cleanup ran"
    );
    assert!(c.orphans().unwrap().is_empty(), "not an orphan either");
}

#[test]
fn bootstrap_crash_at_every_operation_is_a_database_or_leftovers() {
    let total = {
        let vfs = SimVfs::new(1);
        bootstrap(shared(&vfs)).unwrap();
        vfs.ops()
    };
    for k in 0..total {
        let vfs = SimVfs::new(1);
        vfs.halt_after(k);
        assert!(bootstrap(shared(&vfs)).is_err());
        let crashed = vfs.crash(k);
        let names = crashed.list().unwrap();
        if newest_valid_manifest(&crashed, &names).unwrap().is_some() {
            assert_files_verify(&crashed, &v2(&crashed));
        } else {
            assert!(!holds_data(&crashed, &names).unwrap(), "op {k}");
            bootstrap(shared(&crashed)).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Lease
// ---------------------------------------------------------------------------------------------

#[test]
fn three_leases_of_allocations_write_exactly_three_extension_manifests() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let start = c.current().clone();
    let mut ids = Vec::new();
    for _ in 0..3 * FILE_ID_LEASE {
        ids.push(c.allocate().unwrap().0);
    }
    assert_eq!(
        ids,
        (2..2 + 3 * FILE_ID_LEASE).collect::<Vec<_>>(),
        "dense, never reused"
    );
    assert_eq!(c.stats().lease_extensions, 3);
    assert_eq!(c.stats().installs, 4, "bootstrap + 3 extensions");
    // Each extension is one edit appended to `MANIFEST-1`.
    assert_eq!(c.stats().rolls, 1, "the bootstrap's snapshot only");
    let m = v2(&vfs);
    assert_eq!(m.n, 1);
    assert_eq!(m.next_file_id, FileId(1 + 4 * FILE_ID_LEASE));
    assert!(ids.iter().all(|&id| id < m.next_file_id.0));
    // An extension changes nothing but the lease.
    assert_eq!(
        ManifestV2 {
            n: 1,
            next_file_id: start.next_file_id,
            ..m.clone()
        },
        start
    );
    c.cleanup();
    assert_eq!(
        vfs.list().unwrap(),
        vec![file_name(FileId(1), FileKind::System), manifest_name(1)]
    );
}

#[test]
fn explicit_lease_extension_covers_the_next_ids() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    c.extend_lease(5).unwrap();
    assert_eq!(c.current().next_file_id, FileId(1 + FILE_ID_LEASE + 5));
    // Recovery: allocations start above the lease and above every id on disk.
    synth_file(&vfs, FileKind::Table, FileId(5_000), 0).unwrap();
    let mut r = Checkpointer::recovered(shared(&vfs), v2(&vfs), &vfs.list().unwrap());
    assert_eq!(r.next_id(), FileId(5_001));
    r.extend_lease(10).unwrap();
    assert_eq!(r.current().next_file_id, FileId(5_011));
    // The first install after open rolls, above every listed manifest.
    assert_eq!(r.current().n, 2);
    let before = r.stats().installs;
    for want in 5_001..5_011 {
        assert_eq!(r.allocate().unwrap(), FileId(want));
    }
    assert_eq!(r.stats().installs, before, "within the lease: no manifest");
    assert_eq!(r.allocate().unwrap(), FileId(5_011));
    assert_eq!(r.current().next_file_id, FileId(5_011 + FILE_ID_LEASE));
}

/// Crash at every operation of allocations crossing a lease boundary, with a file written for
/// each id: no file with an unleased id exists, and recovery's first id is above every id on
/// disk (exit criterion 7, lease part).
#[test]
fn lease_extension_crash_at_every_operation() {
    let setup = || {
        let vfs = SimVfs::new(3);
        let mut c = bootstrap(shared(&vfs)).unwrap();
        for _ in 2..FILE_ID_LEASE - 3 {
            c.allocate().unwrap();
        }
        (vfs, c)
    };
    let run = |vfs: &SimVfs, c: &mut Checkpointer| -> Result<()> {
        for _ in 0..8 {
            let id = c.allocate()?;
            synth_file(vfs, FileKind::Table, id, 0)?;
        }
        vfs.sync_dir()
    };
    let (vfs, mut c) = setup();
    let start = vfs.ops();
    run(&vfs, &mut c).unwrap();
    assert_eq!(c.stats().lease_extensions, 1);
    let total = vfs.ops() - start;
    for k in 0..total {
        for seed in [k, k + 1_000] {
            let (vfs, mut c) = setup();
            vfs.halt_after(k);
            assert!(run(&vfs, &mut c).is_err());
            let crashed = vfs.crash(seed);
            let names = crashed.list().unwrap();
            let m = v2(&crashed);
            let highest = highest_file_id(&names).unwrap();
            assert!(
                highest < m.next_file_id,
                "op {k}: {highest:?} not leased by {m:?}"
            );
            let mut r = Checkpointer::recovered(shared(&crashed), m.clone(), &names);
            let first = r.allocate().unwrap();
            assert!(first > highest && first >= m.next_file_id, "op {k}");
            assert!(r.current().next_file_id > first);
            assert!(r.current().n > m.n);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------------------------

#[test]
fn install_checks_entries_and_files_before_writing() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let mut log = Vec::new();
    checkpoint(&mut c, 3, &[0], false, &mut log).unwrap();
    let base = c.current().clone();
    let before = vfs.list().unwrap();
    let reason = |c: &mut Checkpointer, m: ManifestV2| match c.install(m) {
        Err(Error::CheckpointCorrupted { file, reason }) => {
            assert_eq!(file, manifest_name(3));
            reason
        }
        other => panic!("{other:?}"),
    };

    let mut m = base.clone();
    m.tables.insert(
        tid(1),
        TableComponent::FullState(FullStateEntry {
            table: tid(1),
            replay_from: ts(3),
            next_sequence: 0,
            file: None,
        }),
    );
    assert!(reason(&mut c, m).contains("table 1: full-state entry without a file"));

    let mut m = base.clone();
    m.system.file = None;
    assert!(reason(&mut c, m).contains("system entry without a file"));

    let mut m = base.clone();
    m.checkpoint_ts = ts(2);
    m.system.replay_from = ts(2);
    assert!(reason(&mut c, m).contains("below the current"));

    // A file this checkpointer did not allocate (it exists, id inside the lease).
    let foreign = synth_file(&vfs, FileKind::Table, FileId(900), 3).unwrap();
    let mut m = base.clone();
    m.tables.insert(tid(1), full_state(1, 3, foreign));
    assert!(reason(&mut c, m).contains("not allocated by this checkpointer"));

    // An allocated id whose file was never written.
    let id = c.allocate().unwrap();
    let mut m = base.clone();
    m.tables.insert(
        tid(1),
        full_state(
            1,
            3,
            FileRef {
                id,
                len: 52,
                footer_crc: 0,
            },
        ),
    );
    assert!(reason(&mut c, m).contains("missing"));

    // A referenced id with another reference (ids are never reused).
    let mut m = base.clone();
    let TableComponent::FullState(e) = m.tables.get_mut(&tid(0)).unwrap() else {
        unreachable!()
    };
    e.file.as_mut().unwrap().len += 1;
    assert!(reason(&mut c, m).contains("differs"));

    vfs.remove(&file_name(FileId(900), FileKind::Table))
        .unwrap();
    assert_eq!(vfs.list().unwrap(), before, "nothing written");
    assert_eq!(c.current(), &base);
    assert_eq!(c.stats().failed_installs, 0);
}

/// Roll numbers come from a counter seeded by recovery's listing (a torn file
/// numbered 5 there puts the next roll at 6, and cleanup removes it as a known manifest), not
/// from a listing per install.
#[test]
fn checkpoint_numbering_comes_from_the_listing_and_bytes_are_counted() {
    let vfs = SimVfs::new(1);
    bootstrap(shared(&vfs)).unwrap();
    vfs.create(&manifest_name(5))
        .unwrap()
        .append(b"torn")
        .unwrap();
    let names = vfs.list().unwrap();
    let mut c = Checkpointer::recovered(shared(&vfs), v2(&vfs), &names);
    let mut log = Vec::new();
    let before = *c.stats();
    checkpoint(&mut c, 3, &[0, 1], false, &mut log).unwrap();
    // The first allocation's lease extension rolled to 6; a whole-manifest install is a roll.
    assert_eq!(c.current().n, 7);
    let stats = c.stats();
    assert_eq!(stats.system_bytes - before.system_bytes, 56);
    assert_eq!(stats.table_bytes, 2 * 56);
    assert_eq!(stats.installs, 2, "the lease extension and the checkpoint");
    // Carry-forward: only the dirty table's file and the system file are new bytes.
    checkpoint(&mut c, 4, &[1], true, &mut log).unwrap();
    assert_eq!(c.stats().table_bytes, 3 * 56);
    assert_eq!(c.current().tables[&tid(0)].replay_from(), ts(4));
    assert_eq!(
        c.current().tables[&tid(0)].files().next(),
        log[1].tables[&tid(0)].files().next(),
        "the idle table keeps its file"
    );
    // The torn manifest numbered 5 was deleted by cleanup (below the current one).
    assert_exact(&vfs, c.current());
}

#[test]
fn failed_manifest_sync_removes_the_manifest_and_keeps_current() {
    let vfs = SimVfs::new(2);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    vfs.fail_syncs_matching("MANIFEST-");
    let mut log = Vec::new();
    assert!(checkpoint(&mut c, 3, &[0], false, &mut log).is_err());
    assert!(!vfs.list().unwrap().contains(&manifest_name(2)));
    assert_eq!(c.current().n, 1);
    assert!(!c.deletions_suspended());
    assert_eq!(c.stats().failed_installs, 1);
    vfs.clear_faults();
    // The failed attempt's files were retired and are deleted after the next install, which
    // rolls above the failed attempt's number (ADR-0036 decision 5).
    assert_eq!(queued_ids(&c), vec![FileId(2), FileId(3)]);
    checkpoint(&mut c, 4, &[0], false, &mut log).unwrap();
    assert_eq!(c.current().n, 3);
    assert!(queued_ids(&c).is_empty());
    assert_exact(&vfs, c.current());
}

/// Review 13a-2.2: the manifest's `sync_dir` fails and so does its removal. The attempt's
/// files are not deleted, deletions stay suspended until a later install succeeds, and a
/// restart choosing either manifest opens consistently.
#[test]
fn failed_install_whose_removal_fails_strands_its_files() {
    let sim = SimVfs::new(4);
    let vfs = FaultVfs::new(&sim);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let mut log = Vec::new();
    checkpoint(&mut c, 2, &[0], false, &mut log).unwrap();
    vfs.faults().remove_prefix = Some("MANIFEST-".to_owned());
    let previous = c.current().clone();
    let mut created = Vec::new();
    let next = write_synthetic(&mut c, 5, &[0, 1], false, &mut created, &mut log).unwrap();
    // Fail exactly the manifest's `sync_dir` (the writer's succeeded).
    vfs.faults().sync_dir_failures = 1;
    assert!(c.install(next).is_err());
    c.retire_queue().retire_all(created.clone());
    assert!(c.deletions_suspended());
    assert_eq!(c.current(), &previous);
    assert!(
        sim.list().unwrap().contains(&manifest_name(3)),
        "removal failed"
    );

    // Nothing is deleted while suspended.
    let listed = sim.list().unwrap();
    c.cleanup();
    assert_eq!(sim.list().unwrap(), listed);

    // A restart may choose either manifest; both are consistent.
    let mut chosen = BTreeSet::new();
    for seed in 0..16 {
        let crashed = sim.crash(seed);
        let m = v2(&crashed);
        assert_files_verify(&crashed, &m);
        chosen.insert(m.n);
    }
    assert_eq!(chosen, BTreeSet::from([2, 3]));

    // A later install succeeds (numbered above the failed one) and lifts the suspension; the
    // stranded files are left for recovery's orphan scan.
    vfs.faults().remove_prefix = None;
    checkpoint(&mut c, 6, &[0], false, &mut log).unwrap();
    assert_eq!(c.current().n, 4);
    assert!(!c.deletions_suspended());
    let names = sim.list().unwrap();
    for (id, _) in &created {
        assert!(
            names
                .iter()
                .any(|n| parse_file_name(n).is_some_and(|(i, _)| i == *id))
        );
    }
    assert!(!names.contains(&manifest_name(3)), "older manifest deleted");
    assert!(queued_ids(&c).is_empty(), "stranded ids leave the queue");
    assert!(c.remove_orphans().unwrap().is_empty(), "never at runtime");
    let mut r = Checkpointer::recovered(shared(&sim), v2(&sim), &names);
    // Recovery deletes orphans only after its own install made a manifest durable.
    r.extend_lease(1).unwrap();
    r.cleanup();
    let orphans = r.remove_orphans().unwrap();
    assert_eq!(orphans.len(), created.len());
    assert_exact(&sim, r.current());
}

/// Review of items 2–3: the manifest recovery chose may be readable but not durable, so a
/// recovered checkpointer deletes nothing (cleanup or orphan scan) before its first install.
#[test]
fn a_recovered_checkpointer_deletes_nothing_before_its_first_install() {
    let vfs = SimVfs::new(9);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let mut log = Vec::new();
    c.set_segments(segments(&vfs, &[1, 4]));
    checkpoint(&mut c, 2, &[0], false, &mut log).unwrap();
    checkpoint(&mut c, 5, &[0], false, &mut log).unwrap();
    // Garbage every deletion path would remove: an orphan, an older manifest, a `.tmp`, a
    // covered segment and a retired id.
    let list = segments(&vfs, &[6]);
    let orphan = c.allocate().unwrap();
    synth_file(&vfs, FileKind::Table, orphan, 0).unwrap();
    vfs.create(&manifest_name(1)).unwrap();
    vfs.create("checkpoint-00000000000000000001.ckpt.tmp")
        .unwrap();
    vfs.sync_dir().unwrap();
    let names = vfs.list().unwrap();
    let mut r = Checkpointer::recovered(shared(&vfs), v2(&vfs), &names);
    r.set_segments(list);
    r.retire_queue().retire(orphan, FileKind::Table);
    r.cleanup();
    r.remove_leftovers(&names).unwrap();
    assert_eq!(r.remove_orphans().unwrap(), Vec::<String>::new());
    assert_eq!(vfs.list().unwrap(), names, "nothing deleted");
    assert_eq!(r.stats().deleted, 0);
    // At the chosen manifest's timestamp a full-state write is still a no-op (P0 rule).
    let mut files = SyntheticFiles::default();
    assert!(!r.write_with(&wrapper_state(5, 1), &mut files).unwrap());
    // After the first install, both run.
    r.extend_lease(1).unwrap();
    r.cleanup(); // deletes the retired orphan among the rest
    r.remove_leftovers(&names).unwrap(); // the `.tmp` (recovery's listing)
    assert_eq!(r.remove_orphans().unwrap(), Vec::<String>::new());
    assert!(r.stats().deleted >= 4);
    assert_exact(&vfs, r.current());
}

// ---------------------------------------------------------------------------------------------
// Retire queue and cleanup
// ---------------------------------------------------------------------------------------------

#[test]
fn a_failed_remove_keeps_the_file_queued_and_suspends_deletions() {
    let sim = SimVfs::new(5);
    let vfs = FaultVfs::new(&sim);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let mut log = Vec::new();
    checkpoint(&mut c, 2, &[0], false, &mut log).unwrap();
    let old_table = file_name(FileId(3), FileKind::Table);
    vfs.faults().remove_prefix = Some(old_table.clone());
    checkpoint(&mut c, 3, &[0], false, &mut log).unwrap();
    assert!(c.deletions_suspended());
    let mut queued = queued_ids(&c);
    queued.sort();
    // File 2 was removed, but no `sync_dir` followed: it stays queued too.
    assert_eq!(queued, vec![FileId(2), FileId(3)]);
    let names = sim.list().unwrap();
    assert!(names.contains(&old_table));
    // The superseded manifest went first, before any retired file.
    assert!(!names.contains(&manifest_name(2)), "manifests first");

    // Still suspended without an install, even with the fault gone.
    vfs.faults().remove_prefix = None;
    c.cleanup();
    assert_eq!(sim.list().unwrap(), names);
    checkpoint(&mut c, 4, &[], false, &mut log).unwrap();
    assert!(!c.deletions_suspended());
    assert!(queued_ids(&c).is_empty());
    assert_exact(&sim, c.current());
}

#[test]
fn a_failed_sync_dir_keeps_removed_files_queued_until_a_later_cleanup() {
    let sim = SimVfs::new(6);
    let vfs = FaultVfs::new(&sim);
    let mut c = bootstrap(Arc::new(vfs.clone())).unwrap();
    let mut log = Vec::new();
    checkpoint(&mut c, 2, &[0], false, &mut log).unwrap();
    let mut created = Vec::new();
    let previous = c.current().clone();
    let next = write_synthetic(&mut c, 3, &[0], false, &mut created, &mut log).unwrap();
    c.install(next).unwrap();
    c.retire_replaced(&previous);
    vfs.faults().sync_dir_failures = 1;
    c.cleanup();
    assert!(c.deletions_suspended());
    // The manifests' `sync_dir` failed, so no retired file was removed.
    assert_eq!(queued_ids(&c), vec![FileId(2), FileId(3)]);
    assert!(
        sim.list()
            .unwrap()
            .contains(&file_name(FileId(3), FileKind::Table))
    );
    assert!(!sim.list().unwrap().contains(&manifest_name(2)));
    checkpoint(&mut c, 4, &[], false, &mut log).unwrap();
    // "Not found" counts as removed, followed by a sync_dir.
    assert!(queued_ids(&c).is_empty());
    assert_exact(&sim, c.current());
    assert!(
        sim.list()
            .unwrap()
            .iter()
            .all(|n| sim.durable_content(n).is_some())
    );
}

#[test]
fn a_retired_file_the_current_manifest_references_is_kept() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let mut log = Vec::new();
    checkpoint(&mut c, 2, &[0], false, &mut log).unwrap();
    let file = c.current().tables[&tid(0)].files().next().unwrap().1.id;
    c.retire_queue().retire(file, FileKind::Table);
    c.retire_queue().retire(FileId(77), FileKind::Table); // never existed: counts as removed
    c.cleanup();
    assert_eq!(queued_ids(&c), vec![file]);
    assert_exact(&vfs, c.current());
    assert!(!c.deletions_suspended());
    // Once a manifest drops it, the queued id is deleted.
    checkpoint(&mut c, 3, &[0], false, &mut log).unwrap();
    assert!(queued_ids(&c).is_empty());
    assert_exact(&vfs, c.current());
}

#[test]
fn manifests_above_the_chosen_one_survive_the_process() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let mut log = Vec::new();
    checkpoint(&mut c, 2, &[0], false, &mut log).unwrap();
    vfs.create(&manifest_name(3))
        .unwrap()
        .append(b"torn newer manifest")
        .unwrap();
    vfs.sync_dir().unwrap();
    let names = vfs.list().unwrap();
    let m = v2(&vfs);
    assert_eq!(m.n, 2);
    let mut r = Checkpointer::recovered(shared(&vfs), m, &names);
    r.set_kept_manifests([manifest_name(3)]);
    checkpoint(&mut r, 4, &[0], false, &mut log).unwrap();
    checkpoint(&mut r, 5, &[0], false, &mut log).unwrap();
    assert_eq!(
        r.current().n,
        6,
        "numbered above the kept one, after a lease extension"
    );
    let names = vfs.list().unwrap();
    assert!(names.contains(&manifest_name(3)));
    assert!(!names.contains(&manifest_name(2)));
    // The next process does not keep it.
    let mut r2 = Checkpointer::recovered(shared(&vfs), v2(&vfs), &names);
    checkpoint(&mut r2, 6, &[0], false, &mut log).unwrap();
    assert_exact(&vfs, r2.current());
}

#[test]
fn retention_follows_the_oldest_replay_point() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    c.set_segments(segments(&vfs, &[1, 5, 9, 13]));
    let mut log = Vec::new();
    // Table 0 at 4, table 1 and the system at 12; a derived entry holds nothing.
    checkpoint(&mut c, 4, &[0, 1], false, &mut log).unwrap();
    let all = |v: &SimVfs| -> Vec<u64> {
        list_segments(v)
            .unwrap()
            .into_iter()
            .map(|(t, _)| t.get())
            .collect()
    };
    assert_eq!(all(&vfs), vec![5, 9, 13], "segment 1 ends at 4");
    let previous = c.current().clone();
    let mut created = Vec::new();
    let mut next = write_synthetic(&mut c, 12, &[1], false, &mut created, &mut log).unwrap();
    next.derived
        .insert(RepKey::Index(IndexId::ZERO), DerivedState::RebuildRequired);
    c.install(next).unwrap();
    c.retire_replaced(&previous);
    c.cleanup();
    assert_eq!(c.current().min_replay_from(), ts(4));
    assert_eq!(all(&vfs), vec![5, 9, 13], "table 0 still needs segment 5");
    // Same checkpoint_ts with table 0 rewritten at 8: segment 5 (records 5..8) is covered.
    let previous = c.current().clone();
    let mut created = Vec::new();
    let mut next = write_synthetic(&mut c, 12, &[], false, &mut created, &mut log).unwrap();
    let id = c.allocate().unwrap();
    next.tables.insert(
        tid(0),
        full_state(0, 8, synth_file(&vfs, FileKind::Table, id, 8).unwrap()),
    );
    vfs.sync_dir().unwrap();
    c.install(next).unwrap();
    c.retire_replaced(&previous);
    c.cleanup();
    assert_eq!(c.current().min_replay_from(), ts(8));
    assert_eq!(all(&vfs), vec![9, 13]);
    assert_exact(&vfs, c.current());
    // Every component at 13: segment 9 (records 9..12) is covered, the last segment stays.
    checkpoint(&mut c, 13, &[0, 1], false, &mut log).unwrap();
    assert_eq!(all(&vfs), vec![13]);
}

/// A synthetic derived file of `kind` (a kind that is not small, such as a run): header, the tag, a
/// footer of zeros with its last four bytes the CRC of the first 28.
fn synth_derived(vfs: &dyn Vfs, kind: FileKind, id: FileId, tag: u64) -> FileRef {
    if kind.is_small() {
        return synth_file(vfs, kind, id, tag).unwrap();
    }
    let mut footer = [0u8; 32];
    let crc = crate::crc32c(&footer[..28]);
    footer[28..].copy_from_slice(&crc.to_le_bytes());
    let mut f = vfs.create(&file_name(id, kind)).unwrap();
    f.append(&crate::files::encode_header(kind, id)).unwrap();
    f.append(&tag.to_le_bytes()).unwrap();
    f.append(&footer).unwrap();
    f.sync().unwrap();
    FileRef {
        id,
        len: 16 + 8 + 32,
        footer_crc: crc,
    }
}

fn persisted_at(at: u64, file: FileRef) -> DerivedState {
    DerivedState::Persisted(crate::manifest::DerivedEntry {
        replay_from: ts(at),
        file,
    })
}

/// A WAL segment is deleted only when the system, every table and
/// every **persisted** derived component have `replay_from` at or past its last record;
/// `rebuild-required` entries never hold it. Derived files go through the install check, are
/// counted per kind, and are retired and deleted when their entry turns `rebuild-required`.
#[test]
fn persisted_derived_entries_hold_the_wal_and_rebuild_required_ones_do_not() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    c.set_segments(segments(&vfs, &[1, 5, 9, 13]));
    let all = |v: &SimVfs| -> Vec<u64> {
        list_segments(v)
            .unwrap()
            .into_iter()
            .map(|(t, _)| t.get())
            .collect()
    };
    // Index 2 (index files only).
    let p0 = RepKey::Index(IndexId::new(2));
    let i0 = RepKey::Index(IndexId::ZERO);
    let i1 = RepKey::Index(IndexId::new(1));
    let mut log = Vec::new();

    // System and both tables at 12; index 2 persisted at 4, index 1 at 8, index 0
    // rebuild-required.
    let previous = c.current().clone();
    let mut created = Vec::new();
    let mut next = write_synthetic(&mut c, 12, &[0, 1], false, &mut created, &mut log).unwrap();
    let seg_id = c.allocate().unwrap();
    let seg = synth_derived(&vfs, FileKind::Index, seg_id, 4);
    let idx_id = c.allocate().unwrap();
    let idx = synth_derived(&vfs, FileKind::Index, idx_id, 8);
    vfs.sync_dir().unwrap();
    next.derived.insert(p0, persisted_at(4, seg));
    next.derived.insert(i0, DerivedState::RebuildRequired);
    next.derived.insert(i1, persisted_at(8, idx));

    // The install check covers derived files: not allocated here, or allocated but missing.
    let foreign = synth_derived(&vfs, FileKind::Index, FileId(900), 4);
    let mut bad = next.clone();
    bad.derived.insert(p0, persisted_at(4, foreign));
    assert!(matches!(
        c.install(bad),
        Err(Error::CheckpointCorrupted { reason, .. }) if reason.contains("not allocated")
    ));
    vfs.remove(&file_name(FileId(900), FileKind::Index))
        .unwrap();
    let ghost = c.allocate().unwrap();
    let mut bad = next.clone();
    bad.derived.insert(
        i1,
        persisted_at(
            8,
            FileRef {
                id: ghost,
                len: 56,
                footer_crc: 0,
            },
        ),
    );
    assert!(matches!(
        c.install(bad),
        Err(Error::CheckpointCorrupted { reason, .. }) if reason.contains("missing")
    ));

    let before = *c.stats();
    c.install(next).unwrap();
    c.retire_replaced(&previous);
    c.cleanup();
    assert_eq!(
        c.stats().index_bytes - before.index_bytes,
        seg.len + idx.len
    );
    assert_eq!(c.current().min_replay_from(), ts(4));
    assert_eq!(all(&vfs), vec![5, 9, 13], "index 2 holds records 5..");
    assert_exact(&vfs, c.current());

    // A carried file keeps its kind: a table file named by an index entry is refused,
    // although id, length and CRC match.
    let mut bad = c.current().clone();
    let TableComponent::FullState(FullStateEntry {
        file: Some(table_file),
        ..
    }) = bad.tables[&tid(0)]
    else {
        panic!("a full-state table with a file")
    };
    bad.derived.insert(i0, persisted_at(12, table_file));
    assert!(matches!(
        c.install(bad),
        Err(Error::CheckpointCorrupted { reason, .. })
            if reason.contains(&format!("file {} referenced as idx", table_file.id.0))
    ));

    // Index 2 raised to 12 (same file): index 1 at 8 holds segment 9 only.
    let previous = c.current().clone();
    let mut next = previous.clone();
    next.derived.insert(p0, persisted_at(12, seg));
    c.install(next).unwrap();
    c.retire_replaced(&previous);
    c.cleanup();
    assert_eq!(c.current().min_replay_from(), ts(8));
    assert_eq!(all(&vfs), vec![9, 13]);
    assert_exact(&vfs, c.current());

    // Index 1 turns rebuild-required: its file is retired and deleted, and it releases the
    // WAL in the same install's cleanup (exit criterion 4b at log level).
    let previous = c.current().clone();
    let mut next = previous.clone();
    next.derived.insert(i1, DerivedState::RebuildRequired);
    c.install(next).unwrap();
    c.retire_replaced(&previous);
    c.cleanup();
    assert_eq!(c.current().min_replay_from(), ts(12));
    assert_eq!(all(&vfs), vec![13]);
    assert!(
        !vfs.list()
            .unwrap()
            .contains(&file_name(idx_id, FileKind::Index))
    );
    assert_exact(&vfs, c.current());
    // Index 2's file is still referenced; a later rewrite replaces and deletes it.
    let previous = c.current().clone();
    let mut next = previous.clone();
    let seg2_id = c.allocate().unwrap();
    let seg2 = synth_derived(&vfs, FileKind::Index, seg2_id, 12);
    vfs.sync_dir().unwrap();
    next.derived.insert(p0, persisted_at(12, seg2));
    c.install(next).unwrap();
    c.retire_replaced(&previous);
    c.cleanup();
    assert_exact(&vfs, c.current());
    assert!(
        !vfs.list()
            .unwrap()
            .contains(&file_name(seg_id, FileKind::Index))
    );

    // A recovered checkpointer's orphan scan sees derived files: an unreferenced `.idx`
    // below `next_file_id` is an orphan, the referenced one is not.
    let stray = synth_derived(&vfs, FileKind::Index, FileId(seg2_id.0 - 1), 1);
    vfs.sync_dir().unwrap();
    let names = vfs.list().unwrap();
    let r = Checkpointer::recovered(shared(&vfs), v2(&vfs), &names);
    assert_eq!(
        r.orphans().unwrap(),
        vec![file_name(stray.id, FileKind::Index)]
    );
}

// ---------------------------------------------------------------------------------------------
// Full-state wrappers
// ---------------------------------------------------------------------------------------------

/// Synthetic encoders: the system file holds `visible_ts` and `next_txn_id`; a table file the
/// table id, `visible_ts` and the row ids it read.
#[derive(Default)]
struct SyntheticFiles {
    fail_table: Option<TableId>,
}

impl FullStateFiles for SyntheticFiles {
    fn write_system(&mut self, vfs: &dyn Vfs, id: FileId, header: &DurableMeta) -> Result<FileRef> {
        let mut w = SmallFileWriter::create(vfs, FileKind::System, id)?;
        let mut body = Writer::new();
        body.u64(header.visible_ts.get());
        body.u64(header.next_txn_id.get());
        w.append(&body.into_bytes())?;
        w.finish(0)
    }

    fn write_table(
        &mut self,
        vfs: &dyn Vfs,
        id: FileId,
        header: &DurableMeta,
        table: TableId,
        source: &mut dyn CheckpointSource,
    ) -> Result<(FileRef, usize)> {
        let mut w = SmallFileWriter::create(vfs, FileKind::Table, id)?;
        if self.fail_table == Some(table) {
            return Err(Error::Poisoned);
        }
        let mut body = Writer::new();
        body.u32(table.get());
        body.u64(header.visible_ts.get());
        let (mut after, mut count, mut max) = (None, 0, 0);
        loop {
            let chunk = source.next_chunk(table, after)?;
            max = max.max(chunk.rows.len());
            for (row_id, _, _) in &chunk.rows {
                body.u64(row_id.sequence);
                count += 1;
            }
            match chunk.resume_after {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        w.append(&body.into_bytes())?;
        Ok((w.finish(count)?, max))
    }
}

fn wrapper_state(at: u64, rows: u64) -> DurableState {
    let def = |id: u32| TableDef {
        id: tid(id),
        name: format!("t{id}"),
        columns: vec![ColumnDef {
            name: "k".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        }],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(IndexId::new(id)),
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    };
    let mut s = DurableState {
        visible_ts: ts(at),
        ..DurableState::default()
    };
    for t in 0..2 {
        let mut table = TableState::new(def(t), ts(1));
        table.next_sequence = rows + 10;
        for seq in 0..rows {
            let key = Value::Int64(i64::try_from(seq).unwrap());
            table
                .rows
                .insert(RowId::new(seq), (ts(2), Row::new(vec![key])));
        }
        s.tables.insert(tid(t), table);
    }
    s.indexes.insert(
        IndexId::ZERO,
        (
            IndexDef {
                id: IndexId::ZERO,
                name: "i".to_owned(),
                table: tid(0),
                kind: rizzdb_core::IndexKind::Bitmap {
                    columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::ZERO)],
                },
            },
            ts(1),
        ),
    );
    s.indexes.insert(
        IndexId::new(1),
        (
            IndexDef {
                id: IndexId::new(1),
                name: "j".to_owned(),
                table: tid(1),
                kind: rizzdb_core::IndexKind::Bitmap {
                    columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::ZERO)],
                },
            },
            ts(1),
        ),
    );
    s
}

#[test]
fn write_wraps_a_state_as_full_state_components() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let mut files = SyntheticFiles::default();
    let state = wrapper_state(5, 2_500);
    assert!(c.write_with(&state, &mut files).unwrap());
    let m = v2(&vfs);
    assert_eq!(&m, c.current());
    assert_eq!(m.checkpoint_ts, ts(5));
    assert_eq!(m.system.replay_from, ts(5));
    assert_eq!(m.tables.len(), 2);
    for (t, entry) in &m.tables {
        let TableComponent::FullState(e) = entry else {
            panic!("full-state expected")
        };
        assert_eq!(
            (e.table, e.replay_from, e.next_sequence),
            (*t, ts(5), 2_510)
        );
        let f = open_small_file(
            &vfs,
            &vfs.list().unwrap(),
            FileKind::Table,
            &e.file.unwrap(),
        )
        .unwrap();
        assert_eq!(f.footer.count, 2_500);
    }
    assert_eq!(
        m.derived.keys().copied().collect::<Vec<_>>(),
        vec![RepKey::Index(IndexId::ZERO), RepKey::Index(IndexId::new(1))]
    );
    assert!(
        m.derived
            .values()
            .all(|d| *d == DerivedState::RebuildRequired)
    );
    assert_eq!(c.stats().max_buffered, STATE_CHUNK_ROWS);
    assert!(
        !c.write_with(&state, &mut files).unwrap(),
        "no-op at the current checkpoint_ts"
    );
    c.cleanup();
    assert_exact(&vfs, c.current());

    // A later state replaces every file; the replaced ones are retired and deleted.
    let first = m.clone();
    assert!(c.write_with(&wrapper_state(7, 3), &mut files).unwrap());
    c.cleanup();
    let names = vfs.list().unwrap();
    for (k, f) in first.files() {
        assert!(!names.contains(&file_name(f.id, k)));
    }
    assert_exact(&vfs, c.current());
}

#[test]
fn a_failing_wrapper_write_retires_its_files_and_keeps_the_manifest() {
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let before = c.current().clone();
    let mut files = SyntheticFiles {
        fail_table: Some(tid(1)),
    };
    assert_eq!(
        c.write_with(&wrapper_state(5, 3), &mut files),
        Err(Error::Poisoned)
    );
    assert_eq!(c.current(), &before);
    assert_eq!(queued_ids(&c), vec![FileId(2), FileId(3), FileId(4)]);
    c.cleanup();
    assert_exact(&vfs, c.current());
    files.fail_table = None;
    assert!(c.write_with(&wrapper_state(5, 3), &mut files).unwrap());
    assert_eq!(
        c.current().system.file.unwrap().id,
        FileId(5),
        "ids never reused"
    );
}

// ---------------------------------------------------------------------------------------------
// Crash at every operation
// ---------------------------------------------------------------------------------------------

/// Checkpoints of three synthetic tables at different points, crossing a lease boundary:
/// tables not written keep their replay points (so retention follows the oldest).
const STEPS: [(u64, &[u32]); 4] = [(3, &[0, 1]), (6, &[0]), (9, &[0, 2]), (12, &[1])];

fn crash_setup() -> (SimVfs, Checkpointer) {
    let vfs = SimVfs::new(7);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    c.set_segments(segments(&vfs, &[1, 4, 7, 10, 13]));
    // Leave three ids of the lease: the second checkpoint extends it.
    while c.next_id().0 < FILE_ID_LEASE - 2 {
        c.allocate().unwrap();
    }
    (vfs, c)
}

fn crash_scenario(c: &mut Checkpointer, log: &mut Vec<ManifestV2>) -> Result<()> {
    log_current(c, log);
    for (at, dirty) in STEPS {
        checkpoint(c, at, dirty, false, log)?;
    }
    Ok(())
}

/// A recovery of the synthetic database: choose the newest valid manifest, re-persist every
/// component at `at`, and (if no manifest numbered above the chosen one exists) delete the
/// orphans. Returns the chosen manifest and whether a newer one existed.
fn recover(vfs: &SimVfs, at: u64) -> (ManifestV2, bool, Checkpointer) {
    let names = vfs.list().unwrap();
    let chosen = v2(vfs);
    assert_files_verify(vfs, &chosen);
    let kept: Vec<String> = names
        .iter()
        .filter(|n| parse_manifest_name(n).is_some_and(|k| k > chosen.n))
        .cloned()
        .collect();
    let highest = highest_file_id(&names).unwrap();
    assert!(highest < chosen.next_file_id, "every file is leased");
    let mut r = Checkpointer::recovered(shared(vfs), chosen.clone(), &names);
    r.set_segments(SegmentList::new(list_segments(vfs).unwrap()));
    r.set_kept_manifests(kept.clone());
    let all: Vec<u32> = chosen.tables.keys().map(|t| t.get()).collect();
    checkpoint(&mut r, at, &all, false, &mut Vec::new()).unwrap();
    assert!(
        r.current().files().all(|(_, f)| f.id > highest),
        "recovery's ids are above every id on disk"
    );
    if kept.is_empty() {
        r.remove_orphans().unwrap();
        assert_exact(vfs, r.current());
    } else {
        let now = vfs.list().unwrap();
        assert!(
            kept.iter().all(|k| now.contains(k)),
            "kept manifests survive"
        );
    }
    (chosen, !kept.is_empty(), r)
}

/// Exit criterion 7 (checkpointer part) with synthetic components: after a crash at any
/// operation of a sequence of checkpoints (installs, a lease extension, retirements, cleanup),
/// the newest valid manifest is one that was installed or being installed, its files verify,
/// every id-named file is leased, and a second recovery leaves exactly the referenced files,
/// the manifest and the needed segments; with a torn newer manifest the first recovery
/// deletes no orphan.
#[test]
fn checkpoint_crash_at_every_operation() {
    let (vfs, mut c) = crash_setup();
    let mut reference = Vec::new();
    let start = vfs.ops();
    crash_scenario(&mut c, &mut reference).unwrap();
    assert_eq!(c.stats().lease_extensions, 1);
    let total = vfs.ops() - start;
    let (mut newer_seen, mut points) = (0, 0);
    for k in 0..total {
        for seed in [k, k + 10_000] {
            let (vfs, mut c) = crash_setup();
            vfs.halt_after(k);
            let mut log = Vec::new();
            // A halt during the final cleanup is swallowed (cleanup repeats later).
            let _ = crash_scenario(&mut c, &mut log);
            let halted = c.current().n;
            let crashed = vfs.crash(seed);
            let (chosen, newer, _) = recover(&crashed, 20);
            assert!(reference.contains(&chosen), "op {k}: {chosen:?}");
            assert!(chosen.n == halted || chosen.n == halted + 1, "op {k}");
            newer_seen += usize::from(newer);
            points += 1;
            // Second recovery: exact directory.
            let again = crashed.crash(seed);
            let (_, newer2, _) = recover(&again, 21);
            assert!(
                !newer2,
                "op {k}: the first recovery numbered above every manifest"
            );
        }
    }
    assert!(points > 100, "{points} crash points");
    assert!(newer_seen > 0, "a torn newer manifest was exercised");
}

// ---------------------------------------------------------------------------------------------
// The real encoders and `holds_data` (ported from the P0 checkpointer's tests)
// ---------------------------------------------------------------------------------------------

/// A valid one-table state at `1 + rows`: the table created at 1, row `i` put at `2 + i`.
fn valid_state(rows: u64) -> DurableState {
    use crate::record::{
        CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation,
    };
    use rizzdb_core::{CatalogVersion, TxnId};
    let pk = IndexId::ZERO;
    let def = TableDef {
        id: tid(0),
        name: "t".to_owned(),
        columns: vec![ColumnDef {
            name: "k".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        }],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(pk),
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    };
    let pk_index = IndexDef {
        id: pk,
        name: "t_pkey".to_owned(),
        table: tid(0),
        kind: rizzdb_core::IndexKind::Ordered {
            columns: vec![ColumnId::ZERO],
            desc: vec![false],
            unique: true,
        },
    };
    let mut records = vec![Record::Catalog(CatalogRecord {
        commit_ts: ts(1),
        catalog_version: CatalogVersion::new(1),
        change: CatalogChange::CreateTableWithIndexes {
            table: def,
            indexes: vec![pk_index],
        },
    })];
    for i in 0..rows {
        records.push(Record::Commit(CommitRecord {
            commit_ts: ts(2 + i),
            txn_id: TxnId::new(i),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: tid(0),
                row_id: RowId::new(i),
                op: MutationOp::Put(Row::new(vec![Value::Int64(i64::try_from(i).unwrap())])),
            }],
        }));
    }
    crate::testing::model_at(&records, ts(1 + rows)).unwrap()
}

/// A source that returns scripted chunks.
struct Scripted(Vec<Result<RowChunk>>);

impl CheckpointSource for Scripted {
    fn next_chunk(&mut self, _: TableId, _: Option<RowId>) -> Result<RowChunk> {
        if self.0.is_empty() {
            return Ok(RowChunk::default());
        }
        self.0.remove(0)
    }
}

fn scripted_chunk(rows: &[(u64, u64)], resume_after: Option<u64>) -> Result<RowChunk> {
    Ok(RowChunk {
        rows: rows
            .iter()
            .map(|&(seq, at)| {
                let key = Value::Int64(i64::try_from(seq).unwrap());
                (RowId::new(seq), ts(at), Row::new(vec![key]))
            })
            .collect(),
        resume_after: resume_after.map(RowId::new),
    })
}

/// A source breaking the chunk contract fails the real writer before any manifest is written:
/// the previous manifest stays current and the attempt's files are retired.
#[test]
fn the_real_writer_rejects_a_broken_chunk_contract_before_the_manifest() {
    let header = valid_state(4).meta();
    let cases: Vec<Vec<Result<RowChunk>>> = vec![
        vec![scripted_chunk(&[(2, 3), (1, 3)], None)],
        vec![
            scripted_chunk(&[(1, 3)], Some(1)),
            scripted_chunk(&[(1, 3)], None),
        ],
        vec![scripted_chunk(&[(1, 1)], None)],
        vec![scripted_chunk(&[(1, 6)], None)],
        vec![scripted_chunk(&[(4, 3)], Some(2))],
        vec![scripted_chunk(&[], Some(2)), scripted_chunk(&[], Some(2))],
    ];
    for script in cases {
        let vfs = SimVfs::new(1);
        let mut c = bootstrap(shared(&vfs)).unwrap();
        let before = c.current().clone();
        let err = c.write_from(&header, &mut Scripted(script)).unwrap_err();
        assert!(matches!(err, Error::CheckpointCorrupted { .. }), "{err}");
        assert_eq!(c.current(), &before);
        assert!(!queued_ids(&c).is_empty(), "attempt's files retired");
        c.extend_lease(1).unwrap();
        c.cleanup();
        assert_exact(&vfs, c.current());
    }
    // A source error is returned as is.
    let vfs = SimVfs::new(1);
    let mut c = bootstrap(shared(&vfs)).unwrap();
    let failing = Err(Error::Poisoned);
    assert_eq!(
        c.write_from(&header, &mut Scripted(vec![failing])),
        Err(Error::Poisoned)
    );
}

#[test]
fn holds_data_uses_the_segment_salt() {
    use crate::record::{CatalogChange, CatalogRecord, Record};
    use crate::wal::{HEADER_LEN, SegmentHeader, segment_name};
    use rizzdb_core::CatalogVersion;

    let vfs = SimVfs::new(1);
    let mut w = WalWriter::create(shared(&vfs), ts(1), 1 << 20).unwrap();
    w.append(&Record::Catalog(CatalogRecord {
        commit_ts: ts(1),
        catalog_version: CatalogVersion::new(1),
        change: CatalogChange::CreateTable(TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }),
    }))
    .unwrap();
    let name = segment_name(ts(1));
    assert!(holds_data(&vfs, &vfs.list().unwrap()).unwrap());
    let data = vfs.durable_content(&name).unwrap();
    let header = SegmentHeader::parse(&data).unwrap();
    let mut resalted = SegmentHeader::new(header.first_commit_ts, !header.salt).encode();
    resalted.extend_from_slice(&data[HEADER_LEN..]);
    vfs.overwrite(&name, resalted);
    assert!(!holds_data(&vfs, &vfs.list().unwrap()).unwrap());
}

// ---------------------------------------------------------------------------------------------
// The runtime orphan scan over a frozen set
// ---------------------------------------------------------------------------------------------

/// A database with one checkpoint and two orphans (allocated, written, never installed, as a
/// crash after a compaction's outputs leaves them), recovered through `vfs` (over `sim`)
/// without writing a manifest: the recovered checkpointer with recovery's `orphans_kept` frozen
/// (`defer_orphans`), and the orphans' names.
fn quietly_reopened(vfs: Arc<dyn Vfs>, sim: &SimVfs) -> (Checkpointer, Vec<String>) {
    let mut c = bootstrap(shared(sim)).unwrap();
    let mut log = Vec::new();
    checkpoint(&mut c, 2, &[0], false, &mut log).unwrap();
    let mut orphans = Vec::new();
    for _ in 0..2 {
        let id = c.allocate().unwrap();
        synth_file(sim, FileKind::Table, id, 0).unwrap();
        orphans.push(file_name(id, FileKind::Table));
    }
    sim.sync_dir().unwrap();
    drop(c);
    let names = sim.list().unwrap();
    let mut r = Checkpointer::recovered(vfs, v2(sim), &names);
    let kept = r.orphans().unwrap();
    assert_eq!(kept, orphans);
    r.defer_orphans(kept.into_iter().collect());
    (r, orphans)
}

fn reopened(sim: &SimVfs) -> (Checkpointer, Vec<String>) {
    quietly_reopened(shared(sim), sim)
}

fn listed(sim: &SimVfs, name: &str) -> bool {
    sim.list().unwrap().iter().any(|n| n == name)
}

/// Decision log row 22 (fails before): the frozen orphans of a quiet reopen are deleted at the
/// process's first successful install, counted in `runtime_orphans_deleted`.
#[test]
fn frozen_orphans_are_removed_after_the_first_install() {
    let sim = SimVfs::new(41);
    let (mut r, orphans) = reopened(&sim);
    assert!(orphans.iter().all(|o| listed(&sim, o)));
    let mut log = Vec::new();
    checkpoint(&mut r, 3, &[0], false, &mut log).unwrap();
    assert!(
        orphans.iter().all(|o| !listed(&sim, o)),
        "deleted at the install"
    );
    assert_eq!(r.stats().runtime_orphans_deleted, 2);
    assert!(r.deferred_orphans().is_empty());
    assert_exact(&sim, r.current());
}

/// R2-M4: a lease extension writes a manifest without `install`: the frozen names wait.
#[test]
fn extend_lease_does_not_run_the_deferred_scan() {
    let sim = SimVfs::new(42);
    let (mut r, orphans) = reopened(&sim);
    r.extend_lease(3).unwrap();
    assert!(r.is_durable());
    assert!(orphans.iter().all(|o| listed(&sim, o)));
    assert_eq!(r.deferred_orphans().len(), 2);
    let mut log = Vec::new();
    checkpoint(&mut r, 3, &[], false, &mut log).unwrap();
    assert!(orphans.iter().all(|o| !listed(&sim, o)));
}

/// Each frozen name is re-checked at the install: a name the current manifest references, one
/// at or above the id bound, and one that is not id-named are dropped without deletion; the
/// orphans go.
#[test]
fn deferred_scan_rechecks_each_name() {
    let sim = SimVfs::new(43);
    let (mut r, orphans) = reopened(&sim);
    let referenced = file_name(
        r.current().tables[&tid(0)].files().next().unwrap().1.id,
        FileKind::Table,
    );
    let above = file_name(FileId(9_000), FileKind::Table);
    synth_file(&sim, FileKind::Table, FileId(9_000), 0).unwrap();
    sim.create("notes.txt").unwrap();
    sim.sync_dir().unwrap();
    r.defer_orphans([referenced.clone(), above.clone(), "notes.txt".to_owned()].into());
    let mut log = Vec::new();
    checkpoint(&mut r, 3, &[1], false, &mut log).unwrap();
    assert!(orphans.iter().all(|o| !listed(&sim, o)));
    assert_eq!(r.stats().runtime_orphans_deleted, 2);
    assert!(
        listed(&sim, &referenced),
        "table 0's file is still referenced"
    );
    assert!(listed(&sim, &above) && listed(&sim, "notes.txt"));
    assert!(r.deferred_orphans().is_empty(), "dropped, not kept");
    sim.remove(&above).unwrap();
    sim.remove("notes.txt").unwrap();
    assert_exact(&sim, r.current());
}

/// R2-M4: a failed install keeps the set; the next successful install deletes it.
#[test]
fn deferred_scan_survives_a_failed_install() {
    let sim = SimVfs::new(44);
    let vfs = FaultVfs::new(&sim);
    let (mut r, orphans) = quietly_reopened(Arc::new(vfs.clone()), &sim);
    let mut log = Vec::new();
    let mut created = Vec::new();
    let next = write_synthetic(&mut r, 3, &[0], false, &mut created, &mut log).unwrap();
    vfs.faults().sync_dir_failures = 1;
    assert!(r.install(next).is_err());
    r.retire_queue().retire_all(created);
    assert!(orphans.iter().all(|o| listed(&sim, o)));
    assert_eq!(r.deferred_orphans().len(), 2);
    checkpoint(&mut r, 4, &[0], false, &mut log).unwrap();
    assert!(orphans.iter().all(|o| !listed(&sim, o)));
    assert_eq!(r.stats().runtime_orphans_deleted, 2);
}

/// R3-M4, and the review of A1–A2 (M1): a failed remove inside the scan is swallowed:
/// `install` returns `Ok` with the version swapped. The scan is attempted once: the names
/// from the failed one on are dropped (left for the next recovery), and the general deletions
/// are **not** suspended, so under a persistent fault later installs keep deleting old
/// manifests while the name stays on disk, and the next recovery reports it again.
#[test]
fn deferred_scan_drops_names_after_a_failed_remove() {
    let sim = SimVfs::new(45);
    let vfs = FaultVfs::new(&sim);
    let (mut r, orphans) = quietly_reopened(Arc::new(vfs.clone()), &sim);
    vfs.faults().remove_prefix = Some(orphans[1].clone());
    let previous = r.current().clone();
    let mut log = Vec::new();
    let mut created = Vec::new();
    let next = write_synthetic(&mut r, 3, &[0], false, &mut created, &mut log).unwrap();
    r.install(next).expect("the install succeeds");
    assert!(r.current().n > previous.n, "the version is swapped");
    r.retire_replaced(&previous);
    assert!(!r.deletions_suspended(), "general deletions go on");
    assert!(r.deferred_orphans().is_empty(), "attempted once");
    assert!(!listed(&sim, &orphans[0]) && listed(&sim, &orphans[1]));
    assert_eq!(r.stats().runtime_orphans_deleted, 1);
    // Ten more installs under the persistent fault: cleanup keeps deleting old manifests.
    r.cleanup();
    for at in 4..14 {
        checkpoint(&mut r, at, &[0], false, &mut log).unwrap();
    }
    let manifests = sim
        .list()
        .unwrap()
        .iter()
        .filter(|n| parse_manifest_name(n).is_some())
        .count();
    assert_eq!(manifests, 1, "only the current manifest is left");
    assert!(r.stats().deleted > 10);
    assert!(listed(&sim, &orphans[1]));
    assert_eq!(r.stats().runtime_orphans_deleted, 1);
    // The next recovery reports it again.
    let names = sim.list().unwrap();
    let next = Checkpointer::recovered(shared(&sim), v2(&sim), &names);
    assert_eq!(next.orphans().unwrap(), vec![orphans[1].clone()]);
}

/// Review of A1–A2 (M2): with frozen names waiting, `install_for_deferred` installs a copy of
/// the current manifest, which runs the scan; without them it writes nothing.
#[test]
fn install_for_deferred_runs_the_scan_without_other_changes() {
    let sim = SimVfs::new(47);
    let (mut r, orphans) = reopened(&sim);
    let before = r.current().clone();
    r.install_for_deferred().unwrap();
    assert!(orphans.iter().all(|o| !listed(&sim, o)));
    assert_eq!(r.current().n, before.n + 1);
    assert_eq!(r.current().files().count(), before.files().count());
    let n = r.current().n;
    r.install_for_deferred().unwrap();
    assert_eq!(r.current().n, n, "nothing frozen: a no-op");
    assert_exact(&sim, r.current());
}

/// The scan runs once: an unreferenced file below the bound that appears later is not deleted
/// by later installs (only recovery's orphan scan may delete it).
#[test]
fn deferred_scan_runs_once() {
    let sim = SimVfs::new(46);
    let (mut r, _) = reopened(&sim);
    let mut log = Vec::new();
    checkpoint(&mut r, 3, &[0], false, &mut log).unwrap();
    assert_eq!(r.stats().runtime_orphans_deleted, 2);
    let late = file_name(FileId(2), FileKind::Table);
    synth_file(&sim, FileKind::Table, FileId(2), 0).unwrap();
    sim.sync_dir().unwrap();
    checkpoint(&mut r, 4, &[0], false, &mut log).unwrap();
    checkpoint(&mut r, 5, &[0], false, &mut log).unwrap();
    assert!(listed(&sim, &late));
    assert_eq!(r.stats().runtime_orphans_deleted, 2);
}

#[test]
fn u64_max_manifest_file_id_and_mixed_wal_frame_rejected_without_panic() {
    let sim = SimVfs::new(48);
    let _ = reopened(&sim);
    let m = v2(&sim);

    // 1. Orphan MANIFEST-u64::MAX must not panic or wrap next_number to 0.
    let mut names_max_m = sim.list().unwrap();
    names_max_m.push(manifest_name(u64::MAX));
    let mut c_max_m = Checkpointer::recovered(shared(&sim), m.clone(), &names_max_m);
    let res_roll = c_max_m.install(m.clone());
    assert!(
        matches!(
            res_roll,
            Err(rizzdb_core::Error::CheckpointCorrupted { .. })
        ),
        "expected CheckpointCorrupted on u64::MAX manifest roll, got {res_roll:?}"
    );

    // 2. Orphan u64::MAX.run must not panic or wrap FileId allocation to 0.
    let mut names_max_f = sim.list().unwrap();
    names_max_f.push(file_name(FileId(u64::MAX), FileKind::Run));
    let mut c_max_f = Checkpointer::recovered(shared(&sim), m.clone(), &names_max_f);
    let res_alloc = c_max_f.allocate();
    assert!(
        matches!(
            res_alloc,
            Err(rizzdb_core::Error::CheckpointCorrupted { .. })
        ),
        "expected CheckpointCorrupted on u64::MAX FileId allocate, got {res_alloc:?}"
    );

    // 3. Crafted KIND_CATALOG_AND_COMMIT WAL frame with header_ts == u64::MAX must return Err, not panic.
    let mut payload = Vec::new();
    payload.push(1); // FORMAT_VERSION
    payload.push(crate::codec::KIND_CATALOG_AND_COMMIT);
    payload.push(1); // MIXED_KIND_VERSION_1
    payload.extend_from_slice(&u64::MAX.to_le_bytes());
    let cat_bytes = crate::codec::encode_record(&crate::Record::Catalog(crate::CatalogRecord {
        commit_ts: rizzdb_core::Timestamp::new(u64::MAX),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        change: crate::CatalogChange::DropTable {
            table: rizzdb_core::TableId::new(1),
        },
    }));
    let commit_bytes = crate::codec::encode_record(&crate::Record::Commit(crate::CommitRecord {
        txn_id: rizzdb_core::TxnId::new(1),
        commit_ts: rizzdb_core::Timestamp::new(0),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        mutations: Vec::new(),
    }));
    payload.extend_from_slice(&(cat_bytes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&cat_bytes);
    payload.extend_from_slice(&(commit_bytes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&commit_bytes);
    let res_wal = crate::codec::decode_wal_frame(&payload);
    assert!(
        res_wal.is_err(),
        "expected Err on u64::MAX mixed WAL frame, got {res_wal:?}"
    );
}

#[test]
fn file_hold_pins_manifest_across_rollover() {
    let sim = SimVfs::new(9421);
    let (mut c, _) = reopened(&sim);
    let held_n = c.current().n;
    let held_manifest = manifest_name(held_n);
    let hold = c.hold();

    // Force a full manifest rollover (`install` writes MANIFEST-(n+1)) and run cleanup.
    let mut log = Vec::new();
    checkpoint(&mut c, 5, &[0], false, &mut log).unwrap();
    assert!(
        c.current().n > held_n,
        "expected manifest generation to advance past {held_n}"
    );
    assert!(
        sim.exists(&held_manifest).unwrap(),
        "FileHold must pin {held_manifest} across manifest rollover and cleanup"
    );

    // Dropping the hold allows the next cleanup to unlink the superseded manifest.
    drop(hold);
    c.cleanup();
    assert!(
        !sim.exists(&held_manifest).unwrap(),
        "superseded {held_manifest} should be cleaned up once FileHold drops"
    );
}
