//! Loom models of the commit pipeline (Phase 20 spec, "Loom"; ADR-0023 decision 2), driving the
//! real [`DurabilityLeader`], [`await_visible`] and publish-queue helpers through the
//! `rizzdb_base::sync` shims. The WAL is modelled by its sync point (the appended-through timestamp;
//! a sync makes everything up to it durable), the commit section by a loom mutex around the
//! queue.

#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;

use super::{
    Durability, DurabilityLeader, NO_PENDING_SYNC, Queued, Watermarks, await_visible,
    next_publishable, refresh_pending_sync,
};
use rizzdb_base::locks::LockStats;
use rizzdb_base::sync::{Arc, AtomicBool, AtomicU64, Mutex, Ordering, lock};

/// A queued commit of the model.
#[derive(Debug)]
struct Entry {
    ts: u64,
    durability: Durability,
}

impl Queued for Entry {
    fn ts(&self) -> u64 {
        self.ts
    }

    fn durability(&self) -> Durability {
        self.durability
    }
}

/// The commit section's state of the model.
#[derive(Debug, Default)]
struct Section {
    assigned: u64,
    queue: VecDeque<Entry>,
    /// Published timestamps, in publication order.
    published: Vec<u64>,
}

/// A modelled engine: the section, the watermarks, the leader (whose sync point is the
/// appended-through timestamp) and a count of syncs.
struct Model {
    section: Mutex<Section>,
    visible: AtomicU64,
    durable: AtomicU64,
    lowest_pending_sync: AtomicU64,
    poisoned: AtomicBool,
    leader: DurabilityLeader<u64>,
    syncs: AtomicU64,
    locks: LockStats,
}

impl Model {
    fn new() -> Self {
        Self {
            section: Mutex::new(Section::default()),
            visible: AtomicU64::new(0),
            durable: AtomicU64::new(0),
            lowest_pending_sync: AtomicU64::new(NO_PENDING_SYNC),
            poisoned: AtomicBool::new(false),
            leader: DurabilityLeader::new(Some(0)),
            syncs: AtomicU64::new(0),
            locks: LockStats::default(),
        }
    }

    /// The leader's sync: everything up to the point becomes durable.
    fn sync(&self, point: u64) -> Option<u64> {
        self.syncs.fetch_add(1, Ordering::Relaxed);
        Some(point)
    }

    /// The sequence step: assign, publish the sync point, queue.
    fn sequence(&self, durability: Durability) -> u64 {
        let mut s = lock(&self.section);
        let ts = s.assigned + 1;
        self.leader.set_point(&self.locks, ts);
        s.assigned = ts;
        s.queue.push_back(Entry { ts, durability });
        refresh_pending_sync(&s.queue, &self.lowest_pending_sync);
        ts
    }

    /// The publish step: whoever holds the section publishes what is ready, in order.
    fn publish(&self) -> bool {
        let mut s = lock(&self.section);
        while let Some(e) = next_publishable(&mut s.queue, &self.durable) {
            assert_eq!(
                e.ts,
                self.visible.load(Ordering::Relaxed) + 1,
                "in ts order"
            );
            if e.durability == Durability::Sync {
                assert!(
                    self.durable.load(Ordering::Acquire) >= e.ts,
                    "a Sync commit is published only once durable"
                );
            }
            s.published.push(e.ts);
            self.visible.store(e.ts, Ordering::Release);
        }
        refresh_pending_sync(&s.queue, &self.lowest_pending_sync);
        true
    }

    /// A whole commit: sequence, then wait until visible (leading or following the durability
    /// step, publishing what is ready). Returns its timestamp.
    fn commit(&self, durability: Durability) -> u64 {
        let ts = self.sequence(durability);
        let marks = Watermarks {
            visible: &self.visible,
            durable: &self.durable,
            lowest_pending_sync: &self.lowest_pending_sync,
            poisoned: &self.poisoned,
        };
        assert!(await_visible(
            ts,
            &marks,
            &self.leader,
            &self.locks,
            |p| self.sync(*p),
            || self.publish()
        ));
        assert!(
            self.visible.load(Ordering::Acquire) >= ts,
            "visible on return"
        );
        if durability == Durability::Sync {
            assert!(
                self.durable.load(Ordering::Acquire) >= ts,
                "durable on return"
            );
        }
        ts
    }
}

/// The leader handoff: two committers and an `Engine::sync`-like caller race for the
/// leadership; nobody misses a wakeup (loom reports a deadlock otherwise), everyone returns
/// with its target durable, and `durable` only rises.
#[test]
fn loom_leader_handoff_loses_no_wakeup() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let m = Arc::new(Model::new());
        let waiters: Vec<_> = [Durability::Sync, Durability::Sync]
            .into_iter()
            .map(|d| {
                let m = m.clone();
                loom::thread::spawn(move || m.commit(d))
            })
            .collect();
        // `Engine::sync`: everything assigned when it starts becomes durable.
        let target = lock(&m.section).assigned;
        let before = m.durable.load(Ordering::Acquire);
        m.leader
            .await_durable(&m.locks, &m.durable, &m.poisoned, target, |p| m.sync(*p));
        let after = m.durable.load(Ordering::Acquire);
        assert!(after >= target && after >= before, "durable only rises");
        let mut ts: Vec<u64> = waiters.into_iter().map(|w| w.join().unwrap()).collect();
        ts.sort_unstable();
        assert_eq!(ts, vec![1, 2]);
        assert_eq!(m.durable.load(Ordering::Acquire), 2);
        assert_eq!(m.visible.load(Ordering::Acquire), 2);
        // One sync can cover both commits; never more syncs than commits plus the caller.
        assert!(m.syncs.load(Ordering::Relaxed) <= 3);
    });
}

/// Flat combining: three committers with mixed durability publish in `commit_ts` order,
/// whoever holds the section; an `Async` commit queued behind a non-durable `Sync` one waits
/// for its sync; every `Sync` commit is durable when published.
#[test]
fn loom_flat_combining_publishes_in_ts_order() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    builder.check(|| {
        let m = Arc::new(Model::new());
        let threads: Vec<_> = [Durability::Sync, Durability::Async, Durability::Sync]
            .into_iter()
            .map(|d| {
                let m = m.clone();
                loom::thread::spawn(move || m.commit(d))
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let s = lock(&m.section);
        assert_eq!(s.published, vec![1, 2, 3]);
        assert!(s.queue.is_empty());
        assert_eq!(
            m.lowest_pending_sync.load(Ordering::Acquire),
            NO_PENDING_SYNC
        );
    });
}

/// A failed sync poisons and wakes every waiter: the leader's waiters return without the
/// commit becoming durable, and nobody hangs.
#[test]
fn loom_failed_sync_wakes_every_waiter() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let m = Arc::new(Model::new());
        let a = m.sequence(Durability::Sync);
        let b = m.sequence(Durability::Sync);
        let waiters: Vec<_> = [a, b]
            .into_iter()
            .map(|ts| {
                let m = m.clone();
                loom::thread::spawn(move || {
                    m.leader
                        .await_durable(&m.locks, &m.durable, &m.poisoned, ts, |_| None);
                })
            })
            .collect();
        for w in waiters {
            w.join().unwrap();
        }
        assert!(m.poisoned.load(Ordering::Acquire));
        assert_eq!(
            m.durable.load(Ordering::Acquire),
            0,
            "frozen after the failure"
        );
    });
}
