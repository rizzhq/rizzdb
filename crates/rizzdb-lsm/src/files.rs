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

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rizzdb_core::{BlobReader, Error, Result};
use rizzdb_log::blob::VfsBlobReader;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::{Vfs, VfsReadFile};

/// The default bound on open run files: well below the usual soft `ulimit -n` of 1024, which the
/// WAL, the manifest and the server's sockets share.
pub const DEFAULT_MAX_OPEN_RUNS: usize = 512;

/// The open run files of an environment, at most `capacity` of them ([module docs](self)).
pub struct RunFiles {
    vfs: Arc<dyn Vfs>,
    blob_reader: Arc<dyn BlobReader>,
    capacity: usize,
    state: Mutex<State>,
    opens: AtomicU64,
    closes: AtomicU64,
}

#[derive(Default)]
struct State {
    open: HashMap<FileId, Slot>,
    tick: u64,
}

struct Slot {
    file: Arc<dyn VfsReadFile>,
    used: u64,
}

/// [`RunFiles`] counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunFilesStats {
    /// Run files open in the cache now.
    pub open: usize,
    /// The bound.
    pub capacity: usize,
    /// Reopens of a run the cache had closed.
    pub reopens: u64,
    /// Files the cache closed to stay within its bound.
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
    /// A cache over `vfs` keeping at most `capacity` (at least 1) run files open.
    pub fn new(vfs: Arc<dyn Vfs>, capacity: usize) -> Self {
        Self::with_blob_reader(
            Arc::clone(&vfs),
            capacity,
            Arc::new(VfsBlobReader::new(vfs)),
        )
    }

    /// A cache over `vfs` whose out-of-row [`BlobReader`] meters decode buffers through `memory`.
    pub fn with_memory(
        vfs: Arc<dyn Vfs>,
        capacity: usize,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        Self::with_blob_reader(
            Arc::clone(&vfs),
            capacity,
            Arc::new(VfsBlobReader::with_memory(vfs, memory)),
        )
    }

    fn with_blob_reader(
        vfs: Arc<dyn Vfs>,
        capacity: usize,
        blob_reader: Arc<dyn BlobReader>,
    ) -> Self {
        Self {
            vfs,
            blob_reader,
            capacity: capacity.max(1),
            // lock: leaf (RunFiles open-FD cache)
            state: Mutex::default(),
            opens: AtomicU64::new(0),
            closes: AtomicU64::new(0),
        }
    }

    /// Returns a shared [`BlobReader`] backed by this environment's VFS (`ADR-0089`).
    #[must_use]
    pub fn blob_reader(&self) -> Arc<dyn BlobReader> {
        Arc::clone(&self.blob_reader)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The counters.
    pub fn stats(&self) -> RunFilesStats {
        RunFilesStats {
            open: self.state().open.len(),
            capacity: self.capacity,
            reopens: self.opens.load(Ordering::Relaxed),
            evictions: self.closes.load(Ordering::Relaxed),
        }
    }

    /// Adds `file`, just opened and checked by its handle, as run `id`'s file.
    pub(crate) fn insert(&self, id: FileId, file: Arc<dyn VfsReadFile>) {
        let evicted = {
            let mut s = self.state();
            s.tick += 1;
            let used = s.tick;
            s.open.insert(id, Slot { file, used });
            self.evict(&mut s, id)
        };
        drop(evicted);
    }

    /// Run `id`'s file, reopened (and checked to be `len` bytes) if the cache closed it.
    pub(crate) fn get(&self, id: FileId, len: u64) -> Result<Arc<dyn VfsReadFile>> {
        {
            let mut s = self.state();
            s.tick += 1;
            let tick = s.tick;
            if let Some(slot) = s.open.get_mut(&id) {
                slot.used = tick;
                return Ok(slot.file.clone());
            }
        }
        let name = file_name(id, FileKind::Run);
        let file: Arc<dyn VfsReadFile> = Arc::from(self.vfs.open_read(&name)?);
        let found = file.len()?;
        if found != len {
            return Err(Error::StorageCorrupted {
                file: name,
                offset: 0,
                reason: format!("reopened with length {found}, manifest {len}"),
            });
        }
        self.opens.fetch_add(1, Ordering::Relaxed);
        let (file, evicted) = {
            let mut s = self.state();
            s.tick += 1;
            let used = s.tick;
            let file = match s.open.get_mut(&id) {
                // Another reader reopened it meanwhile: keep theirs (this one closes here).
                Some(slot) => {
                    slot.used = used;
                    slot.file.clone()
                }
                None => {
                    s.open.insert(
                        id,
                        Slot {
                            file: file.clone(),
                            used,
                        },
                    );
                    file
                }
            };
            let evicted = self.evict(&mut s, id);
            (file, evicted)
        };
        drop(evicted);
        Ok(file)
    }

    /// Removes run `id`'s file (its handle dropped).
    pub(crate) fn forget(&self, id: FileId) {
        let slot = self.state().open.remove(&id);
        drop(slot);
    }

    /// Takes the least recently used files other than `keep` out until the cache is within its
    /// bound; the caller drops them after the lock (closing a file is a system call).
    fn evict(&self, s: &mut State, keep: FileId) -> Vec<Slot> {
        let mut out = Vec::new();
        while s.open.len() > self.capacity {
            let Some(victim) = s
                .open
                .iter()
                .filter(|(id, _)| **id != keep)
                .min_by_key(|(_, slot)| slot.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            out.extend(s.open.remove(&victim));
            self.closes.fetch_add(1, Ordering::Relaxed);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_log::SimVfs;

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
