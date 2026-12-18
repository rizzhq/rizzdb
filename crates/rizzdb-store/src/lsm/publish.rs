//! The root publication protocol of an LSM table (memtable, flush install, and leveled
//! compaction install), generic over its sources so the loom models drive this code with
//! abstract memtables and versions.
//!
//! Every publication takes the `install` mutex ([`LockClass::Lsm`]) and builds the next root
//! from the root current **under** it, in O(frozen) `Arc` clones; the swapped-out root is
//! returned to the caller only after `install` is released, so dropping it (possibly the last
//! reference to a frozen memtable or to run handles) never happens under the mutex.

use rizzdb_sync::cell::RootCell;
use rizzdb_sync::locks::{LockClass, LockStats, WORK_BOUND};
use rizzdb_sync::sync::Mutex;

/// A frozen memtable's identity (the flush install's check).
pub trait Tokened {
    /// The token given at the freeze.
    fn token(&self) -> u64;
}

/// What a reader loads: the active memtable, the frozen memtables (newest first) and the
/// version of runs, plus the number of flushes installed in memory only.
pub struct Sources<M, F, V> {
    pub mem: M,
    pub frozen: std::sync::Arc<[std::sync::Arc<F>]>,
    pub version: std::sync::Arc<V>,
    pub uninstalled: usize,
}

impl<M: Clone, F, V> Clone for Sources<M, F, V> {
    fn clone(&self) -> Self {
        Self {
            mem: self.mem.clone(),
            frozen: self.frozen.clone(),
            version: self.version.clone(),
            uninstalled: self.uninstalled,
        }
    }
}

/// The root cell of one table and its `install` mutex.
pub struct Publisher<M, F, V> {
    root: RootCell<Sources<M, F, V>>,
    install: Mutex<()>,
}

impl<M: Clone, F: Tokened, V> Publisher<M, F, V> {
    pub fn new(root: Sources<M, F, V>) -> Self {
        Self {
            root: RootCell::new(LockClass::Lsm, rizzdb_sync::sync::Arc::new(root)),
            install: Mutex::new(()),
        }
    }

    /// The published root (one clone under the root cell).
    pub fn load(&self, locks: &LockStats) -> rizzdb_sync::sync::Arc<Sources<M, F, V>> {
        self.root.load(locks)
    }

    /// Publishes `mem` as the active memtable, with `frozen` (a freeze) pushed in front of the
    /// current frozen list; the version and the uninstalled count are the current ones.
    /// Returns the swapped-out root (drop it after this returns: `install` is released).
    #[must_use]
    pub fn publish_mem(
        &self,
        locks: &LockStats,
        mem: M,
        frozen: Option<std::sync::Arc<F>>,
    ) -> rizzdb_sync::sync::Arc<Sources<M, F, V>> {
        let mut guard = locks.lock(&self.install, LockClass::Lsm);
        let cur = self.root.load(locks);
        let list: std::sync::Arc<[std::sync::Arc<F>]> = match frozen {
            Some(f) => {
                guard.work(cur.frozen.len() + 1);
                std::iter::once(f)
                    .chain(cur.frozen.iter().cloned())
                    .collect()
            }
            None => cur.frozen.clone(),
        };
        debug_assert!(list.len() <= WORK_BOUND, "the frozen list stays bounded");
        let next = Sources {
            mem,
            frozen: list,
            version: cur.version.clone(),
            uninstalled: cur.uninstalled,
        };
        let old = self.root.swap(locks, rizzdb_sync::sync::Arc::new(next));
        drop(guard);
        drop(cur);
        old
    }

    /// Publishes `mem` as the active memtable (used by `index_added`) and the version
    /// `version(current)` built under `install` from the current one (O(trees)), in one swap;
    /// the frozen list and the uninstalled count are the current ones.
    #[must_use]
    pub fn publish_mem_and_version(
        &self,
        locks: &LockStats,
        mem: M,
        version: impl FnOnce(&V) -> V,
    ) -> rizzdb_sync::sync::Arc<Sources<M, F, V>> {
        let guard = locks.lock(&self.install, LockClass::Lsm);
        let cur = self.root.load(locks);
        let next = Sources {
            mem,
            frozen: cur.frozen.clone(),
            version: std::sync::Arc::new(version(&cur.version)),
            uninstalled: cur.uninstalled,
        };
        let old = self.root.swap(locks, rizzdb_sync::sync::Arc::new(next));
        drop(guard);
        drop(cur);
        old
    }

    /// Publishes `version` (built by the caller, outside `install`) with the frozen memtable
    /// `remove` taken out of the current frozen list and `uninstalled` flushes in memory only;
    /// the active memtable is the current one. Returns the swapped-out root.
    #[must_use]
    #[cfg_attr(not(all(test, loom)), allow(dead_code))] // the loom models' install
    pub fn swap_version(
        &self,
        locks: &LockStats,
        version: V,
        remove: Option<u64>,
        uninstalled: usize,
    ) -> rizzdb_sync::sync::Arc<Sources<M, F, V>> {
        self.swap_version_with(locks, |_| version, remove, uninstalled)
    }

    /// [`Publisher::swap_version`] of `version(current)`, finished under `install` from the
    /// current version (the caller's version gains the index trees added since it
    /// was built; O(trees)).
    #[must_use]
    pub fn swap_version_with(
        &self,
        locks: &LockStats,
        version: impl FnOnce(&V) -> V,
        remove: Option<u64>,
        uninstalled: usize,
    ) -> rizzdb_sync::sync::Arc<Sources<M, F, V>> {
        let mut guard = locks.lock(&self.install, LockClass::Lsm);
        let cur = self.root.load(locks);
        let frozen: std::sync::Arc<[std::sync::Arc<F>]> = match remove {
            Some(t) => cur
                .frozen
                .iter()
                .filter(|f| f.token() != t)
                .cloned()
                .collect(),
            None => cur.frozen.clone(),
        };
        guard.work(frozen.len() + 1);
        let next = Sources {
            mem: cur.mem.clone(),
            frozen,
            version: std::sync::Arc::new(version(&cur.version)),
            uninstalled,
        };
        let old = self.root.swap(locks, rizzdb_sync::sync::Arc::new(next));
        drop(guard);
        drop(cur);
        old
    }

    /// **Loom must-fail helper:** loads the current root *before* taking `install`, simulating
    /// a stale read that loses a concurrent `publish_mem`.
    #[cfg(loom)]
    pub fn swap_version_stale_for_test(&self, locks: &LockStats, version: V) {
        let cur = self.root.load(locks);
        let guard = locks.lock(&self.install, LockClass::Lsm);
        let next = Sources {
            mem: cur.mem.clone(),
            frozen: cur.frozen.clone(),
            version: std::sync::Arc::new(version),
            uninstalled: 0,
        };
        drop(self.root.swap(locks, rizzdb_sync::sync::Arc::new(next)));
        drop(guard);
    }
}
