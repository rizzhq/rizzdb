//! The commit stream (ADR-0003): published records, in commit order, for secondary
//! representations.

use std::collections::VecDeque;
use std::sync::Arc;

use rizzdb_core::Row;
use rizzdb_log::Record;

use crate::locks::{LockClass, LockStats, Timed};
use crate::sync::{AtomicBool, AtomicU64, Mutex, MutexGuard, Ordering};

/// A published commit as the commit stream carries it: the record and, per mutation, a patch's
/// after-image (`None` otherwise; empty for a catalog record), so a consumer applies a patch as
/// the publish step does. Derefs to the record.
#[derive(Debug)]
pub struct Published {
    /// The record.
    pub record: Record,
    /// Per mutation of a commit record, a patch's after-image.
    pub images: Vec<Option<Row>>,
}

impl Published {
    /// A record without patches (every image `None`; loom models).
    #[doc(hidden)]
    pub fn without_patches(record: Record) -> Self {
        let n = match &record {
            Record::Commit(c) => c.mutations.len(),
            Record::Catalog(_) => 0,
        };
        Self {
            record,
            images: vec![None; n],
        }
    }
}

impl std::ops::Deref for Published {
    type Target = Record;

    fn deref(&self) -> &Record {
        &self.record
    }
}

/// One consumer's bounded queue. Pushed to inside the commit section; if it is full the
/// subscription is disconnected and never receives anything again, and the committer never
/// blocks.
#[derive(Debug)]
pub struct Subscription {
    queue: Mutex<VecDeque<Arc<Published>>>,
    capacity: usize,
    disconnected: AtomicBool,
    /// Mutations of the queued records (changed under the queue lock).
    mutations: AtomicU64,
    /// Lock statistics of the owning engine (ADR-0019).
    locks: std::sync::Arc<LockStats>,
}

impl Subscription {
    /// A subscription without lock statistics (loom models).
    #[doc(hidden)]
    pub fn new(capacity: usize) -> Self {
        Self::with_locks(capacity, std::sync::Arc::default())
    }

    /// A subscription recording its queue lock holds in `locks`.
    #[doc(hidden)]
    pub fn with_locks(capacity: usize, locks: std::sync::Arc<LockStats>) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            capacity,
            disconnected: AtomicBool::new(false),
            mutations: AtomicU64::new(0),
            locks,
        }
    }

    fn queue(&self) -> Timed<'_, MutexGuard<'_, VecDeque<Arc<Published>>>> {
        self.locks.lock(&self.queue, LockClass::Subscription)
    }

    /// Pushes a record; returns `false` (and disconnects) if the queue is full.
    #[doc(hidden)]
    pub fn push(&self, record: Arc<Published>) -> bool {
        if self.disconnected() {
            return false; // cancelled by its consumer
        }
        let dropped = {
            let mut queue = self.queue();
            if self.disconnected() {
                return false; // cancelled concurrently before we locked the queue
            }
            if queue.len() >= self.capacity {
                self.disconnected.store(true, Ordering::Release);
                self.mutations.store(0, Ordering::Relaxed);
                Some(std::mem::take(&mut **queue))
            } else {
                self.mutations
                    .fetch_add(mutations_of(&record), Ordering::Relaxed);
                queue.push_back(record);
                return true;
            }
        };
        drop(dropped);
        false
    }

    /// Takes up to `max` queued records, oldest first.
    pub fn take(&self, max: usize) -> Vec<Arc<Published>> {
        let mut queue = self.queue();
        let n = max.min(queue.len());
        queue.work(n);
        let taken: Vec<Arc<Published>> = queue.drain(..n).collect();
        let m: u64 = taken.iter().map(|r| mutations_of(r)).sum();
        self.mutations.fetch_sub(m, Ordering::Relaxed);
        taken
    }

    /// Mutations of the queued records (the forced handover attach's cap).
    #[doc(hidden)]
    pub fn queued_mutations(&self) -> u64 {
        let _queue = self.queue();
        self.mutations.load(Ordering::Relaxed)
    }

    /// Cancels the subscription: the next publish drops it (used by `rebuild_index`).
    #[doc(hidden)]
    pub fn cancel(&self) {
        self.disconnected.store(true, Ordering::Release);
        let dropped = {
            let mut queue = self.queue();
            self.mutations.store(0, Ordering::Relaxed);
            std::mem::take(&mut **queue)
        };
        drop(dropped);
    }

    /// Whether the subscription fell behind and was dropped, or was cancelled.
    #[inline]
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

/// Pushes `record` to every subscription, dropping the disconnected and cancelled ones (the
/// commit section's publication; also driven by the handover loom model).
pub fn publish_to(
    subscriptions: &mut Vec<std::sync::Arc<Subscription>>,
    record: &Record,
    images: &[Option<rizzdb_core::Row>],
) {
    if subscriptions.is_empty() {
        return;
    }
    let record = Arc::new(Published {
        record: record.clone(),
        images: images.to_vec(),
    });
    subscriptions.retain(|s| s.push(record.clone()));
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use rizzdb_core::{CatalogVersion, RowId, TableId, Timestamp, TxnId, Value};
    use rizzdb_log::{CommitRecord, MutationOp, RowMutation};

    use super::*;

    fn record(ts: u64) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::new(1),
                row_id: RowId::new(ts),
                op: MutationOp::Put(Row::new(vec![Value::Int64(1)])),
            }],
        })
    }

    fn subscription(capacity: usize) -> Arc<Subscription> {
        Arc::new(Subscription::with_locks(capacity, Arc::default()))
    }

    /// The publication keeps the live subscriptions, in order, and drops a cancelled one and
    /// one that falls behind (its queue is full), each at the publish that finds it so.
    #[test]
    fn publish_drops_cancelled_and_full_subscriptions() {
        let live = subscription(4);
        let cancelled = subscription(4);
        let full = subscription(1);
        let later = subscription(4);
        cancelled.cancel();
        let mut subs = vec![live.clone(), cancelled.clone(), full.clone(), later.clone()];
        publish_to(&mut subs, &record(1), &[None]);
        assert_eq!(subs.len(), 3, "the cancelled subscription is dropped");
        assert!(Arc::ptr_eq(&subs[0], &live));
        assert!(Arc::ptr_eq(&subs[1], &full));
        assert!(Arc::ptr_eq(&subs[2], &later));
        assert!(cancelled.is_empty());
        assert_eq!(full.len(), 1);

        publish_to(&mut subs, &record(2), &[None]);
        assert_eq!(subs.len(), 2, "the full subscription is dropped");
        assert!(Arc::ptr_eq(&subs[0], &live));
        assert!(Arc::ptr_eq(&subs[1], &later));
        assert!(full.disconnected());
        assert!(full.is_empty());
        assert_eq!(live.len(), 2);
        assert_eq!(later.len(), 2);
        assert_eq!(live.take(2)[1].images, vec![None]);
    }
}
