//! The checking `Vfs`: the engine wraps its file system in [`CheckedVfs`], which flags every
//! operation inside the commit section (via the thread-local flag) on a file whose name does
//! not start with `wal-`, and every directory sync there except the one right after a new WAL
//! segment's create (or a spare's rename to it) and header sync. The WAL append, sync and
//! rollover (with its directory sync) are the commit section's only I/O by design (ADR-0003);
//! anything else — a run read, a manifest write — is an engine bug. Debug builds panic;
//! release builds count it (`LsmStats::section_io`, expected 0).
//!
//! It also counts every `Vfs::list` call (`LsmStats::vfs_lists`), so tests can assert that no
//! directory listing runs on an install or cleanup path.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rizzdb_core::Result;
use rizzdb_log::{SyncHandle, Vfs, VfsFile, VfsReadFile};

use rizzdb_sync::locks::{Rollover, rollover, set_rollover};

/// Records (release) or panics on (debug) a non-WAL operation inside the commit section.
#[derive(Clone, Debug)]
struct Check {
    counter: Arc<AtomicU64>,
}

/// The counters a [`CheckedVfs`] adds to: commit-section violations and directory listings.
#[derive(Clone, Debug)]
pub struct VfsCounters {
    /// Non-WAL operations inside the commit section (`LsmStats::section_io`).
    pub section_io: Arc<AtomicU64>,
    /// `Vfs::list` calls (`LsmStats::vfs_lists`).
    pub lists: Arc<AtomicU64>,
}

impl Check {
    /// `name` is the file operated on; `None` is the directory sync.
    fn op(&self, op: &str, name: Option<&str>) {
        if !rizzdb_sync::locks::in_commit_section() {
            return;
        }
        let state = rollover();
        let (allowed, next) = match name {
            Some(n) if n.starts_with("wal-") => {
                let next = match (op, state) {
                    // `new_segment` replacing an existing segment syncs a temp WAL file first,
                    // then renames it into place immediately before `sync_dir`.
                    ("rename", Rollover::Armed) => Rollover::Armed,
                    // A rollover creates a segment or renames an unsynced preallocated spare.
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
        set_rollover(next);
        if allowed {
            return;
        }
        self.violation(op, name);
    }

    /// An operation that is never a commit-section operation, whatever its file (`export`, a
    /// bulk copy): flagged inside the section, and the rollover state is left as it is.
    fn never_in_section(&self, op: &str, name: &str) {
        if rizzdb_sync::locks::in_commit_section() {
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
pub struct CheckedVfs {
    inner: Arc<dyn Vfs>,
    check: Check,
    lists: Arc<AtomicU64>,
}

impl CheckedVfs {
    /// Wraps `inner`, counting violations and listings in `counters`.
    pub fn wrap(inner: Arc<dyn Vfs>, counters: VfsCounters) -> Arc<dyn Vfs> {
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

    fn list_other(&self) -> Result<Vec<String>> {
        self.check.op("list", Some("the directory listing"));
        self.inner.list_other()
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

    /// Forwarded (docs/internals/storage-and-wal.md: required, so this wrapper cannot lose the lock).
    fn lock(&self) -> Result<Box<dyn rizzdb_log::VfsLock>> {
        self.check.op("lock", Some(rizzdb_log::LOCK_FILE));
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
        dest: &dyn rizzdb_log::Vfs,
        to: &str,
    ) -> rizzdb_core::Result<u64> {
        // Never in the commit section, the WAL's included: the export and every operation of
        // `dest` it makes (the backup exports outside it).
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

    fn will_need(&self, offset: u64, len: u64) {
        self.check.op("will_need", Some(&self.name));
        self.inner.will_need(offset, len);
    }

    fn supports_parallel_reads(&self) -> bool {
        self.inner.supports_parallel_reads()
    }

    fn read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        for _ in ranges {
            self.check.op("read_at", Some(&self.name));
        }
        self.inner.read_many(ranges)
    }

    fn read_many_files(
        &self,
        requests: &[(Arc<dyn VfsReadFile>, u64, usize)],
    ) -> Result<Vec<Vec<u8>>> {
        // Inside a commit section, run each target handle's `read_at` on the calling thread so
        // every target `CheckedReadFile` validates its own file name under the caller's TLS
        // commit-section flag (instead of attributing foreign targets to `self.name` or hopping
        // onto `read_pool` worker threads where `in_commit_section()` is false).
        if rizzdb_sync::locks::in_commit_section() {
            let mut out = Vec::with_capacity(requests.len());
            for (file, offset, len) in requests {
                out.push(file.read_at(*offset, *len)?);
            }
            return Ok(out);
        }
        self.inner.read_many_files(requests)
    }

    fn supports_batch_reads(&self) -> bool {
        self.inner.supports_batch_reads()
    }

    fn read_batch_unordered(
        &self,
        ops: &mut [rizzdb_log::IoReadSlot<'_>],
        on_complete: &mut rizzdb_log::IoBatchComplete<'_>,
    ) -> Result<rizzdb_log::IoBatchSummary> {
        if rizzdb_sync::locks::in_commit_section() {
            return rizzdb_log::execute_sequential_batch(ops, on_complete);
        }
        self.inner.read_batch_unordered(ops, on_complete)
    }

    #[cfg(target_os = "linux")]
    fn io_uring_file(&self) -> Option<rizzdb_log::IoUringFileRef<'_>> {
        self.check.op("read_at", Some(&self.name));
        self.inner.io_uring_file()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_log::SimVfs;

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

    /// The wrapper forwards the lock, `exists`, and `export` (docs/internals/storage-and-wal.md): a lock through it
    /// excludes one through another wrapper of the same directory and one on the raw file
    /// system, on `SimVfs` and on `StdVfs`.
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
        let locked = |r: Result<Box<dyn rizzdb_log::VfsLock>>| {
            matches!(r, Err(rizzdb_core::Error::DatabaseLocked { .. }))
        };
        let sim = SimVfs::new(1);
        let dir = std::env::temp_dir().join(format!("rizzdb-checked-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let raws: [Box<dyn Fn() -> Arc<dyn Vfs>>; 2] = [
            Box::new(move || Arc::new(sim.clone())),
            Box::new({
                let dir = dir.clone();
                move || Arc::new(rizzdb_log::StdVfs::new(&dir).unwrap())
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
            // `export` too.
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

    /// Every listing is counted, inside the section or not; no other operation is.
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
            let _section = rizzdb_sync::locks::enter_commit_section();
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

    /// Reading a run inside the commit section panics in debug builds (release builds count
    /// it).
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "inside the commit section"))]
    fn reading_a_run_in_the_commit_section_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let mut f = vfs.create("1.run").unwrap();
        f.append(b"data").unwrap();
        let handle = vfs.open_read("1.run").unwrap();
        let _section = rizzdb_sync::locks::enter_commit_section();
        let _ = handle.read_at(0, 4);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    /// An export inside the commit section is flagged even of a WAL segment (a bulk copy is
    /// never a section operation) and leaves the rollover state alone: a segment's create and
    /// header sync, then an export, still allow the rollover's directory sync, which is not
    /// counted.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "export of wal-"))]
    fn an_export_in_the_commit_section_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let dest = SimVfs::new(3);
        let _section = rizzdb_sync::locks::enter_commit_section();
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
        let _section = rizzdb_sync::locks::enter_commit_section();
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
        let _section = rizzdb_sync::locks::enter_commit_section();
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
        let _section = rizzdb_sync::locks::enter_commit_section();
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
            let _section = rizzdb_sync::locks::enter_commit_section();
            let mut w = vfs.create("wal-00000000000000000002.log").unwrap();
            w.sync().unwrap();
        }
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
            vfs.sync_dir().unwrap();
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(flagged, "a later section's directory sync is flagged");
        } else {
            assert_eq!(counter.load(Ordering::Relaxed), 1);
        }
    }

    /// Entering and leaving the debug cross-check inside a section resets the rollover state,
    /// so a segment armed before the cross-check allows no directory sync after it.
    #[test]
    fn a_cross_check_inside_a_section_resets_the_rollover_state() {
        let (vfs, counter) = vfs();
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
            let mut w = vfs.create("wal-00000000000000000002.log").unwrap();
            w.append(b"header").unwrap();
            w.sync().unwrap(); // armed
            drop(rizzdb_sync::locks::enter_cross_check());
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

    /// A panic after a segment was armed unwinds through the section guard, which resets the
    /// rollover state: the next section's directory sync is flagged.
    #[test]
    fn a_panic_after_arming_leaves_no_rollover_state() {
        let (vfs, counter) = vfs();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
            let mut w = vfs.create("wal-00000000000000000002.log").unwrap();
            w.append(b"header").unwrap();
            w.sync().unwrap(); // armed
            panic!("after arming");
        }));
        assert!(panicked.is_err());
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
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

    #[test]
    fn checked_read_file_forwards_will_need_and_checks_section() {
        use std::sync::Mutex;

        struct SpyReadFile {
            calls: Arc<Mutex<Vec<(u64, u64)>>>,
        }
        impl VfsReadFile for SpyReadFile {
            fn len(&self) -> Result<u64> {
                Ok(16)
            }
            fn read_at(&self, _offset: u64, _len: usize) -> Result<Vec<u8>> {
                Ok(vec![0; 4])
            }
            fn will_need(&self, offset: u64, len: u64) {
                self.calls.lock().unwrap().push((offset, len));
            }
        }
        struct SpyVfs {
            inner: SimVfs,
            calls: Arc<Mutex<Vec<(u64, u64)>>>,
        }
        impl Vfs for SpyVfs {
            fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
                self.inner.create(name)
            }
            fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
                self.inner.open(name)
            }
            fn open_read(&self, _name: &str) -> Result<Box<dyn VfsReadFile>> {
                Ok(Box::new(SpyReadFile {
                    calls: Arc::clone(&self.calls),
                }))
            }
            fn list(&self) -> Result<Vec<String>> {
                self.inner.list()
            }
            fn rename(&self, from: &str, to: &str) -> Result<()> {
                self.inner.rename(from, to)
            }
            fn remove(&self, name: &str) -> Result<()> {
                self.inner.remove(name)
            }
            fn sync_dir(&self) -> Result<()> {
                self.inner.sync_dir()
            }
            fn random_u64(&self) -> u64 {
                self.inner.random_u64()
            }
            fn lock(&self) -> Result<Box<dyn rizzdb_log::VfsLock>> {
                self.inner.lock()
            }
            fn exists(&self, name: &str) -> Result<bool> {
                self.inner.exists(name)
            }
            fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
                self.inner.export(name, len, dest, to)
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let counter = Arc::new(AtomicU64::new(0));
        let vfs = CheckedVfs::wrap(
            Arc::new(SpyVfs {
                inner: SimVfs::new(9),
                calls: Arc::clone(&calls),
            }),
            VfsCounters {
                section_io: Arc::clone(&counter),
                lists: Arc::default(),
            },
        );
        let r = vfs.open_read("000001.run").unwrap();
        r.will_need(4096, 8192);
        assert_eq!(*calls.lock().unwrap(), vec![(4096, 8192)]);

        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
            r.will_need(0, 64);
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(
                flagged,
                "non-WAL will_need inside commit section must panic"
            );
        }
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn checked_read_many_files_checks_each_target_handle_not_receiver() {
        let (vfs, counter) = vfs();
        let mut wal = vfs.create("wal-000001.log").unwrap();
        wal.append(b"WALDATA!").unwrap();
        drop(wal);
        let mut run = vfs.create("000001.run").unwrap();
        run.append(b"RUNDATA!").unwrap();
        drop(run);

        let wal_r: Arc<dyn VfsReadFile> = Arc::from(vfs.open_read("wal-000001.log").unwrap());
        let run_r: Arc<dyn VfsReadFile> = Arc::from(vfs.open_read("000001.run").unwrap());

        // Outside commit section: multi-file batch reads work cleanly.
        let batch = wal_r
            .read_many_files(&[(wal_r.clone(), 0, 3), (run_r.clone(), 0, 3)])
            .unwrap();
        assert_eq!(batch, vec![b"WAL".to_vec(), b"RUN".to_vec()]);
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Inside commit section: receiver is `run_r`, target is `wal_r` -> allowed!
        {
            let _section = rizzdb_sync::locks::enter_commit_section();
            let got = run_r.read_many_files(&[(wal_r.clone(), 0, 3)]).unwrap();
            assert_eq!(got, vec![b"WAL".to_vec()]);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Inside commit section: receiver is `wal_r`, target is `run_r` -> MUST flag!
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
            let _ = wal_r.read_many_files(&[(run_r.clone(), 0, 3)]);
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(
                flagged,
                "reading a non-WAL target handle via a WAL receiver's read_many_files must fail"
            );
        }
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn checked_read_batch_unordered_checks_each_target_handle_not_receiver() {
        use rizzdb_log::IoReadSlot;
        use std::ops::ControlFlow;

        let (vfs, counter) = vfs();
        let mut wal = vfs.create("wal-000001.log").unwrap();
        wal.append(b"WALDATA!").unwrap();
        drop(wal);
        let mut run = vfs.create("000001.run").unwrap();
        run.append(b"RUNDATA!").unwrap();
        drop(run);

        let wal_r = vfs.open_read("wal-000001.log").unwrap();
        let run_r = vfs.open_read("000001.run").unwrap();

        // Outside commit section: multi-file batch reads work cleanly.
        let mut b0 = [0u8; 3];
        let mut b1 = [0u8; 3];
        let mut slots = [
            IoReadSlot::new(&*wal_r, 0, &mut b0),
            IoReadSlot::new(&*run_r, 0, &mut b1),
        ];
        let mut got = [Vec::new(), Vec::new()];
        let sum = wal_r
            .read_batch_unordered(&mut slots, &mut |i, res| {
                got[i] = res.unwrap().to_vec();
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(sum.completed, 2);
        assert_eq!(got, [b"WAL".to_vec(), b"RUN".to_vec()]);
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Inside commit section: receiver is `run_r`, target is `wal_r` -> allowed!
        {
            let _section = rizzdb_sync::locks::enter_commit_section();
            let mut b = [0u8; 3];
            let mut slots = [IoReadSlot::new(&*wal_r, 0, &mut b)];
            let mut out = Vec::new();
            let sum = run_r
                .read_batch_unordered(&mut slots, &mut |_, res| {
                    out = res.unwrap().to_vec();
                    ControlFlow::Continue(())
                })
                .unwrap();
            assert_eq!(sum.completed, 1);
            assert_eq!(out, b"WAL");
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Inside commit section: receiver is `wal_r`, target is `run_r` -> MUST flag!
        let flagged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
            let mut b = [0u8; 3];
            let mut slots = [IoReadSlot::new(&*run_r, 0, &mut b)];
            let _ = wal_r.read_batch_unordered(&mut slots, &mut |_, _| ControlFlow::Continue(()));
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(
                flagged,
                "reading a non-WAL target handle via a WAL receiver's read_batch_unordered must fail"
            );
        }
        assert_eq!(counter.load(Ordering::Relaxed), 1);

        // Zero-length slot on a non-WAL target inside a commit section must ALSO flag!
        let flagged_empty = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _section = rizzdb_sync::locks::enter_commit_section();
            let mut empty = [];
            let mut slots = [IoReadSlot::new(&*run_r, 0, &mut empty)];
            let _ = wal_r.read_batch_unordered(&mut slots, &mut |_, _| ControlFlow::Continue(()));
        }))
        .is_err();
        if cfg!(debug_assertions) {
            assert!(
                flagged_empty,
                "zero-length non-WAL target read_batch_unordered inside commit section must fail"
            );
        }
        assert_eq!(counter.load(Ordering::Relaxed), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn checked_vfs_over_std_vfs_uses_io_uring_and_checks_once_per_op() {
        use rizzdb_log::{IoReadSlot, StdVfs, io_uring_available};
        use std::ops::ControlFlow;

        #[allow(clippy::disallowed_methods)]
        fn remove_dir(dir: &std::path::Path) {
            let _ = std::fs::remove_dir_all(dir);
        }

        let dir =
            std::env::temp_dir().join(format!("rizzdb-checked-io-uring-{}", std::process::id()));
        remove_dir(&dir);
        let counter = Arc::new(AtomicU64::new(0));
        let counters = VfsCounters {
            section_io: counter.clone(),
            lists: Arc::default(),
        };
        let vfs = CheckedVfs::wrap(Arc::new(StdVfs::new(&dir).unwrap()), counters);
        let mut f = vfs.create("000001.run").unwrap();
        f.append(b"0123456789abcdef").unwrap();
        f.sync().unwrap();
        drop(f);

        let r = vfs.open_read("000001.run").unwrap();
        let mut b0 = [0u8; 4];
        let mut b1 = [0u8; 4];
        let mut slots = [
            IoReadSlot::new(&*r, 0, &mut b0),
            IoReadSlot::new(&*r, 8, &mut b1),
        ];
        let mut out = [Vec::new(), Vec::new()];
        let sum = r
            .read_batch_unordered(&mut slots, &mut |i, res| {
                out[i] = res.unwrap().to_vec();
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(sum.completed, 2);
        assert_eq!(out, [b"0123".to_vec(), b"89ab".to_vec()]);
        if io_uring_available() {
            assert!(
                sum.used_io_uring,
                "CheckedVfs over StdVfs should use io_uring"
            );
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        drop(r);
        remove_dir(&dir);
    }
}
