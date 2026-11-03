//! The commit stream (ADR 0003): published records, in commit order, for secondary
//! representations.

use std::collections::VecDeque;
use std::sync::Arc;

use nexdb_log::Record;

use crate::locks::{LockClass, LockStats, Timed};
use crate::sync::{AtomicBool, Mutex, MutexGuard, Ordering};

/// One consumer's bounded queue. Pushed to inside the commit section; if it is full the
/// subscription is disconnected and never receives anything again, and the committer never
/// blocks.
#[derive(Debug)]
pub struct Subscription {
    queue: Mutex<VecDeque<Arc<Record>>>,
    capacity: usize,
    disconnected: AtomicBool,
    /// Lock statistics of the owning engine (ADR 0019).
    locks: std::sync::Arc<LockStats>,
}

impl Subscription {
    /// A subscription without lock statistics (loom models).
    #[cfg(all(test, loom))]
    pub(crate) fn new(capacity: usize) -> Self {
        Self::with_locks(capacity, std::sync::Arc::default())
    }

    /// A subscription recording its queue lock holds in `locks`.
    pub(crate) fn with_locks(capacity: usize, locks: std::sync::Arc<LockStats>) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            capacity,
            disconnected: AtomicBool::new(false),
            locks,
        }
    }

    fn queue(&self) -> Timed<'_, MutexGuard<'_, VecDeque<Arc<Record>>>> {
        self.locks.lock(&self.queue, LockClass::Subscription)
    }

    /// Pushes a record; returns `false` (and disconnects) if the queue is full.
    pub(crate) fn push(&self, record: Arc<Record>) -> bool {
        if self.disconnected() {
            return false; // cancelled by its consumer
        }
        let mut queue = self.queue();
        if queue.len() >= self.capacity {
            self.disconnected.store(true, Ordering::Release);
            queue.clear();
            return false;
        }
        queue.push_back(record);
        true
    }

    /// Takes up to `max` queued records, oldest first.
    pub fn take(&self, max: usize) -> Vec<Arc<Record>> {
        let mut queue = self.queue();
        let n = max.min(queue.len());
        queue.work(n);
        queue.drain(..n).collect()
    }

    /// Cancels the subscription: the next publish drops it (Phase 5, `rebuild_index`).
    pub(crate) fn cancel(&self) {
        self.disconnected.store(true, Ordering::Release);
        self.queue().clear();
    }

    /// Whether the subscription fell behind and was dropped, or was cancelled.
    pub fn disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    /// Number of queued records.
    pub fn len(&self) -> usize {
        self.queue().len()
    }

    /// Whether no records are queued.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
