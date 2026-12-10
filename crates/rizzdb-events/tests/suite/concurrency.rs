//! Multi-threaded concurrency tests for [`EventStore`].
#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // OS client threads racing EventStore operations (ADR-0011)

use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};
use std::thread;

use rizzdb_events::{CohortQuery, EventExpr, EventStore};
use rizzdb_log::StdVfs;
use rizzdb_txn::{Durability, Engine, EngineConfig, Maintenance, RowStorage};

fn test_config() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    }
}

#[test]
fn concurrent_mark_and_unmark_same_bucket_preserve_every_mark_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let engine = Arc::new(Engine::create(vfs, test_config()).unwrap());
    let store = Arc::new(
        EventStore::open(Arc::clone(&engine), "events")
            .unwrap()
            .with_durability(Durability::Async),
    );

    const WRITERS: usize = 8;
    const MARKS_PER_WRITER: usize = 32;
    const UNMARKS_PER_WRITER: usize = 16;
    const UNMARK_BASE: u64 = 10_000;

    // Seed marks that concurrent writers will unmark from the same `(event, bucket, chunk)` row.
    let seed: Vec<(&str, i64, u64)> = (0..(WRITERS * UNMARKS_PER_WRITER) as u64)
        .map(|i| ("purchase", 7, UNMARK_BASE + i))
        .collect();
    assert_eq!(store.mark_batch(&seed).unwrap(), seed.len());

    // Also include 2 reader threads and 2 multi-bucket batch writers locking stripes in opposite
    // orders to exercise deadlock-free ascending stripe acquisition.
    let barrier = Arc::new(Barrier::new(WRITERS + 4));
    let mut handles = Vec::new();

    for t in 0..WRITERS {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let mark_start = (t * MARKS_PER_WRITER) as u64 + 1;
            let unmark_start = UNMARK_BASE + (t * UNMARKS_PER_WRITER) as u64;
            for i in 0..MARKS_PER_WRITER {
                let uid = mark_start + i as u64;
                assert!(
                    store.mark("purchase", 7, uid).unwrap(),
                    "fresh mark for uid {uid} must succeed without WriteConflict"
                );
                // Idempotent repeat exercises the lock-free read fast path under contention.
                assert!(!store.mark("purchase", 7, uid).unwrap());
                if i < UNMARKS_PER_WRITER {
                    let rem = unmark_start + i as u64;
                    assert!(
                        store.unmark("purchase", 7, rem).unwrap(),
                        "seeded unmark for uid {rem} must succeed without WriteConflict"
                    );
                }
            }
        }));
    }

    for dir_idx in 0..2usize {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for step in 0..24u64 {
                let uid = 50_000 + (dir_idx as u64) * 1_000 + step;
                let batch = if dir_idx == 0 {
                    vec![("purchase", 7, uid), ("view", 8, uid), ("cart", 9, uid)]
                } else {
                    vec![("cart", 9, uid), ("view", 8, uid), ("purchase", 7, uid)]
                };
                assert_eq!(store.mark_batch(&batch).unwrap(), 3);
            }
        }));
    }

    for _ in 0..2 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let expr = EventExpr::event("purchase", 7);
            for _ in 0..80 {
                let c = store.count(&expr).unwrap();
                let u = store.users(&expr).unwrap();
                assert!(c <= u.len() + (WRITERS * (MARKS_PER_WRITER + UNMARKS_PER_WRITER)) as u64);
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    store.flush().unwrap();

    let mut expected_purchase: BTreeSet<u64> = (1..=(WRITERS * MARKS_PER_WRITER) as u64).collect();
    for dir_idx in 0..2u64 {
        for step in 0..24u64 {
            expected_purchase.insert(50_000 + dir_idx * 1_000 + step);
        }
    }
    let expected_aux: BTreeSet<u64> = (0..2u64)
        .flat_map(|dir_idx| (0..24u64).map(move |step| 50_000 + dir_idx * 1_000 + step))
        .collect();

    let live_purchase: BTreeSet<u64> = store
        .users(&EventExpr::event("purchase", 7))
        .unwrap()
        .iter()
        .collect();
    assert_eq!(live_purchase, expected_purchase);
    assert_eq!(
        store
            .users(&EventExpr::event("view", 8))
            .unwrap()
            .iter()
            .collect::<BTreeSet<_>>(),
        expected_aux
    );
    assert_eq!(
        store
            .users(&EventExpr::event("cart", 9))
            .unwrap()
            .iter()
            .collect::<BTreeSet<_>>(),
        expected_aux
    );

    drop(store);
    drop(engine);

    // Reopen from disk and verify every committed mark and unmark survived durably.
    let vfs2: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let engine2 = Arc::new(Engine::open(vfs2, test_config()).unwrap());
    let reopened = EventStore::open(Arc::clone(&engine2), "events").unwrap();
    let reopened_purchase: BTreeSet<u64> = reopened
        .users(&EventExpr::event("purchase", 7))
        .unwrap()
        .iter()
        .collect();
    assert_eq!(reopened_purchase, expected_purchase);
    assert_eq!(
        reopened
            .users(&EventExpr::event("view", 8))
            .unwrap()
            .iter()
            .collect::<BTreeSet<_>>(),
        expected_aux
    );
    assert_eq!(
        reopened
            .users(&EventExpr::event("cart", 9))
            .unwrap()
            .iter()
            .collect::<BTreeSet<_>>(),
        expected_aux
    );
}

#[test]
fn concurrent_lazy_cache_writes_and_reads_preserve_marks_across_eviction_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let engine = Arc::new(Engine::create(vfs, test_config()).unwrap());
    {
        let store = EventStore::open(Arc::clone(&engine), "events")
            .unwrap()
            .with_durability(Durability::Async);
        // Seed 6 buckets with initial marks (1..=10) so cold disk loads are always non-empty.
        let mut seed = Vec::new();
        for b in 0..6i64 {
            for u in 1..=10u64 {
                seed.push(("active", b, u));
            }
        }
        assert_eq!(store.mark_batch(&seed).unwrap(), 60);
        store.flush().unwrap();
    }
    drop(engine);

    // Reopen with a tiny LRU cache (2 buckets) while touching 6 buckets concurrently from
    // readers and writers, including multi-bucket mark_batch exceeding `max_cached_buckets`.
    let vfs2: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let engine2 = Arc::new(Engine::open(vfs2, test_config()).unwrap());
    let lazy = Arc::new(
        EventStore::open_lazy(Arc::clone(&engine2), "events", 2)
            .unwrap()
            .with_durability(Durability::Async),
    );

    const WRITERS: usize = 6;
    const READERS: usize = 3;
    let barrier = Arc::new(Barrier::new(WRITERS + READERS));
    let mut handles = Vec::new();

    for t in 0..WRITERS {
        let lazy = Arc::clone(&lazy);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for step in 0..12u64 {
                let uid = 100 + (t as u64) * 100 + step;
                // Write across 3 buckets in one batch (> max_cached_buckets == 2).
                let b0 = ((t + step as usize) % 6) as i64;
                let b1 = ((t + step as usize + 1) % 6) as i64;
                let b2 = ((t + step as usize + 2) % 6) as i64;
                assert_eq!(
                    lazy.mark_batch(&[
                        ("active", b0, uid),
                        ("active", b1, uid),
                        ("active", b2, uid)
                    ])
                    .unwrap(),
                    3
                );
            }
            // Also unmark one seeded user per bucket owned by this writer thread.
            assert!(lazy.unmark("active", t as i64, 1).unwrap());
        }));
    }

    for _ in 0..READERS {
        let lazy = Arc::clone(&lazy);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for step in 0..20 {
                let b = (step % 6) as i64;
                let _ = lazy.count(&EventExpr::event("active", b));
                let _ = lazy.contains(&EventExpr::event("active", b), 2);
                let _ = lazy.cohort(&CohortQuery {
                    base_event: "active".to_owned(),
                    target_event: "active".to_owned(),
                    start_bucket: 0,
                    num_cohorts: 3,
                    window: 3,
                });
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    lazy.flush().unwrap();
    assert!(
        lazy.evictions() > 0,
        "expected LRU evictions under tiny cache"
    );

    // Compute exact expected set per bucket.
    let mut expected: Vec<BTreeSet<u64>> = (0..6)
        .map(|_| (2..=10u64).collect::<BTreeSet<u64>>())
        .collect();
    for t in 0..WRITERS {
        for step in 0..12u64 {
            let uid = 100 + (t as u64) * 100 + step;
            for off in 0..3 {
                let b = (t + step as usize + off) % 6;
                expected[b].insert(uid);
            }
        }
    }

    for (b, exp) in expected.iter().enumerate() {
        let actual: BTreeSet<u64> = lazy
            .users(&EventExpr::event("active", b as i64))
            .unwrap()
            .iter()
            .collect();
        assert_eq!(&actual, exp, "live lazy bucket {b} mismatch");
    }

    drop(lazy);
    drop(engine2);

    // Reopen eagerly from disk and verify every single mark and unmark matches.
    let vfs3: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let engine3 = Arc::new(Engine::open(vfs3, test_config()).unwrap());
    let reopened = EventStore::open(Arc::clone(&engine3), "events").unwrap();
    for (b, exp) in expected.iter().enumerate() {
        let actual: BTreeSet<u64> = reopened
            .users(&EventExpr::event("active", b as i64))
            .unwrap()
            .iter()
            .collect();
        assert_eq!(&actual, exp, "reopened bucket {b} mismatch");
    }
}

#[test]
fn concurrent_sync_durability_marks_on_same_and_disjoint_buckets() {
    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let engine = Arc::new(Engine::create(vfs, test_config()).unwrap());
    let store = Arc::new(EventStore::open(Arc::clone(&engine), "events").unwrap());

    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();

    // 4 threads contending on the exact same `(event, bucket)` under default Durability::Sync.
    for t in 0..4u64 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for i in 0..8u64 {
                let uid = 1 + t * 10 + i;
                assert!(store.mark("purchase", 42, uid).unwrap());
            }
        }));
    }

    // 4 threads writing disjoint `(event, bucket)` pairs concurrently (group-commit friendly).
    for t in 0..4u64 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for i in 0..8u64 {
                let uid = 1 + i;
                assert!(store.mark("view", 100 + t as i64, uid).unwrap());
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(store.count(&EventExpr::event("purchase", 42)).unwrap(), 32);
    for t in 0..4i64 {
        assert_eq!(store.count(&EventExpr::event("view", 100 + t)).unwrap(), 8);
    }

    // AnyBucket ranges exceeding MAX_RANGE_BUCKETS return InvalidQuery without OOM.
    let huge = EventExpr::any_bucket("purchase", 0..i64::MAX);
    assert!(matches!(
        store.count(&huge),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));
    assert!(matches!(
        store.cohort(&CohortQuery {
            base_event: "purchase".to_owned(),
            target_event: "view".to_owned(),
            start_bucket: 0,
            num_cohorts: 1_000,
            window: 200,
        }),
        Err(rizzdb_core::Error::InvalidQuery { .. })
    ));

    drop(store);
    drop(engine);

    let vfs2: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let engine2 = Arc::new(Engine::open(vfs2, test_config()).unwrap());
    let reopened = EventStore::open(Arc::clone(&engine2), "events").unwrap();
    assert_eq!(
        reopened.count(&EventExpr::event("purchase", 42)).unwrap(),
        32
    );
    for t in 0..4i64 {
        assert_eq!(
            reopened.count(&EventExpr::event("view", 100 + t)).unwrap(),
            8
        );
    }
}
