//! The checking `Vfs` (Phase 13b, "Concurrency"; exit criterion 6): the engine wraps its file
//! system in [`CheckedVfs`], which flags every operation inside the commit section (Phase 10's
//! thread-local flag) on a file whose name does not start with `wal-`. The WAL append, sync
//! and rollover (with its directory sync) are the commit section's only I/O by design (ADR
//! 0003); anything else — a run read, a manifest write — is an engine bug. Debug builds panic;
//! release builds count it (`LsmStats::section_io`, expected 0).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nexdb_core::Result;
use nexdb_log::{Vfs, VfsFile, VfsReadFile};

/// Records (release) or panics on (debug) a non-WAL operation inside the commit section.
#[derive(Clone, Debug)]
struct Check {
    counter: Arc<AtomicU64>,
}

std::thread_local! {
    /// Whether this thread's last checked operation inside the commit section was on a WAL
    /// file: a directory sync is allowed only right after one (the rollover creates the new
    /// segment, writes and syncs its header, then syncs the directory; agent code review of
    /// item 6).
    static LAST_WAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Check {
    /// `name` is the file operated on; `None` is the directory sync.
    fn op(&self, op: &str, name: Option<&str>) {
        if !crate::locks::in_commit_section() {
            return;
        }
        let allowed = match name {
            Some(n) => {
                let wal = n.starts_with("wal-");
                LAST_WAL.with(|c| c.set(wal));
                wal
            }
            None => LAST_WAL.with(std::cell::Cell::get),
        };
        if allowed {
            return;
        }
        self.counter.fetch_add(1, Ordering::Relaxed);
        #[cfg(debug_assertions)]
        panic!(
            "engine bug: {op} of {} inside the commit section (only the WAL is written there)",
            name.unwrap_or("the directory (not after a WAL operation)")
        );
        #[cfg(not(debug_assertions))]
        let _ = op;
    }
}

/// A `Vfs` that checks the commit section's I/O rule on every operation and every handle.
pub(crate) struct CheckedVfs {
    inner: Arc<dyn Vfs>,
    check: Check,
}

impl CheckedVfs {
    /// Wraps `inner`, counting violations in `counter`.
    pub(crate) fn wrap(inner: Arc<dyn Vfs>, counter: Arc<AtomicU64>) -> Arc<dyn Vfs> {
        Arc::new(Self {
            inner,
            check: Check { counter },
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
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use nexdb_log::SimVfs;

    fn vfs() -> (Arc<dyn Vfs>, Arc<AtomicU64>) {
        let counter = Arc::new(AtomicU64::new(0));
        (
            CheckedVfs::wrap(Arc::new(SimVfs::new(1)), counter.clone()),
            counter,
        )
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

    /// A directory sync inside the commit section that does not follow a WAL operation (the
    /// rollover's) is an engine bug.
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "the directory"))]
    fn a_directory_sync_not_after_the_wal_is_an_engine_bug() {
        let (vfs, counter) = vfs();
        let _section = crate::locks::enter_commit_section();
        let mut w = vfs.create("wal-00000000000000000001.log").unwrap();
        w.sync().unwrap();
        vfs.sync_dir().unwrap(); // the rollover's: allowed
        let _ = vfs.list(); // flagged
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        vfs.sync_dir().unwrap(); // not after a WAL operation: flagged
        assert_eq!(counter.load(Ordering::Relaxed), 2);
    }
}
