//! Deterministic unit and concurrency tests for row locks (`ADR-0082`).
#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::{Arc, Barrier};
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, LockMode, LockOutcome, LockWait, Row, TableDefInput,
    TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, SimClock};

fn kv_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::new(0)],
    }
}

fn seed_rows(engine: &Engine, tid: TableId, n: i64) -> Vec<rizzdb_core::RowId> {
    let mut tx = engine.begin();
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(
            tx.insert(tid, Row::new(vec![Value::Int64(i), Value::Int64(i * 10)]))
                .unwrap(),
        );
    }
    tx.commit().unwrap();
    ids
}

#[test]
fn shared_exclusive_nowait_skip_locked_and_read_only() {
    let vfs = Arc::new(SimVfs::new(9101));
    let e = Engine::create(vfs, EngineConfig::default()).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 3);

    // Read-only transaction rejects row locking with ReadOnlyTransaction (25006).
    let ro = e.begin_read_only();
    assert_eq!(
        ro.lock_row(tid, ids[0], LockMode::Shared, LockWait::Wait),
        Err(Error::ReadOnlyTransaction)
    );
    drop(ro);

    // Multiple Shared holders coexist; Exclusive NOWAIT fails with 55P03; SKIP LOCKED skips.
    let s1 = e.begin();
    let s2 = e.begin();
    assert_eq!(
        s1.lock_row(tid, ids[0], LockMode::Shared, LockWait::Wait),
        Ok(LockOutcome::Acquired)
    );
    assert_eq!(
        s2.lock_row(tid, ids[0], LockMode::Shared, LockWait::NoWait),
        Ok(LockOutcome::Acquired)
    );

    let x = e.begin();
    assert_eq!(
        x.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::NoWait),
        Err(Error::LockNotAvailable { table: tid })
    );
    assert_eq!(
        x.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::SkipLocked),
        Ok(LockOutcome::Skipped)
    );
    assert_eq!(
        x.lock_row(tid, ids[1], LockMode::Exclusive, LockWait::SkipLocked),
        Ok(LockOutcome::Acquired)
    );

    // Releasing both shared locks allows Exclusive acquisition.
    drop(s1);
    drop(s2);
    assert_eq!(
        x.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::NoWait),
        Ok(LockOutcome::Acquired)
    );
    drop(x);

    // SKIP LOCKED skips rows modified after the transaction's snapshot (ADR-0082).
    let stale = e.begin();
    let mut writer = e.begin();
    writer
        .update(
            tid,
            ids[0],
            Row::new(vec![Value::Int64(0), Value::Int64(99)]),
        )
        .unwrap();
    writer.commit().unwrap();
    assert_eq!(
        stale.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::SkipLocked),
        Ok(LockOutcome::Skipped)
    );
    assert_eq!(
        stale.lock_row(tid, ids[1], LockMode::Exclusive, LockWait::SkipLocked),
        Ok(LockOutcome::Acquired)
    );
    assert!(matches!(
        stale.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::Wait),
        Err(Error::WriteConflict { .. })
    ));
}

#[test]
fn lock_timeout_uses_sim_clock_deterministically() {
    let clock = SimClock::new();
    let cfg = EngineConfig {
        clock: clock.clone(),
        ..EngineConfig::default()
    };
    let vfs = Arc::new(SimVfs::new(9102));
    let e = Arc::new(Engine::create(vfs, cfg).unwrap());
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 1);

    let holder = e.begin();
    assert_eq!(
        holder.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::Wait),
        Ok(LockOutcome::Acquired)
    );

    let e2 = Arc::clone(&e);
    let id0 = ids[0];
    let started = Arc::new(Barrier::new(2));
    let started2 = Arc::clone(&started);
    let waiter = std::thread::spawn(move || {
        let mut tx = e2.session().begin().unwrap();
        tx.set_lock_timeout(Some(Duration::from_millis(50)));
        started2.wait();
        tx.lock_row(tid, id0, LockMode::Exclusive, LockWait::Wait)
    });

    started.wait();
    // Give the waiter thread a moment to enter wait_on_node, then advance SimClock past 50 ms.
    std::thread::sleep(Duration::from_millis(20));
    clock.advance(Duration::from_millis(60));

    let res = waiter.join().unwrap();
    assert_eq!(res, Err(Error::LockNotAvailable { table: tid }));
    drop(holder);
}

#[test]
fn two_way_and_three_way_deadlock_detected_immediately() {
    let vfs = Arc::new(SimVfs::new(9103));
    let e = Arc::new(Engine::create(vfs, EngineConfig::default()).unwrap());
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 3);

    // 2-way deadlock: T1 holds r0, T2 holds r1, T1 waits on r1, T2 requests r0 -> 40P01.
    {
        let e1 = Arc::clone(&e);
        let e2 = Arc::clone(&e);
        let b = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&b);
        let b2 = Arc::clone(&b);
        let (r0, r1) = (ids[0], ids[1]);

        let h1 = std::thread::spawn(move || {
            let tx = e1.session().begin().unwrap();
            tx.lock_row(tid, r0, LockMode::Exclusive, LockWait::Wait)
                .unwrap();
            b1.wait();
            tx.lock_row(tid, r1, LockMode::Exclusive, LockWait::Wait)
        });
        let h2 = std::thread::spawn(move || {
            let tx = e2.session().begin().unwrap();
            tx.lock_row(tid, r1, LockMode::Exclusive, LockWait::Wait)
                .unwrap();
            b2.wait();
            tx.lock_row(tid, r0, LockMode::Exclusive, LockWait::Wait)
        });

        let res1 = h1.join().unwrap();
        let res2 = h2.join().unwrap();
        let deadlocks = [&res1, &res2]
            .iter()
            .filter(|r| matches!(r, Err(Error::DeadlockDetected)))
            .count();
        assert_eq!(
            deadlocks, 1,
            "exactly one transaction must fail with DeadlockDetected: {res1:?} / {res2:?}"
        );
    }

    // 3-way deadlock: T1 holds r0->r1, T2 holds r1->r2, T3 holds r2->r0 -> one gets 40P01.
    {
        let b = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for i in 0..3 {
            let ei = Arc::clone(&e);
            let bi = Arc::clone(&b);
            let hold = ids[i];
            let want = ids[(i + 1) % 3];
            handles.push(std::thread::spawn(move || {
                let tx = ei.session().begin().unwrap();
                tx.lock_row(tid, hold, LockMode::Exclusive, LockWait::Wait)
                    .unwrap();
                bi.wait();
                tx.lock_row(tid, want, LockMode::Exclusive, LockWait::Wait)
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let deadlocks = results
            .iter()
            .filter(|r| matches!(r, Err(Error::DeadlockDetected)))
            .count();
        assert!(
            deadlocks >= 1,
            "3-way cycle must trigger DeadlockDetected: {results:?}"
        );
    }
}

#[test]
fn shared_to_exclusive_upgrade_and_savepoint_retention() {
    let vfs = Arc::new(SimVfs::new(9104));
    let e = Engine::create(vfs, EngineConfig::default()).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 2);

    // Sole Shared holder upgrades to Exclusive immediately.
    let mut tx = e.begin();
    tx.lock_row(tid, ids[0], LockMode::Shared, LockWait::Wait)
        .unwrap();
    tx.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::NoWait)
        .unwrap();

    // Rolling back to a savepoint retains locks acquired after the savepoint (ADR-0082).
    let sp = tx.savepoint();
    tx.lock_row(tid, ids[1], LockMode::Exclusive, LockWait::Wait)
        .unwrap();
    tx.rollback_to(sp);

    let other = e.begin();
    assert_eq!(
        other.lock_row(tid, ids[1], LockMode::Exclusive, LockWait::NoWait),
        Err(Error::LockNotAvailable { table: tid })
    );
    drop(tx);
    assert_eq!(
        other.lock_row(tid, ids[1], LockMode::Exclusive, LockWait::NoWait),
        Ok(LockOutcome::Acquired)
    );
}

#[test]
fn escalation_above_max_row_locks_per_transaction() {
    let vfs = Arc::new(SimVfs::new(9105));
    let cfg = EngineConfig {
        max_row_locks_per_transaction: 3,
        ..EngineConfig::default()
    };
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 6);

    let big = e.begin();
    // Lock 4 rows (> max_row_locks_per_transaction = 3) -> escalates to table-level Exclusive.
    for &id in &ids[0..4] {
        big.lock_row(tid, id, LockMode::Exclusive, LockWait::Wait)
            .unwrap();
    }

    // Even an untouched row (ids[5]) is now blocked by the escalated table lock!
    let other = e.begin();
    assert_eq!(
        other.lock_row(tid, ids[5], LockMode::Exclusive, LockWait::NoWait),
        Err(Error::LockNotAvailable { table: tid })
    );

    // Dropping `big` releases the escalated table lock.
    drop(big);
    assert_eq!(
        other.lock_row(tid, ids[5], LockMode::Exclusive, LockWait::NoWait),
        Ok(LockOutcome::Acquired)
    );
}

#[test]
fn wait_on_node_does_not_deadlock_on_synchronous_before_wait_advance() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rizzdb_txn::{Clock, MonoTime};

    /// Clock whose `before_wait` advances an inner `SimClock` synchronously (mirroring
    /// `SimHaltClock`), triggering registered wake hooks (`WaiterNode::notify`) inside
    /// `before_wait`. If `wait_on_node` held `node.state` across `before_wait`, this would
    /// self-deadlock on the calling thread.
    #[derive(Debug)]
    struct SyncAdvanceClock {
        sim: Arc<SimClock>,
        step: Duration,
        advances: AtomicUsize,
    }

    impl Clock for SyncAdvanceClock {
        fn now(&self) -> MonoTime {
            self.sim.now()
        }

        fn on_advance(&self, wake: std::sync::Weak<dyn Fn() + Send + Sync>) {
            self.sim.on_advance(wake);
        }

        fn before_wait(&self, _max: Duration) -> Duration {
            self.advances.fetch_add(1, Ordering::AcqRel);
            self.sim.advance(self.step);
            Duration::ZERO
        }
    }

    let clock = Arc::new(SyncAdvanceClock {
        sim: SimClock::new(),
        step: Duration::from_millis(20),
        advances: AtomicUsize::new(0),
    });
    let cfg = EngineConfig {
        clock: clock.clone(),
        ..EngineConfig::default()
    };
    let vfs = Arc::new(SimVfs::new(9106));
    let e = Engine::create(vfs, cfg).unwrap();
    let (tid, _) = e.create_table(kv_table("t")).unwrap();
    let ids = seed_rows(&e, tid, 1);

    let holder = e.begin();
    assert_eq!(
        holder.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::Wait),
        Ok(LockOutcome::Acquired)
    );

    let mut waiter = e.session().begin().unwrap();
    waiter.set_lock_timeout(Some(Duration::from_millis(50)));
    let res = waiter.lock_row(tid, ids[0], LockMode::Exclusive, LockWait::Wait);
    assert_eq!(res, Err(Error::LockNotAvailable { table: tid }));
    assert!(
        clock.advances.load(Ordering::Acquire) >= 3,
        "expected >= 3 synchronous before_wait advances before 50 ms timeout"
    );
    drop(holder);
}
