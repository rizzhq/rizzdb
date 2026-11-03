//! The commit stream (ADR 0003): published records, in commit order, for secondary
//! representations.

use std::collections::VecDeque;
use std::sync::Arc;

use nexdb_log::Record;

use crate::locks::{LockClass, LockStats, Timed};
use crate::sync::{AtomicBool, AtomicU64, Mutex, MutexGuard, Ordering};

/// One consumer's bounded queue. Pushed to inside the commit section; if it is full the
/// subscription is disconnected and never receives anything again, and the committer never
/// blocks.
#[derive(Debug)]
pub struct Subscription {
    queue: Mutex<VecDeque<Arc<Record>>>,
    capacity: usize,
    disconnected: AtomicBool,
    /// Mutations of the queued records (changed under the queue lock).
    mutations: AtomicU64,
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
            mutations: AtomicU64::new(0),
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
            self.mutations.store(0, Ordering::Relaxed);
            return false;
        }
        self.mutations
            .fetch_add(mutations_of(&record), Ordering::Relaxed);
        queue.push_back(record);
        true
    }

    /// Takes up to `max` queued records, oldest first.
    pub fn take(&self, max: usize) -> Vec<Arc<Record>> {
        let mut queue = self.queue();
        let n = max.min(queue.len());
        queue.work(n);
        let taken: Vec<Arc<Record>> = queue.drain(..n).collect();
        let m: u64 = taken.iter().map(|r| mutations_of(r)).sum();
        self.mutations.fetch_sub(m, Ordering::Relaxed);
        taken
    }

    /// Mutations of the queued records (the forced handover attach's cap).
    pub(crate) fn queued_mutations(&self) -> u64 {
        let _queue = self.queue();
        self.mutations.load(Ordering::Relaxed)
    }

    /// Cancels the subscription: the next publish drops it (Phase 5, `rebuild_index`).
    pub(crate) fn cancel(&self) {
        self.disconnected.store(true, Ordering::Release);
        let mut queue = self.queue();
        queue.clear();
        self.mutations.store(0, Ordering::Relaxed);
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

/// Mutations of a record (catalog records: none).
fn mutations_of(record: &Record) -> u64 {
    match record {
        Record::Commit(c) => u64::try_from(c.mutations.len()).unwrap_or(u64::MAX),
        Record::Catalog(_) => 0,
    }
}
