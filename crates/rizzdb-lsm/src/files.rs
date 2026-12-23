//! Bounded pool of open run files (ADR-0043). A [`RunHandle`] attached with
//! [`RunHandle::with_files`] keeps no file of its own: it reads through a [`RunFiles`], which
//! keeps at most `capacity` run files open and closes the least recently used one when a run it
//! closed is read again (reopened by name: a run file is immutable, and it is deleted only once
//! its last handle drops).
//!
//! Invariants:
//!
//! - **The bound.** The cache holds at most `capacity` files. A read in flight keeps its file
//!   (an `Arc`) until it returns, so the process has at most `capacity` plus the reads in flight
//!   of run files open.
//! - **No I/O under the lock.** A reopen runs outside the mutex; two threads reopening the
//!   same run both open it, and the second keeps the first's file.
//! - **A reopened file is the run's.** Its length must equal the manifest's (`RunRef`); the
//!   handle's open checks (footer, header, meta CRC) ran on the first open.
//! - **Forget on drop.** A handle's drop removes its file from the cache before the run is
//!   retired, so a retired run's file is closed once its last read returns.
//!
//! [`RunHandle`]: crate::RunHandle
//! [`RunHandle::with_files`]: crate::RunHandle::with_files

use std::sync::Arc;

use rizzdb_core::{BlobReader, Result};
use rizzdb_log::blob::VfsBlobReader;
use rizzdb_log::files::{FileId, FileKind};
use rizzdb_log::{FilePool, Vfs, VfsReadFile};

/// The default bound on open run and segment files: well below the usual soft `ulimit -n` of
/// 1024, which the WAL, the manifest and the server's sockets share.
pub const DEFAULT_MAX_OPEN_RUNS: usize = 512;

/// The open run files of an environment, backed by the engine-wide [`FilePool`] (`ADR-0043`,
/// `ADR-0105`).
pub struct RunFiles {
    pool: Arc<FilePool>,
    blob_reader: Arc<dyn BlobReader>,
}

/// [`RunFiles`] counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunFilesStats {
    /// Files open in the shared pool now.
    pub open: usize,
    /// The bound.
    pub capacity: usize,
    /// Reopens of a file the pool had closed.
    pub reopens: u64,
    /// Files the pool closed to stay within its bound.
    pub evictions: u64,
}

impl std::fmt::Debug for RunFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunFiles")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl RunFiles {
    /// A cache over `vfs` keeping at most `capacity` (at least 1) files open.
    pub fn new(vfs: Arc<dyn Vfs>, capacity: usize) -> Self {
        let blob_reader: Arc<dyn BlobReader> = Arc::new(VfsBlobReader::new(Arc::clone(&vfs)));
        Self::with_pool(Arc::new(FilePool::new(vfs, capacity)), blob_reader)
    }

    /// A cache over `vfs` whose out-of-row [`BlobReader`] meters decode buffers through `memory`.
    pub fn with_memory(
        vfs: Arc<dyn Vfs>,
        capacity: usize,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        let blob_reader: Arc<dyn BlobReader> =
            Arc::new(VfsBlobReader::with_memory(Arc::clone(&vfs), memory));
        Self::with_pool(Arc::new(FilePool::new(vfs, capacity)), blob_reader)
    }

    /// Wraps a shared [`FilePool`] so `.run` and `.seg` readers share one global FD cap
    /// (`ADR-0105`).
    pub fn with_pool(pool: Arc<FilePool>, blob_reader: Arc<dyn BlobReader>) -> Self {
        Self { pool, blob_reader }
    }

    /// The underlying shared [`FilePool`] (`ADR-0105`).
    #[must_use]
    pub fn pool(&self) -> &Arc<FilePool> {
        &self.pool
    }

    /// Returns a shared [`BlobReader`] backed by this environment's VFS (`ADR-0089`).
    #[must_use]
    pub fn blob_reader(&self) -> Arc<dyn BlobReader> {
        Arc::clone(&self.blob_reader)
    }

    /// The counters.
    pub fn stats(&self) -> RunFilesStats {
        let s = self.pool.stats();
        RunFilesStats {
            open: s.open,
            capacity: s.capacity,
            reopens: s.reopens,
            evictions: s.evictions,
        }
    }

    /// Adds `file`, just opened and checked by its handle, as run `id`'s file.
    pub(crate) fn insert(&self, id: FileId, file: Arc<dyn VfsReadFile>) {
        self.pool.insert(id, FileKind::Run, file);
    }

    /// Run `id`'s file, reopened (and checked to be `len` bytes) if the pool closed it.
    pub(crate) fn get(&self, id: FileId, len: u64) -> Result<Arc<dyn VfsReadFile>> {
        self.pool.get(id, FileKind::Run, len)
    }

    /// Removes run `id`'s file (its handle dropped).
    pub(crate) fn forget(&self, id: FileId) {
        self.pool.forget(id, FileKind::Run);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::Error;
    use rizzdb_log::SimVfs;
    use rizzdb_log::files::file_name;

    fn files(n: u64) -> (Arc<dyn Vfs>, Vec<FileId>) {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(1));
        let ids: Vec<FileId> = (1..=n).map(FileId).collect();
        for &id in &ids {
            let mut f = vfs.create(&file_name(id, FileKind::Run)).unwrap();
            f.append(&[u8::try_from(id.0).unwrap(); 100]).unwrap();
        }
        (vfs, ids)
    }

    #[test]
    fn keeps_at_most_capacity_open_and_reopens_the_least_recently_used() {
        let (vfs, ids) = files(5);
        let cache = RunFiles::new(vfs, 2);
        for &id in &ids {
            let f = cache.get(id, 100).unwrap();
            assert_eq!(f.read_at(0, 1).unwrap(), [u8::try_from(id.0).unwrap()]);
            assert!(cache.stats().open <= 2);
        }
        let s = cache.stats();
        assert_eq!((s.open, s.reopens, s.evictions), (2, 5, 3));
        // The two most recent stay open: no reopen.
        cache.get(ids[4], 100).unwrap();
        cache.get(ids[3], 100).unwrap();
        assert_eq!(cache.stats().reopens, 5);
        // Touching 4 makes 5 the least recently used: reading 1 closes 5.
        cache.get(ids[3], 100).unwrap();
        cache.get(ids[0], 100).unwrap();
        cache.get(ids[3], 100).unwrap();
        assert_eq!(cache.stats().reopens, 6);
        cache.get(ids[4], 100).unwrap();
        assert_eq!(cache.stats().reopens, 7);
    }

    #[test]
    fn a_reopened_file_of_another_length_is_corrupt_and_forget_closes() {
        let (vfs, ids) = files(2);
        let cache = RunFiles::new(vfs, 1);
        let e = cache.get(ids[0], 99).err().unwrap();
        assert!(matches!(e, Error::StorageCorrupted { .. }), "{e:?}");
        assert_eq!(cache.stats().open, 0);
        cache.get(ids[0], 100).unwrap();
        // A file in use survives its eviction until the reader drops it.
        let held = cache.get(ids[0], 100).unwrap();
        cache.get(ids[1], 100).unwrap();
        assert_eq!(cache.stats().open, 1);
        assert_eq!(held.read_at(0, 1).unwrap(), [1]);
        cache.forget(ids[1]);
        assert_eq!(cache.stats().open, 0);
    }
}
