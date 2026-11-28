//! The checking `Vfs` (Phase 13b, "Concurrency"; exit criterion 6): the engine wraps its file
//! system in [`CheckedVfs`], which flags every operation inside the commit section (Phase 10's
//! thread-local flag) on a file whose name does not start with `wal-`, and every directory
//! sync there except the one right after a new WAL segment's create (or a spare's rename to it)
//! and header sync. The WAL
//! append, sync and rollover (with its directory sync) are the commit section's only I/O by
//! design (ADR 0003); anything else — a run read, a manifest write — is an engine bug. Debug builds panic;
//! release builds count it (`LsmStats::section_io`, expected 0).
//!
//! Phase 26 (item 26a/0): it also counts every `Vfs::list` call (`LsmStats::vfs_lists`), so
//! exit 1's "no directory listing on an install or cleanup path" can be asserted (item 26a/3).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nexdb_core::Result;
use nexdb_log::{SyncHandle, Vfs, VfsFile, VfsReadFile};

/// Records (release) or panics on (debug) a non-WAL operation inside the commit section.
#[derive(Clone, Debug)]
struct Check {
    counter: Arc<AtomicU64>,
}

/// The counters a [`CheckedVfs`] adds to: commit-section violations and directory listings.
#[derive(Clone, Debug)]
pub(crate) struct VfsCounters {
    /// Non-WAL operations inside the commit section (`LsmStats::section_io`).
    pub section_io: Arc<AtomicU64>,
    /// `Vfs::list` calls (`LsmStats::vfs_lists`; Phase 26 exit 1).
    pub lists: Arc<AtomicU64>,
}

/// Where this thread is in a WAL rollover inside the commit section: a directory sync is
/// allowed only right after a new segment's create and header sync (`wal::new_segment`:
/// create, append the header, sync, `sync_dir`; agent code reviews of items 6 and 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rollover {
    /// No rollover in progress: a directory sync is flagged.
    Idle,
    /// A WAL segment was created (its header may be appended).
    Created,
    /// The new segment's header was synced: the next directory sync is the rollover's.
    Armed,
}

std::thread_local! {
    static ROLLOVER: std::cell::Cell<Rollover> = const { std::cell::Cell::new(Rollover::Idle) };
}

/// Forgets any rollover state (at commit-section entry and exit: a WAL operation of an
/// earlier section never allows a directory sync of a later one).
#[cfg(not(loom))]
pub(crate) fn reset_rollover() {
    ROLLOVER.with(|c| c.set(Rollover::Idle));
}

impl Check {
    /// `name` is the file operated on; `None` is the directory sync.
    fn op(&self, op: &str, name: Option<&str>) {
        if !crate::locks::in_commit_section() {
            return;
        }
        let state = ROLLOVER.with(std::cell::Cell::get);
        let (allowed, next) = match name {
            Some(n) if n.starts_with("wal-") => {
                let next = match (op, state) {
                    // Phase 20: a rollover renames a preallocated spare to the new segment.
                    ("create" | "rename", _) => Rollover::Created,
                    ("append", Rollover::Created) => Rollover::Created,
                    ("sync" | "sync_data", Rollover::Created) => Rollover::Armed,
                    _ => Rollover::Idle,
                };
                (true, next)
            }
            Some(_) => (false, Rollover::Idle),
            None => (state == Rollover::Armed, Rollover::Idle),
        };
        ROLLOVER.with(|c| c.set(next));
        if allowed {
            return;
        }
        self.violation(op, name);
    }

    /// Phase 26 (review of 26b/1–2, N3): an operation that is never a commit-section
    /// operation, whatever its file (`export`, a bulk copy): flagged inside the section, and
    /// the rollover state is left as it is.
    fn never_in_section(&self, op: &str, name: &str) {
        if crate::locks::in_commit_section() {
            self.violation(op, Some(name));
        }
    }

    /// Counts (release) or panics on (debug) a commit-section violation.
    fn violation(&self, op: &str, name: Option<&str>) {
        self.counter.fetch_add(1, Ordering::Relaxed);
        #[cfg(debug_assertions)]
        panic!(
            "engine bug: {op} of {} inside the commit section (only the WAL is written there)",
            name.unwrap_or("the directory, not right after a new WAL segment's header sync")
        );
        #[cfg(not(debug_assertions))]
        let _ = (op, name);
    }
}

/// A `Vfs` that checks the commit section's I/O rule on every operation and every handle.
pub(crate) struct CheckedVfs {
    inner: Arc<dyn Vfs>,
    check: Check,
    lists: Arc<AtomicU64>,
}

impl CheckedVfs {
    /// Wraps `inner`, counting violations and listings in `counters`.
    pub(crate) fn wrap(inner: Arc<dyn Vfs>, counters: VfsCounters) -> Arc<dyn Vfs> {
        Arc::new(Self {
            inner,
            check: Check {
                counter: counters.section_io,
            },
            lists: counters.lists,
        })
    }
}

impl Vfs for CheckedVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.check.op("create", Some(name));
        Ok(Box::new(CheckedFile {
            inner: self.inner.create(name)?,
            name: name.to_owned(),
            check: self.check.clone(),
        }))
    }

    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        self.check.op("create", Some(name));
        Ok(Box::new(CheckedFile {
            inner: self.inner.create_preallocated(name, len)?,
            name: name.to_owned(),
            check: self.check.clone(),
        }))
    }

    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.check.op("open", Some(name));
        Ok(Box::new(CheckedFile {
            inner: self.inner.open(name)?,
            name: name.to_owned(),
            check: self.check.clone(),
        }))
    }

    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        self.check.op("open_read", Some(name));
        Ok(Box::new(CheckedReadFile {
            inner: self.inner.open_read(name)?,
            name: name.to_owned(),
            check: self.check.clone(),
        }))
    }

    fn list(&self) -> Result<Vec<String>> {
        self.check.op("list", Some("the directory listing"));
        self.lists.fetch_add(1, Ordering::Relaxed);
        self.inner.list()
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.check.op("rename", Some(from));
        self.check.op("rename", Some(to));
        self.inner.rename(from, to)
    }

    fn remove(&self, name: &str) -> Result<()> {
        self.check.op("remove", Some(name));
        self.inner.remove(name)
    }

    fn sync_dir(&self) -> Result<()> {
        // The WAL rollover syncs the directory inside the commit section, right after the new
        // segment's header sync; any other directory sync there is a bug.
        self.check.op("sync_dir", None);
        self.inner.sync_dir()
    }

    fn random_u64(&self) -> u64 {
        self.inner.random_u64()
    }

    fn prefers_preallocation(&self) -> bool {
        self.inner.prefers_preallocation()
    }

    /// Forwarded (Phase 26, ADR 0038: required, so this wrapper cannot lose the lock).
    fn lock(&self) -> Result<Box<dyn nexdb_log::VfsLock>> {
        self.check.op("lock", Some(nexdb_log::LOCK_FILE));
        self.inner.lock()
    }

    fn exists(&self, name: &str) -> Result<bool> {
        self.check.op("exists", Some(name));
        self.inner.exists(name)
    }
    fn export(
        &self,
        name: &str,
        len: u64,
        dest: &dyn nexdb_log::Vfs,
        to: &str,
    ) -> nexdb_core::Result<u64> {
        // Never in the commit section, the WAL's included: the export and so every operation
        // of `dest` it makes (Phase 26, review of 26b/1–2, N3; the backup exports outside it).
        self.check.never_in_section("export", name);
        self.inner.export(name, len, dest, to)
    }
}

struct CheckedFile {
    inner: Box<dyn VfsFile>,
    name: String,
    check: Check,
}

impl VfsFile for CheckedFile {
    fn len(&self) -> Result<u64> {
        self.check.op("len", Some(&self.name));
        self.inner.len()
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        self.check.op("read_all", Some(&self.name));
        self.inner.read_all()
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.check.op("read_at", Some(&self.name));
        self.inner.read_at(offset, len)
    }

    fn append(&mut self, data: &[u8]) -> Result<()> {
        self.check.op("append", Some(&self.name));
        self.inner.append(data)
    }

    fn sync(&mut self) -> Result<()> {
        self.check.op("sync", Some(&self.name));
        self.inner.sync()
    }

    fn sync_data(&mut self) -> Result<()> {
        self.check.op("sync_data", Some(&self.name));
        self.inner.sync_data()
    }

    fn sync_handle(&self) -> Result<Box<dyn SyncHandle>> {
        self.check.op("sync_handle", Some(&self.name));
        Ok(Box::new(CheckedSyncHandle {
            inner: self.inner.sync_handle()?,
            name: self.name.clone(),
            check: self.check.clone(),
        }))
    }
}

/// A checked [`SyncHandle`]: its `sync_data` inside the commit section (a drain's own sync) is
/// checked like the file's.
struct CheckedSyncHandle {
    inner: Box<dyn SyncHandle>,
    name: String,
    check: Check,
}

impl SyncHandle for CheckedSyncHandle {
    fn sync_data(&self) -> Result<()> {
        self.check.op("sync_data", Some(&self.name));
        self.inner.sync_data()
    }
}

struct CheckedReadFile {
    inner: Box<dyn VfsReadFile>,
    name: String,
    check: Check,
}

impl VfsReadFile for CheckedReadFile {
    fn len(&self) -> Result<u64> {
        self.check.op("len", Some(&self.name));
        self.inner.len()
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.check.op("read_at", Some(&self.name));
        self.inner.read_at(offset, len)
    }

    fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.check.op("read_at", Some(&self.name));
        self.inner.read_into(offset, buf)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use nexdb_log::SimVfs;

    fn vfs() -> (Arc<dyn Vfs>, Arc<AtomicU64>) {
        let counter = Arc::new(AtomicU64::new(0));
        let counters = VfsCounters {
            section_io: counter.clone(),
            lists: Arc::default(),
        };
        (
            CheckedVfs::wrap(Arc::new(SimVfs::new(1)), counters),
            counter,
        )
    }

    /// Phase 26 (exit 5, ADR 0038): the wrapper forwards the lock and `exists` (required
    /// methods, finding L6): a lock through it excludes one through another wrapper of the same
    /// directory and one on the raw file system, on `SimVfs` and on `StdVfs`; item 26b/2: it
    /// forwards `export` too.
    #[test]
    #[allow(clippy::disallowed_methods)] // the test owns its temporary directory
    fn lock_and_exists_are_forwarded() {
        let wrap = |inner: Arc<dyn Vfs>| {
            CheckedVfs::wrap(
                inner,
                VfsCounters {
                    section_io: Arc::default(),
                    lists: Arc::default(),
                },
            )
        };
        let locked = |r: Result<Box<dyn nexdb_log::VfsLock>>| {
            matches!(r, Err(nexdb_core::Error::DatabaseLocked { .. }))
        };
        let sim = SimVfs::new(1);
        let dir = std::env::temp_dir().join(format!("nexdb-checked-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let raws: [Box<dyn Fn() -> Arc<dyn Vfs>>; 2] = [
            Box::new(move || Arc::new(sim.clone())),
            Box::new({
                let dir = dir.clone();
                move || Arc::new(nexdb_log::StdVfs::new(&dir).unwrap())
            }),
        ];
        for raw in raws {
            let a = wrap(raw());
            let guard = a.lock().unwrap();
            assert!(locked(wrap(raw()).lock()));
            assert!(locked(raw().lock()));
            drop(guard);
            drop(raw().lock().unwrap());
            assert!(!a.exists("x").unwrap());
            drop(a.create("x").unwrap());
            assert!(a.exists("x").unwrap());
            // Phase 26 item 26b/2: `export` too.
            let mut f = a.create("y").unwrap();
            f.append(b"abc").unwrap();
            f.sync().unwrap();
            let dest = SimVfs::new(9);
            let done = a.export("y", 2, &dest, "z");
            assert_eq!(done.unwrap(), 2);
            assert_eq!(dest.open("z").unwrap().read_all().unwrap(), b"ab");
            a.remove("y").unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 26 (item 26a/0): every listing is counted, inside the section or not; no other
    /// operation is.
    #[test]
    fn listings_are_counted() {
        let lists = Arc::new(AtomicU64::new(0));
        let vfs = CheckedVfs::wrap(
            Arc::new(SimVfs::new(1)),
            VfsCounters {
                section_io: Arc::default(),
                lists: lists.clone(),
            },
        );
        let mut f = vfs.create("1.run").unwrap();
        f.append(b"data").unwrap();
        f.sync().unwrap();
        vfs.sync_dir().unwrap();
        assert_eq!(lists.load(Ordering::Relaxed), 0);
        assert_eq!(vfs.list().unwrap(), vec!["1.run".to_owned()]);
        let _ = vfs.list().unwrap();
        assert_eq!(lists.load(Ordering::Relaxed), 2);
    }

    /// Outside the commit section everything is allowed; inside it the WAL is.
    #[test]
    fn the_wal_is_the_commit_sections_only_io() {
        let (vfs, counter) = vfs();
        let mut f = vfs.create("1.run").unwrap();
        f.append(b"data").unwrap();
        f.sync().unwrap();
        {
            let _section = crate::locks::enter_commit_section();
            let mut w = vfs.create("wal-00000000000000000001.log").unwrap();
            w.append(b"frame").unwrap();
            w.sync_data().unwrap();
            vfs.sync_dir().unwrap();
            let _ = vfs.random_u64();
        }
        assert_eq!(
            vfs.open_read("1.run").unwrap().read_at(0, 4).unwrap(),
            b"data"
        );
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    /// The test-only hook of the test plan: reading a run inside the commit section panics in
    /// debug builds (release builds count it).
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "inside the commit section"))]
    fn reading_a_run_in_the_commit_section_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let mut f = vfs.create("1.run").unwrap();
        f.append(b"data").unwrap();
        let handle = vfs.open_read("1.run").unwrap();
        let _section = crate::locks::enter_commit_section();
        let _ = handle.read_at(0, 4);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    /// Phase 26 (review of 26b/1–2, N3): an export inside the commit section is flagged even
    /// of a WAL segment (a bulk copy is never a section operation) and leaves the rollover
    /// state alone: a segment's create and header sync, then an export, still allow the
    /// rollover's directory sync, which is not counted.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "export of wal-"))]
    fn an_export_in_the_commit_section_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let dest = SimVfs::new(3);
        let _section = crate::locks::enter_commit_section();
        let mut w = vfs.create("wal-00000000000000000001.log").unwrap();
        w.append(b"header").unwrap();
        w.sync().unwrap();
        let _ = vfs.export("wal-00000000000000000001.log", 6, &dest, "copy");
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        vfs.sync_dir().unwrap();
        assert_eq!(
            counter.load(Ordering::Relaxed),
            1,
            "the rollover's sync is still allowed"
        );
    }

    /// `read_into` is checked like `read_at`: allowed outside the commit section, reads the
    /// bytes through to the wrapped file.
    #[test]
    fn read_into_reads_through_the_check() {
        let (vfs, counter) = vfs();
        let mut f = vfs.create("1.run").unwrap();
        f.append(b"data").unwrap();
        let mut buf = [0u8; 8];
        let n = vfs
            .open_read("1.run")
            .unwrap()
            .read_into(1, &mut buf)
            .unwrap();
        assert_eq!(&buf[..n], b"ata");
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    /// `read_into` inside the commit section is an engine bug, as `read_at` is.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "inside the commit section"))]
    fn read_into_in_the_commit_section_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let mut f = vfs.create("1.run").unwrap();
        f.append(b"data").unwrap();
        let handle = vfs.open_read("1.run").unwrap();
        let _section = crate::locks::enter_commit_section();
        let _ = handle.read_into(0, &mut [0u8; 4]);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    /// Listing the directory inside the commit section is an engine bug.
    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "list of the directory listing inside the commit section")
    )]
    fn listing_the_directory_in_the_commit_section_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let _section = crate::locks::enter_commit_section();
        let _ = vfs.list();
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    /// A directory sync inside the commit section is allowed only right after a new WAL
    /// segment's create and header sync (the rollover); after an append and sync of an
    /// existing segment it is an engine bug (fails if the rule is removed: no panic).
    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "sync_dir of the directory, not right after a new WAL segment")
    )]
    fn a_directory_sync_not_after_a_new_wal_segment_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let mut old = vfs.create("wal-00000000000000000001.log").unwrap();
        let _section = crate::locks::enter_commit_section();
        let mut w = vfs.create("wal-00000000000000000002.log").unwrap();
        w.append(b"header").unwrap();
        w.sync().unwrap();
        vfs.sync_dir().unwrap(); // the rollover's: allowed
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        old.append(b"frame").unwrap();
        old.sync_data().unwrap();
        vfs.sync_dir().unwrap(); // not after a new segment: flagged
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    /// The rollover state does not survive the commit section: a segment created and synced
    /// in one section allows no directory sync in the next.
    #[test]
    fn the_rollover_state_is_reset_between_sections() {
        let (vfs, counter) = vfs();
        {
            let _section = crate::locks::enter_commit_section();
            let mut w = vfs.create("wal-00000000000000000002.log").unwrap();
            w.sync().unwrap();
        }
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = crate::locks::enter_commit_section();
            vfs.sync_dir().unwrap();
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(flagged, "a later section's directory sync is flagged");
        } else {
            assert_eq!(counter.load(Ordering::Relaxed), 1);
        }
    }

    /// Phase 29c (B1, written before the cut; outcome recorded in the log): entering and
    /// leaving the debug cross-check inside a section resets the rollover state, so a segment
    /// armed before the cross-check allows no directory sync after it.
    #[test]
    fn a_cross_check_inside_a_section_resets_the_rollover_state() {
        let (vfs, counter) = vfs();
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = crate::locks::enter_commit_section();
            let mut w = vfs.create("wal-00000000000000000002.log").unwrap();
            w.append(b"header").unwrap();
            w.sync().unwrap(); // armed
            drop(crate::locks::enter_cross_check());
            vfs.sync_dir().unwrap();
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(
                flagged,
                "the directory sync after the cross-check is flagged"
            );
        } else {
            assert!(!flagged);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    /// Phase 29c (B1, written before the cut; outcome recorded in the log): a panic after a
    /// segment was armed unwinds through the section guard, which resets the rollover state:
    /// the next section's directory sync is flagged.
    #[test]
    fn a_panic_after_arming_leaves_no_rollover_state() {
        let (vfs, counter) = vfs();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = crate::locks::enter_commit_section();
            let mut w = vfs.create("wal-00000000000000000002.log").unwrap();
            w.append(b"header").unwrap();
            w.sync().unwrap(); // armed
            panic!("after arming");
        }));
        assert!(panicked.is_err());
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = crate::locks::enter_commit_section();
            vfs.sync_dir().unwrap();
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(flagged, "the next section's directory sync is flagged");
        } else {
            assert!(!flagged);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }
}
