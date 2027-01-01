//! The published-root cell (docs/internals/mvcc-and-transactions.md reclamation): a mutex held only to clone or swap an `Arc`.

use crate::locks::{LockClass, LockStats};
use crate::sync::{Arc, Mutex};

/// One published root: a mutex held only to clone or swap the `Arc` (docs/internals/mvcc-and-transactions.md reclamation;
/// RFC question 5). A leaf lock, timed as its class; it reports no work (O(1)).
pub struct RootCell<T> {
    cell: Mutex<Arc<T>>,
    class: LockClass,
    /// Ranked as root cells (`rank::ROOT`) whatever the class it is timed as.
    rank: u8,
}

impl<T> RootCell<T> {
    /// A cell publishing `root`, timed as `class`, ranked as a root cell.
    pub fn new(class: LockClass, root: Arc<T>) -> Self {
        Self {
            cell: Mutex::new(root),
            class,
            rank: crate::locks::rank::ROOT,
        }
    }

    /// The current root (one `Arc` clone under the cell's mutex).
    pub fn load(&self, locks: &LockStats) -> Arc<T> {
        locks.lock_ranked(&self.cell, self.class, self.rank).clone()
    }

    /// Publishes `root` (the mutex release orders every write the root covers before any
    /// reader's load); returns the previous root, which the caller drops outside every lock.
    #[must_use]
    pub fn swap(&self, locks: &LockStats, root: Arc<T>) -> Arc<T> {
        std::mem::replace(
            &mut *locks.lock_ranked(&self.cell, self.class, self.rank),
            root,
        )
    }
}
