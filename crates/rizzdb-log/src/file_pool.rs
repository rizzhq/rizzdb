//! Unified bounded file-descriptor pool shared across `.run` and `.seg` files (`ADR-0106`).
//!
//! Modeled on Pebble's `fileCache` (`refs/pebble/file_cache.go`) and RocksDB's `TableCache`
//! (`refs/rocksdb/db/table_cache.cc`):
//! - Keyed by `(FileId, FileKind)` so LSM runs and derived-index segments share one global FD cap.
//! - Sharded into `min(capacity, 16)` shards whose individual capacities sum strictly to `capacity`,
//!   each maintaining an $O(1)$ intrusive doubly-linked LRU list.
//! - Concurrent misses on the same file coalesce via per-shard singleflight waiters (`Condvar`)
//!   while `Vfs::open_read` and `file.len()` execute outside the shard mutex.
//! - Evicted and forgotten `Arc<dyn VfsReadFile>` handles are always dropped outside locks.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};

use rizzdb_core::{Error, Result};

use crate::files::{FileId, FileKind, file_name};
use crate::sync::{AtomicU64, AtomicUsize, Condvar, Mutex, MutexGuard, Ordering};
use crate::vfs::{Vfs, VfsReadFile};

/// Maximum shard count (power of two; caps lock contention without inflating tiny test budgets).
const MAX_SHARDS: usize = 16;

/// Composite key identifying one pooled read file in [`FilePool`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FileKey {
    Typed { id: FileId, kind: FileKind },
    Named(Arc<str>),
}

impl FileKey {
    #[inline]
    fn shard_index(&self, num_shards: usize) -> usize {
        // SplitMix64-style mix so sequential IDs and spill filenames spread evenly across shards.
        let mut x = match self {
            Self::Typed { id, kind } => id.0 ^ ((*kind as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            Self::Named(name) => {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for &b in name.as_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                h
            }
        };
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        (x as usize) % num_shards
    }

    fn vfs_name(&self) -> String {
        match self {
            Self::Typed { id, kind } => file_name(*id, *kind),
            Self::Named(name) => name.to_string(),
        }
    }
}

/// [`FilePool`] counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilePoolStats {
    /// Files currently open in the pool.
    pub open: usize,
    /// Configured capacity bound.
    pub capacity: usize,
    /// Number of cold reopens performed on miss.
    pub reopens: u64,
    /// Number of files closed to stay within `capacity`.
    pub evictions: u64,
    /// Cache hits (including singleflight follower coalesces).
    pub hits: u64,
    /// Cache misses that initiated a reopen.
    pub misses: u64,
}

#[derive(Clone)]
enum ReopenError {
    Corrupted {
        file: String,
        reason: String,
    },
    Io {
        op: &'static str,
        file: String,
        message: String,
    },
}

impl ReopenError {
    fn from_error(err: &Error) -> Self {
        match err {
            Error::StorageCorrupted { file, reason, .. } => Self::Corrupted {
                file: file.clone(),
                reason: reason.clone(),
            },
            Error::Io { op, file, message } => Self::Io {
                op,
                file: file.clone(),
                message: message.clone(),
            },
            other => Self::Io {
                op: "open_read",
                file: String::new(),
                message: other.to_string(),
            },
        }
    }

    fn into_error(self) -> Error {
        match self {
            Self::Corrupted { file, reason } => Error::StorageCorrupted {
                file,
                offset: 0,
                reason,
            },
            Self::Io { op, file, message } => Error::Io { op, file, message },
        }
    }
}

enum InflightState {
    Pending,
    Ready(Arc<dyn VfsReadFile>),
    Failed(ReopenError),
    Cancelled,
}

struct Inflight {
    // lock: leaf (FilePool singleflight waiter)
    state: Mutex<InflightState>,
    cv: Condvar,
}

impl Inflight {
    fn new() -> Self {
        Self {
            // lock: leaf (FilePool singleflight waiter)
            state: Mutex::new(InflightState::Pending),
            cv: Condvar::new(),
        }
    }

    fn complete(&self, next: InflightState) {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *g = next;
        self.cv.notify_all();
    }

    fn wait(&self) -> Option<Result<Arc<dyn VfsReadFile>>> {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match &*g {
                InflightState::Pending => {
                    g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
                }
                InflightState::Ready(f) => return Some(Ok(Arc::clone(f))),
                InflightState::Failed(err) => return Some(Err(err.clone().into_error())),
                InflightState::Cancelled => return None,
            }
        }
    }
}

struct Node {
    key: FileKey,
    file: Arc<dyn VfsReadFile>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// O(1) intrusive doubly-linked LRU map backed by a `Vec` slab (zero `unsafe`).
#[derive(Default)]
struct LruMap {
    map: HashMap<FileKey, usize>,
    nodes: Vec<Option<Node>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl LruMap {
    fn get_and_promote(&mut self, key: &FileKey) -> Option<Arc<dyn VfsReadFile>> {
        let &idx = self.map.get(key)?;
        self.promote(idx);
        Some(Arc::clone(
            &self.nodes[idx].as_ref().expect("live node").file,
        ))
    }

    /// Inserts or replaces `key`, returning `(was_new, replaced_file)`.
    fn insert(
        &mut self,
        key: FileKey,
        file: Arc<dyn VfsReadFile>,
    ) -> (bool, Option<Arc<dyn VfsReadFile>>) {
        if let Some(&idx) = self.map.get(&key) {
            let old =
                std::mem::replace(&mut self.nodes[idx].as_mut().expect("live node").file, file);
            self.promote(idx);
            return (false, Some(old));
        }
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(Node {
                key: key.clone(),
                file,
                prev: None,
                next: None,
            });
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(Node {
                key: key.clone(),
                file,
                prev: None,
                next: None,
            }));
            slot
        };
        self.map.insert(key, idx);
        self.attach_head(idx);
        (true, None)
    }

    fn remove(&mut self, key: &FileKey) -> Option<Arc<dyn VfsReadFile>> {
        let idx = self.map.remove(key)?;
        self.detach(idx);
        let node = self.nodes[idx].take().expect("live node");
        self.free.push(idx);
        Some(node.file)
    }

    fn evict_to(&mut self, capacity: usize, keep: &FileKey) -> Vec<Arc<dyn VfsReadFile>> {
        let mut evicted = Vec::new();
        while self.map.len() > capacity {
            let victim = match self.tail {
                Some(t) => {
                    let t_node = self.nodes[t].as_ref().expect("live tail");
                    if &t_node.key == keep {
                        match t_node.prev {
                            Some(p) => p,
                            None => break,
                        }
                    } else {
                        t
                    }
                }
                None => break,
            };
            let node = self.nodes[victim].take().expect("live victim");
            self.map.remove(&node.key);
            self.detach_detached(victim, node.prev, node.next);
            self.free.push(victim);
            evicted.push(node.file);
        }
        evicted
    }

    fn detach_detached(&mut self, _idx: usize, prev: Option<usize>, next: Option<usize>) {
        match prev {
            Some(p) => self.nodes[p].as_mut().expect("live prev").next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.nodes[n].as_mut().expect("live next").prev = prev,
            None => self.tail = prev,
        }
    }

    fn promote(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.detach(idx);
        self.attach_head(idx);
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = {
            let n = self.nodes[idx].as_mut().expect("live node");
            (n.prev.take(), n.next.take())
        };
        match prev {
            Some(p) => self.nodes[p].as_mut().expect("live prev").next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.nodes[n].as_mut().expect("live next").prev = prev,
            None => self.tail = prev,
        }
    }

    fn attach_head(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let n = self.nodes[idx].as_mut().expect("live node");
            n.prev = None;
            n.next = old_head;
        }
        match old_head {
            Some(h) => self.nodes[h].as_mut().expect("live head").prev = Some(idx),
            None => self.tail = Some(idx),
        }
        self.head = Some(idx);
    }
}

#[derive(Default)]
struct ShardState {
    lru: LruMap,
    inflight: HashMap<FileKey, Arc<Inflight>>,
}

struct Shard {
    capacity: usize,
    // lock: leaf (FilePool shard LRU + singleflight map)
    state: Mutex<ShardState>,
}

impl Shard {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            // lock: leaf (FilePool shard LRU + singleflight map)
            state: Mutex::new(ShardState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ShardState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Panic-safe drop guard ensuring a singleflight leader always cleans up its entry and wakes
/// waiting followers even if `Vfs::open_read` panics.
struct LeaderGuard<'a> {
    shard: &'a Shard,
    key: FileKey,
    inflight: Arc<Inflight>,
    finished: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            {
                let mut s = self.shard.lock();
                if let Some(cur) = s.inflight.get(&self.key)
                    && Arc::ptr_eq(cur, &self.inflight)
                {
                    s.inflight.remove(&self.key);
                }
            }
            self.inflight.complete(InflightState::Cancelled);
        }
    }
}

/// Unified bounded pool of open immutable read files (`.run`, `.seg`, etc.; `ADR-0106`).
pub struct FilePool {
    vfs: Arc<dyn Vfs>,
    capacity: usize,
    shards: Vec<Shard>,
    open_count: AtomicUsize,
    reopens: AtomicU64,
    evictions: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl std::fmt::Debug for FilePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilePool")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl FilePool {
    /// Creates a new `FilePool` over `vfs` keeping at most `capacity` (at least 1) files open.
    #[must_use]
    pub fn new(vfs: Arc<dyn Vfs>, capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let num_shards = (capacity / 4).clamp(1, MAX_SHARDS);
        let base = capacity / num_shards;
        let rem = capacity % num_shards;
        let shards = (0..num_shards)
            .map(|i| Shard::new(base + usize::from(i < rem)))
            .collect();
        Self {
            vfs,
            capacity,
            shards,
            open_count: AtomicUsize::new(0),
            reopens: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Underlying VFS backing this pool.
    #[must_use]
    pub fn vfs(&self) -> &Arc<dyn Vfs> {
        &self.vfs
    }

    /// Snapshot of pool counters.
    #[must_use]
    pub fn stats(&self) -> FilePoolStats {
        FilePoolStats {
            open: self.open_count.load(Ordering::Relaxed),
            capacity: self.capacity,
            reopens: self.reopens.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    /// Inserts an already-opened, validated `file` for `(id, kind)`, evicting LRU handles if
    /// needed (outside the shard lock).
    pub fn insert(&self, id: FileId, kind: FileKind, file: Arc<dyn VfsReadFile>) {
        let key = FileKey::Typed { id, kind };
        let shard = &self.shards[key.shard_index(self.shards.len())];
        let (replaced, evicted) = {
            let mut s = shard.lock();
            let (was_new, replaced) = s.lru.insert(key.clone(), file);
            let evicted = s.lru.evict_to(shard.capacity, &key);
            let added = usize::from(was_new);
            if added > evicted.len() {
                self.open_count
                    .fetch_add(added - evicted.len(), Ordering::Relaxed);
            } else if evicted.len() > added {
                self.open_count
                    .fetch_sub(evicted.len() - added, Ordering::Relaxed);
            }
            if !evicted.is_empty() {
                self.evictions
                    .fetch_add(evicted.len() as u64, Ordering::Relaxed);
            }
            (replaced, evicted)
        };
        drop(replaced);
        drop(evicted);
    }

    /// Returns `(id, kind)`'s open file handle, performing a singleflight reopen (and verifying
    /// `file.len() == expected_len`) on cache miss.
    pub fn get(
        &self,
        id: FileId,
        kind: FileKind,
        expected_len: u64,
    ) -> Result<Arc<dyn VfsReadFile>> {
        self.get_key(FileKey::Typed { id, kind }, Some(expected_len))
    }

    /// Returns `(id, kind)`'s open file handle without requiring a manifest length check (used by
    /// out-of-row `.blb` readers whose `BlobRef` carries record bounds rather than total file len).
    pub fn get_unverified_len(&self, id: FileId, kind: FileKind) -> Result<Arc<dyn VfsReadFile>> {
        self.get_key(FileKey::Typed { id, kind }, None)
    }

    /// Returns the open read handle for an arbitrary VFS filename (e.g. `txn-spill-*.tmp`) through
    /// the shared FD pool (`ADR-0106`). Call [`Self::forget_named`] before removing the file.
    pub fn get_named(&self, name: &str) -> Result<Arc<dyn VfsReadFile>> {
        self.get_key(FileKey::Named(Arc::from(name)), None)
    }

    fn get_key(&self, key: FileKey, expected_len: Option<u64>) -> Result<Arc<dyn VfsReadFile>> {
        let shard = &self.shards[key.shard_index(self.shards.len())];

        loop {
            let role = {
                let mut s = shard.lock();
                if let Some(f) = s.lru.get_and_promote(&key) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(f);
                }
                if let Some(waiter) = s.inflight.get(&key) {
                    Err(Arc::clone(waiter))
                } else {
                    let inflight = Arc::new(Inflight::new());
                    s.inflight.insert(key.clone(), Arc::clone(&inflight));
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    Ok(inflight)
                }
            };

            let inflight = match role {
                Err(waiter) => match waiter.wait() {
                    Some(Ok(file)) => {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        return Ok(file);
                    }
                    Some(Err(err)) => return Err(err),
                    None => continue,
                },
                Ok(inflight) => inflight,
            };

            let mut guard = LeaderGuard {
                shard,
                key: key.clone(),
                inflight: Arc::clone(&inflight),
                finished: false,
            };

            let opened = self.reopen_file(&key, expected_len);
            match opened {
                Ok(file) => {
                    self.reopens.fetch_add(1, Ordering::Relaxed);
                    let (replaced, evicted) = {
                        let mut s = shard.lock();
                        let still_live = s
                            .inflight
                            .get(&key)
                            .is_some_and(|cur| Arc::ptr_eq(cur, &inflight));
                        if still_live {
                            s.inflight.remove(&key);
                            let (was_new, replaced) = s.lru.insert(key.clone(), Arc::clone(&file));
                            let evicted = s.lru.evict_to(shard.capacity, &key);
                            let added = usize::from(was_new);
                            if added > evicted.len() {
                                self.open_count
                                    .fetch_add(added - evicted.len(), Ordering::Relaxed);
                            } else if evicted.len() > added {
                                self.open_count
                                    .fetch_sub(evicted.len() - added, Ordering::Relaxed);
                            }
                            if !evicted.is_empty() {
                                self.evictions
                                    .fetch_add(evicted.len() as u64, Ordering::Relaxed);
                            }
                            (replaced, evicted)
                        } else {
                            // `forget` ran while this reopen was in flight: do not re-cache a
                            // retired handle.
                            (None, Vec::new())
                        }
                    };
                    inflight.complete(InflightState::Ready(Arc::clone(&file)));
                    guard.finished = true;
                    drop(replaced);
                    drop(evicted);
                    return Ok(file);
                }
                Err(err) => {
                    let cloned = ReopenError::from_error(&err);
                    {
                        let mut s = shard.lock();
                        if let Some(cur) = s.inflight.get(&key)
                            && Arc::ptr_eq(cur, &inflight)
                        {
                            s.inflight.remove(&key);
                        }
                    }
                    inflight.complete(InflightState::Failed(cloned));
                    guard.finished = true;
                    return Err(err);
                }
            }
        }
    }

    fn reopen_file(
        &self,
        key: &FileKey,
        expected_len: Option<u64>,
    ) -> Result<Arc<dyn VfsReadFile>> {
        let name = key.vfs_name();
        let file: Arc<dyn VfsReadFile> = Arc::from(self.vfs.open_read(&name)?);
        if let Some(expected_len) = expected_len {
            let found = file.len()?;
            if found != expected_len {
                return Err(Error::StorageCorrupted {
                    file: name,
                    offset: 0,
                    reason: format!("reopened with length {found}, manifest {expected_len}"),
                });
            }
        }
        Ok(file)
    }

    /// Removes `(id, kind)` from the pool (and suppresses caching of any in-flight reopen for it)
    /// and closes its cached handle outside the lock.
    pub fn forget(&self, id: FileId, kind: FileKind) {
        self.forget_key(&FileKey::Typed { id, kind });
    }

    /// Removes a named file (opened via [`Self::get_named`]) from the pool and closes its cached
    /// handle outside the lock.
    pub fn forget_named(&self, name: &str) {
        self.forget_key(&FileKey::Named(Arc::from(name)));
    }

    fn forget_key(&self, key: &FileKey) {
        let shard = &self.shards[key.shard_index(self.shards.len())];
        let removed = {
            let mut s = shard.lock();
            s.inflight.remove(key);
            let removed = s.lru.remove(key);
            if removed.is_some() {
                self.open_count.fetch_sub(1, Ordering::Relaxed);
            }
            removed
        };
        drop(removed);
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};

    use super::*;
    use crate::sim::SimVfs;
    use crate::vfs::{VfsFile, VfsLock};

    fn make_files(n: u64, kind: FileKind) -> (Arc<dyn Vfs>, Vec<FileId>) {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(7));
        let ids: Vec<FileId> = (1..=n).map(FileId).collect();
        for &id in &ids {
            let mut f = vfs.create(&file_name(id, kind)).unwrap();
            f.append(&[u8::try_from(id.0 % 251).unwrap(); 64]).unwrap();
        }
        (vfs, ids)
    }

    #[test]
    fn enforces_strict_capacity_bound_and_lru_order() {
        let (vfs, ids) = make_files(10, FileKind::Run);
        let pool = FilePool::new(vfs, 3);
        for &id in &ids {
            let f = pool.get(id, FileKind::Run, 64).unwrap();
            assert_eq!(
                f.read_at(0, 1).unwrap(),
                [u8::try_from(id.0 % 251).unwrap()]
            );
            assert!(pool.stats().open <= 3);
        }
        let s = pool.stats();
        assert_eq!(s.open, 3);
        assert_eq!(s.reopens, 10);
        assert_eq!(s.evictions, 7);
    }

    #[test]
    fn shares_capacity_across_run_and_seg_files() {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(11));
        for id in 1..=8u64 {
            let mut rf = vfs.create(&file_name(FileId(id), FileKind::Run)).unwrap();
            rf.append(&[1u8; 32]).unwrap();
            let mut sf = vfs
                .create(&file_name(FileId(id), FileKind::IndexSegment))
                .unwrap();
            sf.append(&[2u8; 48]).unwrap();
        }
        let pool = FilePool::new(vfs, 4);
        for id in 1..=8u64 {
            let r = pool.get(FileId(id), FileKind::Run, 32).unwrap();
            assert_eq!(r.read_at(0, 1).unwrap(), [1u8]);
            let s = pool.get(FileId(id), FileKind::IndexSegment, 48).unwrap();
            assert_eq!(s.read_at(0, 1).unwrap(), [2u8]);
            assert!(pool.stats().open <= 4);
        }
        assert_eq!(pool.stats().open, 4);
        assert_eq!(pool.stats().reopens, 16);
        assert_eq!(pool.stats().evictions, 12);

        // Forget closes cached handles and decrements open count.
        for id in 1..=8u64 {
            pool.forget(FileId(id), FileKind::Run);
            pool.forget(FileId(id), FileKind::IndexSegment);
        }
        assert_eq!(pool.stats().open, 0);
    }

    #[test]
    fn rejects_length_mismatch_on_reopen() {
        let (vfs, ids) = make_files(1, FileKind::IndexSegment);
        let pool = FilePool::new(vfs, 2);
        let err = pool.get(ids[0], FileKind::IndexSegment, 999).err().unwrap();
        assert!(matches!(err, Error::StorageCorrupted { .. }));
        assert_eq!(pool.stats().open, 0);
    }

    /// Counting VFS wrapper that delays `open_read` so concurrent readers exercise singleflight
    /// coalescing deterministically.
    struct SlowOpenVfs {
        inner: Arc<dyn Vfs>,
        opens: AtomicUsize,
    }

    impl Vfs for SlowOpenVfs {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
            self.opens.fetch_add(1, StdOrdering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(15));
            self.inner.open_read(name)
        }
        fn list(&self) -> Result<Vec<String>> {
            self.inner.list()
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.inner.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.inner.sync_dir()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.inner.rename(from, to)
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> Result<Box<dyn VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.inner.exists(name)
        }
        fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn singleflight_coalesces_concurrent_reopens() {
        let (base_vfs, ids) = make_files(1, FileKind::IndexSegment);
        let slow = Arc::new(SlowOpenVfs {
            inner: base_vfs,
            opens: AtomicUsize::new(0),
        });
        let pool = Arc::new(FilePool::new(Arc::clone(&slow) as Arc<dyn Vfs>, 4));
        let barrier = Arc::new(std::sync::Barrier::new(8));
        std::thread::scope(|s| {
            for _ in 0..8 {
                let pool = Arc::clone(&pool);
                let barrier = Arc::clone(&barrier);
                let id = ids[0];
                s.spawn(move || {
                    barrier.wait();
                    let f = pool.get(id, FileKind::IndexSegment, 64).unwrap();
                    assert_eq!(f.read_at(0, 1).unwrap(), [1u8]);
                });
            }
        });
        assert_eq!(
            slow.opens.load(StdOrdering::SeqCst),
            1,
            "singleflight must coalesce 8 concurrent cold opens into 1 open_read"
        );
        assert_eq!(pool.stats().reopens, 1);
        assert_eq!(pool.stats().open, 1);
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use super::*;
    use crate::sim::SimVfs;
    use crate::sync::check_model;

    #[test]
    fn loom_singleflight_reopen_and_eviction_respects_capacity() {
        check_model("file_pool_singleflight_and_eviction", 2, 10, || {
            let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(42));
            for id in 1..=2u64 {
                let mut f = vfs
                    .create(&file_name(FileId(id), FileKind::IndexSegment))
                    .unwrap();
                f.append(&[id as u8; 16]).unwrap();
            }
            let pool = Arc::new(FilePool::new(vfs, 1));
            let p1 = Arc::clone(&pool);
            let p2 = Arc::clone(&pool);
            let t1 = loom::thread::spawn(move || {
                let f = p1.get(FileId(1), FileKind::IndexSegment, 16).unwrap();
                assert_eq!(f.read_at(0, 1).unwrap(), [1u8]);
            });
            let t2 = loom::thread::spawn(move || {
                let f = p2.get(FileId(1), FileKind::IndexSegment, 16).unwrap();
                assert_eq!(f.read_at(0, 1).unwrap(), [1u8]);
                let f2 = p2.get(FileId(2), FileKind::IndexSegment, 16).unwrap();
                assert_eq!(f2.read_at(0, 1).unwrap(), [2u8]);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            assert!(pool.stats().open <= 1);
        });
    }
}
