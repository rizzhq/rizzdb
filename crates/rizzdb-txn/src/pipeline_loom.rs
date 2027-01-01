//! Loom models of the commit pipeline (ADR-0023 decision 2), driving the
//! real [`DurabilityLeader`], [`await_visible`] and publish-queue helpers through the
//! `rizzdb_sync::sync` shims. The WAL is modelled by its sync point (the appended-through timestamp;
//! a sync makes everything up to it durable), the commit section by a loom mutex around the
//! queue.

#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;

use super::{
    Durability, DurabilityLeader, NO_PENDING_SYNC, Queued, Watermarks, await_visible,
    next_publishable, refresh_pending_sync,
};
use rizzdb_sync::locks::LockStats;
use rizzdb_sync::sync::{Arc, AtomicBool, AtomicU64, Mutex, Ordering, lock};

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
    rizzdb_sync::sync::check_builder("leader_handoff_loses_no_wakeup", builder, 4, || {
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
    rizzdb_sync::sync::check_builder("flat_combining_publishes_in_ts_order", builder, 4, || {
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
    rizzdb_sync::sync::check_builder("failed_sync_wakes_every_waiter", builder, 4, || {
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

/// `CommitPipeline::bulk_gate` (`docs/internals/storage-and-wal.md`): shared committers (`read(&bulk_gate)`) and an
/// exclusive direct-run `bulk_load` (`write(&bulk_gate)`) never interleave across `load_ts`,
/// draining any in-flight `Async` commits before direct install and publishing strictly dense
/// timestamps `1..=3`.
#[test]
fn loom_bulk_gate_excludes_commits_and_preserves_dense_watermarks() {
    use rizzdb_sync::sync::{RwLock, read, write};

    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    rizzdb_sync::sync::check_builder(
        "bulk_gate_excludes_commits_and_preserves_dense_watermarks",
        builder,
        4,
        || {
            let m = Arc::new(Model::new());
            let bulk_gate = Arc::new(RwLock::new(()));

            // Match `EngineInner`: committers hold `read(&bulk_gate)` only during `sequence` and
            // `publish`, releasing it while `await_visible` drives `DurabilityLeader` syncs so
            // `write(&bulk_gate)` can enter with in-flight queued commits and drain them directly.
            let commit_under_gate = |m: &Model, gate: &RwLock<()>, d: Durability| -> u64 {
                let ts = {
                    let _shared = read(gate);
                    m.sequence(d)
                };
                let marks = Watermarks {
                    visible: &m.visible,
                    durable: &m.durable,
                    lowest_pending_sync: &m.lowest_pending_sync,
                    poisoned: &m.poisoned,
                };
                assert!(await_visible(
                    ts,
                    &marks,
                    &m.leader,
                    &m.locks,
                    |p| m.sync(*p),
                    || {
                        let _shared = read(gate);
                        m.publish()
                    },
                ));
                assert!(m.visible.load(Ordering::Acquire) >= ts);
                if d == Durability::Sync {
                    assert!(m.durable.load(Ordering::Acquire) >= ts);
                }
                ts
            };

            let (m1, g1) = (m.clone(), bulk_gate.clone());
            let c1 = loom::thread::spawn(move || commit_under_gate(&m1, &g1, Durability::Async));

            let (m2, g2) = (m.clone(), bulk_gate.clone());
            let c2 = loom::thread::spawn(move || commit_under_gate(&m2, &g2, Durability::Sync));

            // Exclusive `bulk_load`: holds `bulk_gate` write lock across `commit_section` drain
            // (performing its own direct sync + wake_all + queue publish without waiting on an
            // outside leader), manifest install outside `m.section`, and watermark advancement.
            let bulk_ts = {
                let _excl = write(&bulk_gate);
                let assigned = {
                    let mut s = lock(&m.section);
                    let assigned = s.assigned;
                    if m.durable.load(Ordering::Acquire) < assigned
                        && let Some(through) = m.sync(assigned)
                    {
                        m.durable.fetch_max(through, Ordering::AcqRel);
                        m.leader.wake_all(&m.locks);
                    }
                    while let Some(e) = next_publishable(&mut s.queue, &m.durable) {
                        assert_eq!(e.ts, m.visible.load(Ordering::Relaxed) + 1);
                        s.published.push(e.ts);
                        m.visible.store(e.ts, Ordering::Release);
                    }
                    refresh_pending_sync(&s.queue, &m.lowest_pending_sync);
                    assigned
                };
                assert_eq!(m.visible.load(Ordering::Acquire), assigned);
                assert_eq!(m.durable.load(Ordering::Acquire), assigned);
                let load_ts = assigned + 1;

                // Manifest install occurs here outside `m.section` while `_excl` prevents any new
                // commit from entering `sequence` or `publish`.
                loom::thread::yield_now();

                let mut s = lock(&m.section);
                assert_eq!(s.assigned, assigned, "no committer entered under bulk_gate");
                assert!(s.queue.is_empty());
                s.assigned = load_ts;
                m.leader.set_point(&m.locks, load_ts);
                m.durable.fetch_max(load_ts, Ordering::AcqRel);
                s.published.push(load_ts);
                m.visible.store(load_ts, Ordering::Release);
                load_ts
            };

            let t1 = c1.join().unwrap();
            let t2 = c2.join().unwrap();
            // Drain any trailing `Async` commit for final durability check.
            let final_assigned = lock(&m.section).assigned;
            m.leader
                .await_durable(&m.locks, &m.durable, &m.poisoned, final_assigned, |p| {
                    m.sync(*p)
                });

            let mut all = vec![t1, t2, bulk_ts];
            all.sort_unstable();
            assert_eq!(all, vec![1, 2, 3], "dense non-colliding timestamps");
            let s = lock(&m.section);
            assert_eq!(s.published, vec![1, 2, 3], "published strictly in ts order");
            assert!(s.queue.is_empty());
            assert_eq!(m.visible.load(Ordering::Acquire), 3);
            assert_eq!(m.durable.load(Ordering::Acquire), 3);
        },
    );
}
